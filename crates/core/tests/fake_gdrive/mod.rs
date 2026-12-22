//! As much of the Google Drive API as the provider uses, in memory. It is written from
//! Google's documentation, so it cannot prove that the real service agrees.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use drive_core::{Provider, net::Net, profile::Values, provider::Connect, providers::gdrive};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

#[derive(Default)]
struct State {
    files: HashMap<String, File>,
    uploads: HashMap<String, Upload>,
    challenge: String,
    requests: u32,
    next: u32,
}

#[derive(Clone, Default)]
struct File {
    name: String,
    mime: String,
    parent: String,
    data: Vec<u8>,
    trashed: bool,
}

struct Upload {
    /// The file being replaced.
    id: Option<String>,
    file: File,
}

struct Request {
    method: String,
    url: url::Url,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn query(&self, key: &str) -> String {
        let mut pairs = self.url.query_pairs();
        pairs
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default()
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }
}

struct Reply(u16, Vec<(&'static str, String)>, Vec<u8>);

fn ok(body: Value) -> Reply {
    Reply(200, vec![], body.to_string().into_bytes())
}

fn error(status: u16, reason: &str) -> Reply {
    let body = json!({ "error": { "message": reason, "errors": [{ "reason": reason }] } });
    Reply(status, vec![], body.to_string().into_bytes())
}

impl State {
    fn put(&mut self, file: File) -> String {
        self.next += 1;
        let id = format!("id{}", self.next);
        self.files.insert(id.clone(), file);
        id
    }

    fn trashed(&self, id: &str) -> bool {
        self.files
            .get(id)
            .is_some_and(|f| f.trashed || self.trashed(&f.parent))
    }

    fn describe(&self, id: &str) -> Value {
        let f = &self.files[id];
        json!({ "id": id, "name": f.name, "mimeType": f.mime, "size": f.data.len().to_string(),
            "modifiedTime": jiff::Timestamp::now().to_string() })
    }

    fn handle(&mut self, r: &Request, base: &str) -> Reply {
        let path = r.url.path();
        if path == "/token" {
            let form: HashMap<_, _> = url::form_urlencoded::parse(&r.body).into_owned().collect();
            let good = match form["grant_type"].as_str() {
                "authorization_code" => {
                    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(&form["code_verifier"]));
                    form["code"] == "the-code" && digest == self.challenge
                }
                _ => form["refresh_token"] == "the-refresh-token",
            };
            if !good || form["client_secret"] != "the-secret" {
                return Reply(
                    400,
                    vec![],
                    json!({ "error": "invalid_grant" }).to_string().into(),
                );
            }
            return ok(json!({ "access_token": "the-token", "expires_in": 3600,
                "refresh_token": "the-refresh-token" }));
        }
        if r.headers.get("authorization").map(String::as_str) != Some("Bearer the-token") {
            return error(401, "authError");
        }
        // Google does this whenever it likes, before doing anything.
        self.requests += 1;
        if self.requests.is_multiple_of(25) {
            return error(403, "userRateLimitExceeded");
        }
        let parts: Vec<_> = path.trim_matches('/').split('/').collect();
        let mut meta = File::default();
        let sent = r.json();
        meta.name = sent["name"].as_str().unwrap_or("").into();
        meta.mime = sent["mimeType"].as_str().unwrap_or("text/plain").into();
        meta.parent = sent["parents"][0].as_str().unwrap_or("").into();
        match (r.method.as_str(), parts.as_slice()) {
            ("GET", ["drive", "v3", "drives"]) => ok(json!({ "drives": [] })),
            ("GET", ["drive", "v3", "files"]) => {
                let query = r.query("q");
                let parent = query.split('\'').nth(1).unwrap_or("");
                let mut ids: Vec<_> = self
                    .files
                    .keys()
                    .filter(|id| self.files[*id].parent == parent && !self.trashed(id))
                    .collect();
                ids.sort();
                // Pages of four, to see that all are asked for.
                let page: usize = r.query("pageToken").parse().unwrap_or(0);
                let mut out = json!({ "files": ids.iter().skip(page).take(4)
                    .map(|id| self.describe(id)).collect::<Vec<_>>() });
                if ids.len() > page + 4 {
                    out["nextPageToken"] = (page + 4).to_string().into();
                }
                ok(out)
            }
            ("POST", ["drive", "v3", "files"]) => {
                let id = self.put(meta);
                ok(self.describe(&id))
            }
            ("GET", ["drive", "v3", "files", id]) if r.query("alt") == "media" => {
                Reply(200, vec![], self.files[*id].data.clone())
            }
            ("GET", ["drive", "v3", "files", id]) => {
                let mut out = self.describe(id);
                out["thumbnailLink"] = format!("{base}/thumbnail/{id}").into();
                out["owners"] = json!([{ "displayName": "Ana", "emailAddress": "ana@test" }]);
                out["permissions"] = json!([{ "type": "anyone", "role": "reader" }]);
                ok(out)
            }
            ("GET", ["thumbnail", id]) => Reply(
                200,
                vec![],
                format!("a small {}", self.files[*id].name).into(),
            ),
            ("PATCH", ["drive", "v3", "files", id]) => {
                let file = self.files.get_mut(*id).unwrap();
                if let Some(name) = sent["name"].as_str() {
                    file.name = name.into();
                }
                file.trashed |= sent["trashed"] == true;
                ok(json!({}))
            }
            ("POST", ["drive", "v3", "files", id, "copy"]) => {
                let source = self.files[*id].clone();
                let id = self.put(File {
                    name: meta.name,
                    parent: meta.parent,
                    ..source
                });
                ok(self.describe(&id))
            }
            (_, ["upload", "drive", "v3", "files", id @ ..]) => {
                let id = id.first().map(|id| id.to_string());
                self.next += 1;
                let session = self.next.to_string();
                self.uploads
                    .insert(session.clone(), Upload { id, file: meta });
                Reply(
                    200,
                    vec![("Location", format!("{base}/session/{session}"))],
                    vec![],
                )
            }
            ("PUT", ["session", session]) => {
                let upload = self.uploads.get_mut(*session).unwrap();
                let (range, total) = r.headers["content-range"]
                    .strip_prefix("bytes ")
                    .and_then(|v| v.split_once('/'))
                    .unwrap();
                if range != "*" {
                    let (from, to) = range.split_once('-').unwrap();
                    assert_eq!(from.parse::<usize>().unwrap(), upload.file.data.len());
                    upload.file.data.extend_from_slice(&r.body);
                    assert_eq!(to.parse::<usize>().unwrap() + 1, upload.file.data.len());
                }
                if total == "*" {
                    assert_eq!(r.body.len() % (256 * 1024), 0);
                    let stored = format!("bytes=0-{}", upload.file.data.len() - 1);
                    return Reply(308, vec![("Range", stored)], vec![]);
                }
                assert_eq!(total.parse::<usize>().unwrap(), upload.file.data.len());
                let upload = self.uploads.remove(*session).unwrap();
                match upload.id {
                    Some(id) => self.files.get_mut(&id).unwrap().data = upload.file.data,
                    None => drop(self.put(upload.file)),
                }
                ok(json!({}))
            }
            _ => error(404, "notFound"),
        }
    }
}

async fn serve(stream: TcpStream, state: &Mutex<State>, base: &str) -> Option<()> {
    let mut stream = BufReader::new(stream);
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await.ok().filter(|n| *n > 0)?;
        let mut first = line.split(' ');
        let method = first.next()?.to_string();
        let url = url::Url::parse(base).ok()?.join(first.next()?).ok()?;
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await.ok()?;
            let Some((k, v)) = line.split_once(':') else {
                break;
            };
            headers.insert(k.to_lowercase(), v.trim().to_string());
        }
        let length = headers
            .get("content-length")
            .map_or(0, |l| l.parse().unwrap());
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.ok()?;
        let request = Request {
            method,
            url,
            headers,
            body,
        };
        let Reply(status, headers, body) = state.lock().unwrap().handle(&request, base);
        let mut head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n", body.len());
        for (k, v) in headers {
            head += &format!("{k}: {v}\r\n");
        }
        stream
            .write_all(format!("{head}\r\n").as_bytes())
            .await
            .ok()?;
        stream.write_all(&body).await.ok()?;
    }
}

/// Signs in to a fresh fake, playing the user's browser too.
pub async fn connect() -> Arc<dyn Provider> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(Mutex::new(State::default()));
    tokio::spawn({
        let (state, base) = (state.clone(), base.clone());
        async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (state, base) = (state.clone(), base.clone());
                tokio::spawn(async move { serve(stream, &state, &base).await });
            }
        }
    });
    let browser = move |url: &str| {
        let url = url::Url::parse(url).unwrap();
        let get = |key: &str| {
            url.query_pairs()
                .find(|(k, _)| k == key)
                .unwrap()
                .1
                .into_owned()
        };
        state.lock().unwrap().challenge = get("code_challenge");
        let (back, secret) = (get("redirect_uri"), get("state"));
        tokio::spawn(async move {
            // A page that guesses the port must not get anywhere.
            let forged = reqwest::get(format!("{back}/?code=evil&state=wrong"))
                .await
                .unwrap();
            assert_eq!(forged.status(), 404);
            let url = format!("{back}/?code=the-code&state={secret}");
            assert!(reqwest::get(url).await.unwrap().status().is_success());
        });
    };
    let mut values = Values::default();
    values.set("client_id", "the-id");
    values.set("client_secret", "the-secret");
    let saved = Arc::new(Mutex::new(None));
    let c = Connect {
        values,
        net: Net::direct(),
        remember: Arc::new({
            let saved = saved.clone();
            move |k, v| *saved.lock().unwrap() = Some((k.to_string(), v.to_string()))
        }),
        open_url: Arc::new(browser),
    };
    let urls = gdrive::Urls {
        sign_in: format!("{base}/sign-in"),
        token: format!("{base}/token"),
        api: base,
    };
    let p = gdrive::open(c, urls).await.unwrap();
    let expected = ("refresh_token".to_string(), "the-refresh-token".to_string());
    assert_eq!(saved.lock().unwrap().take(), Some(expected));
    p
}
