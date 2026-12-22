//! Google Drive through its REST API. Ids are Drive file ids; a shortcut's id is
//! `shortcut:<own id>:<target id>`, so opening goes to the target and deleting does not.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::TryStreamExt;
use reqwest::{Method, RequestBuilder, Response, StatusCode, header};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Mutex,
    time::{Instant, timeout},
};

use crate::provider::{
    Connect, Details, Entry, Field, FieldKind, Kind, Provider, ProviderInfo, Reader, read_chunk,
};

pub static INFO: ProviderInfo = ProviderInfo {
    id: "gdrive",
    label: "Google Drive",
    icon: "hard-drive",
    note: "Your browser opens to sign in the first time.",
    fields: &[
        Field::text("client_id", "OAuth client ID")
            .placeholder("….apps.googleusercontent.com")
            .hint(
                "A “Desktop app” client from the Google Cloud console. The README has the steps.",
            ),
        Field::secret("client_secret", "OAuth client secret"),
        Field::of("refresh_token", "Google account", FieldKind::Token),
    ],
    connect: |c| Box::pin(connect(c)),
};

/// A client built into release builds, used when the connection names none.
const BUILTIN: (Option<&str>, Option<&str>) = (
    option_env!("DRIVE_GOOGLE_CLIENT_ID"),
    option_env!("DRIVE_GOOGLE_CLIENT_SECRET"),
);

const SCOPE: &str = "https://www.googleapis.com/auth/drive";
const FOLDER: &str = "application/vnd.google-apps.folder";
const SHARED: &str = "@shared";
/// Uploads go in chunks, which must be multiples of 256 KiB.
const CHUNK: usize = 8 * 1024 * 1024;

#[doc(hidden)]
pub struct Urls {
    pub sign_in: String,
    pub token: String,
    pub api: String,
}

struct Drive {
    http: crate::net::Http,
    urls: Urls,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    /// The access token and when to replace it.
    access: Mutex<Option<(String, Instant)>>,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
}

async fn connect(c: Connect) -> Result<Arc<dyn Provider>> {
    let urls = Urls {
        sign_in: "https://accounts.google.com/o/oauth2/v2/auth".into(),
        token: "https://oauth2.googleapis.com/token".into(),
        api: "https://www.googleapis.com".into(),
    };
    open(c, urls).await
}

/// Public for the tests, which have a server of their own.
#[doc(hidden)]
pub async fn open(c: Connect, urls: Urls) -> Result<Arc<dyn Provider>> {
    let v = &c.values;
    let (client_id, client_secret) = match (v.get("client_id"), BUILTIN) {
        // CI sets the variables to nothing when the repository has no such secrets.
        ("", (Some(id), secret)) if !id.is_empty() => {
            (id.to_string(), secret.unwrap_or("").to_string())
        }
        ("", _) => bail!("OAuth client ID is required"),
        (id, _) => (id.to_string(), v.get("client_secret").to_string()),
    };
    let mut drive = Drive {
        http: c.net.http()?,
        urls,
        client_id,
        client_secret,
        refresh_token: v.get("refresh_token").into(),
        access: Mutex::new(None),
    };
    if drive.refresh_token.is_empty() {
        drive.sign_in(&c).await?;
    }
    drive.token().await?;
    Ok(Arc::new(drive))
}

fn reader(response: Response) -> Reader {
    let stream = response.bytes_stream().map_err(std::io::Error::other);
    Box::pin(tokio_util::io::StreamReader::new(stream))
}

fn random() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

impl Drive {
    /// The OAuth flow for desktop apps: the browser comes back to a port on this computer.
    async fn sign_in(&mut self, c: &Connect) -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let redirect = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
        let (verifier, state) = (random(), random());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let url = url::Url::parse_with_params(
            &self.urls.sign_in,
            [
                ("client_id", self.client_id.as_str()),
                ("redirect_uri", &redirect),
                ("response_type", "code"),
                ("scope", SCOPE),
                ("state", &state),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("access_type", "offline"),
                // Without this Google sends no refresh token the second time.
                ("prompt", "consent"),
            ],
        )?;
        (c.open_url)(url.as_str());
        let code = timeout(Duration::from_secs(300), wait_for_code(listener, &state))
            .await
            .map_err(|_| anyhow!("Nobody signed in to Google within 5 minutes"))??;
        let token = self
            .request_token(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", &verifier),
                ("redirect_uri", &redirect),
            ])
            .await?;
        self.refresh_token = token
            .refresh_token
            .context("Google sent no refresh token")?;
        (c.remember)("refresh_token", &self.refresh_token);
        Ok(())
    }

    async fn request_token(&self, form: &[(&str, &str)]) -> Result<Token> {
        let mut form = form.to_vec();
        form.push(("client_id", &self.client_id));
        form.push(("client_secret", &self.client_secret));
        let response = self.http.post(&self.urls.token).form(&form).send().await?;
        if response.status().is_success() {
            return Ok(response.json().await?);
        }
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        if body["error"] == "invalid_grant" {
            bail!("Google ended the sign-in. Edit the connection and sign in again.")
        }
        let why = body["error_description"]
            .as_str()
            .or(body["error"].as_str());
        bail!(
            "Google refused the sign-in: {}",
            why.unwrap_or("unknown reason")
        )
    }

    async fn token(&self) -> Result<String> {
        let mut slot = self.access.lock().await;
        if let Some((token, until)) = slot.as_ref()
            && Instant::now() < *until
        {
            return Ok(token.clone());
        }
        let t = self
            .request_token(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &self.refresh_token),
            ])
            .await?;
        let life = Duration::from_secs(t.expires_in.saturating_sub(60));
        *slot = Some((t.access_token.clone(), Instant::now() + life));
        Ok(t.access_token)
    }

    /// Sends a request, waiting and trying again while Google limits the rate.
    async fn send(&self, build: impl Fn(&reqwest::Client) -> RequestBuilder) -> Result<Response> {
        let mut wait = Duration::from_millis(500);
        loop {
            let response = build(&self.http)
                .bearer_auth(self.token().await?)
                .send()
                .await?;
            let status = response.status();
            // An unfinished upload answers 308.
            if status.is_success() || status == StatusCode::PERMANENT_REDIRECT {
                return Ok(response);
            }
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            let error = &body["error"];
            let reason = error["errors"][0]["reason"].as_str().unwrap_or("");
            let busy = status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error()
                || matches!(reason, "rateLimitExceeded" | "userRateLimitExceeded");
            if busy && wait < Duration::from_secs(16) {
                tokio::time::sleep(wait).await;
                wait *= 2;
                continue;
            }
            match error["message"].as_str() {
                Some(message) => bail!("{message}"),
                None => bail!("Google Drive answered {status}"),
            }
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/drive/v3/{path}", self.urls.api)
    }

    async fn files(&self, query: &str) -> Result<Vec<File>> {
        let (mut out, mut page) = (Vec::new(), String::new());
        let fields = format!("nextPageToken,files({FILE_FIELDS})");
        loop {
            let response = self
                .send(|http| {
                    http.get(self.url("files")).query(&[
                        ("q", query),
                        ("fields", &fields),
                        ("pageSize", "1000"),
                        ("pageToken", &page),
                        ("supportsAllDrives", "true"),
                        ("includeItemsFromAllDrives", "true"),
                    ])
                })
                .await?;
            let mut list: FileList = response.json().await?;
            out.append(&mut list.files);
            match list.next_page_token {
                Some(next) => page = next,
                None => return Ok(out),
            }
        }
    }

    async fn update(&self, id: &str, body: serde_json::Value) -> Result<()> {
        self.send(|http| {
            http.patch(self.url(&format!("files/{id}")))
                .query(&[("supportsAllDrives", "true")])
                .json(&body)
        })
        .await
        .map(drop)
    }
}

/// Waits for the browser to bring the code, and tells the user to come back.
async fn wait_for_code(listener: TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut s, _) = listener.accept().await?;
        let mut buf = Vec::new();
        let read = async {
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
                if s.read_buf(&mut buf).await? == 0 {
                    break;
                }
            }
            std::io::Result::Ok(())
        };
        if !matches!(timeout(Duration::from_secs(5), read).await, Ok(Ok(()))) {
            continue;
        }
        let request = String::from_utf8_lossy(&buf);
        let path = request.split(' ').nth(1).unwrap_or("");
        let url = url::Url::parse("http://127.0.0.1")?.join(path).ok();
        let get = |key: &str| {
            let url = url.as_ref()?;
            url.query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
        };
        // Browsers also ask for /favicon.ico, and other pages could guess the port.
        let ours = get("state").as_deref() == Some(state);
        let text = if ours {
            "You can close this page and return to Drive."
        } else {
            "Not found"
        };
        let status = if ours { "200 OK" } else { "404 Not Found" };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
        let _ = s.write_all(reply.as_bytes()).await;
        let _ = s.shutdown().await;
        if ours {
            return match get("code") {
                Some(code) => Ok(code),
                None => bail!(
                    "Google did not allow access: {}",
                    get("error").unwrap_or_default()
                ),
            };
        }
    }
}

const FILE_FIELDS: &str =
    "id,name,mimeType,size,modifiedTime,shortcutDetails(targetId,targetMimeType)";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileList {
    next_page_token: Option<String>,
    #[serde(default)]
    files: Vec<File>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct File {
    id: String,
    name: String,
    mime_type: String,
    size: Option<String>,
    modified_time: Option<jiff::Timestamp>,
    shortcut_details: Option<Shortcut>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Shortcut {
    target_id: String,
    target_mime_type: String,
}

impl From<File> for Entry {
    fn from(f: File) -> Self {
        let (mut id, mut mime, link) = (f.id, f.mime_type, f.shortcut_details.is_some());
        if let Some(s) = f.shortcut_details {
            id = format!("shortcut:{id}:{}", s.target_id);
            mime = s.target_mime_type;
        }
        let kind = if mime == FOLDER {
            Kind::Folder
        } else {
            Kind::File
        };
        let mut e = Entry::new(id, f.name, kind);
        e.link = link;
        // Google documents report a size that is not the size of the exported file.
        if !link && !mime.starts_with("application/vnd.google-apps.") {
            e.size = f.size.and_then(|s| s.parse().ok());
        }
        e.modified = f.modified_time.map(|t| t.as_second());
        e.mime = Some(mime);
        e
    }
}

/// What opening an entry opens.
fn target(id: &str) -> &str {
    id.strip_prefix("shortcut:")
        .and_then(|s| s.split_once(':'))
        .map_or(id, |(_, t)| t)
}

/// What deleting or renaming an entry changes.
fn own(id: &str) -> &str {
    id.strip_prefix("shortcut:")
        .and_then(|s| s.split_once(':'))
        .map_or(id, |(o, _)| o)
}

/// The Office format a Google document is downloaded as, and its extension.
fn export(mime: &str) -> Option<(&'static str, &'static str)> {
    Some(match mime.strip_prefix("application/vnd.google-apps.")? {
        "document" => (
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ".docx",
        ),
        "spreadsheet" => (
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ".xlsx",
        ),
        "presentation" => (
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ".pptx",
        ),
        "drawing" => ("image/png", ".png"),
        "script" => ("application/vnd.google-apps.script+json", ".json"),
        _ => return None,
    })
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[async_trait]
impl Provider for Drive {
    async fn start(&self) -> Result<Vec<Entry>> {
        Ok(vec![
            Entry::new("", "Google Drive", Kind::Folder),
            Entry::new("root", "My Drive", Kind::Folder),
        ])
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        if dir.is_empty() {
            #[derive(Deserialize)]
            struct Drives {
                #[serde(default)]
                drives: Vec<Named>,
            }
            #[derive(Deserialize)]
            struct Named {
                id: String,
                name: String,
            }
            let mut out = vec![
                Entry::new("root", "My Drive", Kind::Folder),
                Entry::new(SHARED, "Shared with me", Kind::Folder),
            ];
            // shortcut: the first 100 shared drives; follow nextPageToken if someone has more.
            let response = self
                .send(|http| http.get(self.url("drives")).query(&[("pageSize", "100")]))
                .await?;
            let shared: Drives = response.json().await?;
            out.extend(
                shared
                    .drives
                    .into_iter()
                    .map(|d| Entry::new(d.id, d.name, Kind::Folder)),
            );
            return Ok(out);
        }
        let query = match dir {
            SHARED => "sharedWithMe and trashed = false".to_string(),
            _ => format!("{} in parents and trashed = false", quote(target(dir))),
        };
        Ok(self
            .files(&query)
            .await?
            .into_iter()
            .map(Entry::from)
            .collect())
    }

    async fn details(&self, e: &Entry) -> Result<Details> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default)]
        struct Info {
            owners: Vec<Person>,
            permissions: Vec<Person>,
            web_view_link: Option<String>,
            created_time: Option<String>,
        }
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default)]
        struct Person {
            r#type: String,
            role: String,
            display_name: Option<String>,
            email_address: Option<String>,
        }
        if e.id.is_empty() || e.id == SHARED {
            return Ok(Details::default());
        }
        let fields =
            "owners,permissions(type,role,displayName,emailAddress),webViewLink,createdTime";
        let info: Info = self
            .send(|http| {
                http.get(self.url(&format!("files/{}", target(&e.id))))
                    .query(&[("fields", fields), ("supportsAllDrives", "true")])
            })
            .await?
            .json()
            .await?;
        let name = |p: &Person| match p.r#type.as_str() {
            "anyone" => "Anyone with the link".to_string(),
            _ => p
                .email_address
                .clone()
                .or(p.display_name.clone())
                .unwrap_or_default(),
        };
        let extra = [("Created", info.created_time), ("Link", info.web_view_link)];
        Ok(Details {
            owner: info.owners.first().map(name),
            grants: info
                .permissions
                .iter()
                .map(|p| (name(p), p.role.clone()))
                .collect(),
            extra: extra
                .into_iter()
                .filter_map(|(k, v)| Some((k.into(), v?)))
                .collect(),
            ..Default::default()
        })
    }

    async fn read(&self, file: &Entry) -> Result<Reader> {
        let mime = file.mime.as_deref().unwrap_or("");
        let id = target(&file.id);
        let response = if let Some((format, _)) = export(mime) {
            self.send(|http| {
                http.get(self.url(&format!("files/{id}/export")))
                    .query(&[("mimeType", format)])
            })
            .await?
        } else if mime.starts_with("application/vnd.google-apps.") {
            bail!("Google does not let “{}” be downloaded", file.name)
        } else {
            self.send(|http| {
                http.get(self.url(&format!("files/{id}")))
                    .query(&[("alt", "media"), ("supportsAllDrives", "true")])
            })
            .await?
        };
        Ok(reader(response))
    }

    async fn thumbnail(&self, file: &Entry) -> Result<Option<Reader>> {
        let about = self.url(&format!("files/{}", target(&file.id)));
        let fields = [("fields", "thumbnailLink"), ("supportsAllDrives", "true")];
        let response = self.send(|http| http.get(&about).query(&fields)).await?;
        let about: serde_json::Value = response.json().await?;
        let Some(link) = about["thumbnailLink"].as_str() else {
            return Ok(None);
        };
        Ok(Some(reader(self.send(|http| http.get(link)).await?)))
    }

    async fn write(
        &self,
        dir: &str,
        name: &str,
        _size: Option<u64>,
        replace: Option<&Entry>,
        mut data: Reader,
    ) -> Result<()> {
        // Replacing adds a revision to the same file, which keeps its sharing.
        let (method, path, body) = match replace {
            Some(old) => (
                Method::PATCH,
                format!("files/{}", target(&old.id)),
                json!({}),
            ),
            None => (
                Method::POST,
                "files".into(),
                json!({ "name": name, "parents": [target(dir)] }),
            ),
        };
        let url = format!("{}/upload/drive/v3/{path}", self.urls.api);
        let started = self
            .send(|http| {
                http.request(method.clone(), &url)
                    .query(&[("uploadType", "resumable"), ("supportsAllDrives", "true")])
                    .json(&body)
            })
            .await
            .with_context(|| format!("Cannot write {name}"))?;
        let session = started
            .headers()
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .context("Google Drive started no upload")?
            .to_string();
        let mut at = 0;
        let mut chunk = read_chunk(&mut data, CHUNK).await?;
        loop {
            let next = if chunk.len() == CHUNK {
                read_chunk(&mut data, CHUNK).await?
            } else {
                vec![]
            };
            let end = at + chunk.len();
            let range = match (next.is_empty(), chunk.is_empty()) {
                (true, true) => "bytes */0".to_string(),
                (true, false) => format!("bytes {at}-{}/{end}", end - 1),
                (false, _) => format!("bytes {at}-{}/*", end - 1),
            };
            let sent = self
                .send(|http| {
                    http.put(&session)
                        .header(header::CONTENT_RANGE, &range)
                        .body(chunk.clone())
                })
                .await
                .with_context(|| format!("Cannot write {name}"))?;
            if sent.status().is_success() {
                return Ok(());
            }
            // Google says how much it stored; anything but the whole chunk cannot go on.
            let stored = sent
                .headers()
                .get(header::RANGE)
                .and_then(|r| r.to_str().ok());
            if next.is_empty() || stored != Some(&format!("bytes=0-{}", end - 1)) {
                bail!("Google Drive did not store all of {name}")
            }
            (at, chunk) = (end, next);
        }
    }

    async fn mkdir(&self, dir: &str, name: &str) -> Result<Entry> {
        let body = json!({ "name": name, "mimeType": FOLDER, "parents": [target(dir)] });
        let query = [("supportsAllDrives", "true"), ("fields", FILE_FIELDS)];
        let response = self
            .send(|http| http.post(self.url("files")).query(&query).json(&body))
            .await?;
        Ok(response.json::<File>().await?.into())
    }

    async fn remove(&self, e: &Entry) -> Result<()> {
        self.update(own(&e.id), json!({ "trashed": true })).await
    }

    fn removes_forever(&self) -> bool {
        false
    }

    async fn rename(&self, e: &Entry, name: &str) -> Result<()> {
        self.update(own(&e.id), json!({ "name": name })).await
    }

    async fn copy(
        &self,
        e: &Entry,
        dir: &str,
        name: &str,
        replace: Option<&Entry>,
    ) -> Result<bool> {
        if e.is_dir() || replace.is_some() {
            return Ok(false);
        }
        let body = json!({ "name": name, "parents": [target(dir)] });
        self.send(|http| {
            http.post(self.url(&format!("files/{}/copy", target(&e.id))))
                .query(&[("supportsAllDrives", "true")])
                .json(&body)
        })
        .await?;
        Ok(true)
    }

    /// Ids say nothing to people. The first folder only stands for all the drives.
    fn path(&self, trail: &[Entry]) -> String {
        let names = trail.iter().filter(|e| !e.id.is_empty());
        names.map(|e| e.name.as_str()).collect::<Vec<_>>().join("/")
    }

    fn download_name(&self, e: &Entry) -> String {
        let extension = e
            .mime
            .as_deref()
            .and_then(export)
            .map_or("", |(_, ext)| ext);
        if e.name.ends_with(extension) {
            e.name.clone()
        } else {
            format!("{}{extension}", e.name)
        }
    }
}
