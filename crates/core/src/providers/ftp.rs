//! FTP, optionally over TLS (FTPS).

use std::{sync::Arc, time::UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use suppaftp::{
    FtpError,
    list::{File, ListParser, PosixPexQuery},
    tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream},
    types::FileType,
};
use tokio::{io::AsyncReadExt, sync::Mutex};

use crate::{
    net::Net,
    provider::{
        Connect, Details, Entry, Field, FieldKind, Kind, Provider, ProviderInfo, Reader,
        channel_reader, join, parent, temp_name, trail,
    },
};

pub static INFO: ProviderInfo = ProviderInfo {
    id: "ftp",
    label: "FTP",
    icon: "folder-sync",
    note: "",
    fields: &[
        Field::text("host", "Host")
            .placeholder("ftp.example.com")
            .required(),
        Field::text("port", "Port").placeholder("21, or 990 for implicit TLS"),
        Field::text("user", "User").placeholder("anonymous"),
        Field::secret("password", "Password"),
        Field::of(
            "tls",
            "Encryption",
            FieldKind::Select(&[
                ("explicit", "TLS (explicit)"),
                ("implicit", "TLS (implicit)"),
                ("none", "None: the password is sent in the clear"),
            ]),
        )
        .default("explicit"),
        Field::of("any_cert", "Accept any certificate", FieldKind::Switch)
            .hint("For self-signed certificates. Someone on the network could read the data."),
        super::sftp::FOLDER,
    ],
    connect: |c| Box::pin(connect(c)),
};

struct Config {
    net: Arc<Net>,
    host: String,
    port: u16,
    user: String,
    password: String,
    mode: String,
    /// Shared, so data connections resume the TLS session; many servers insist on it.
    tls: Arc<rustls::ClientConfig>,
}

/// An FTP connection does one thing at a time, so each operation takes one from the pool.
type Pool = Arc<Mutex<Vec<AsyncRustlsFtpStream>>>;

struct Ftp {
    config: Config,
    folder: String,
    idle: Pool,
}

async fn connect(c: Connect) -> Result<Arc<dyn Provider>> {
    let v = &c.values;
    let mode = v.get("tls").to_string();
    let ftp = Ftp {
        config: Config {
            net: c.net,
            host: v.get("host").into(),
            port: v.port("port", if mode == "implicit" { 990 } else { 21 })?,
            user: match v.get("user") {
                "" => "anonymous".into(),
                user => user.into(),
            },
            password: v.raw("password").into(),
            tls: tls_config(v.is_on("any_cert"))?,
            mode,
        },
        folder: v.get("folder").into(),
        idle: Pool::default(),
    };
    let conn = ftp.take().await?;
    ftp.put(conn).await;
    Ok(Arc::new(ftp))
}

fn tls_config(any_cert: bool) -> Result<Arc<rustls::ClientConfig>> {
    let provider = Arc::new(crate::net::crypto());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous();
    let builder = if any_cert {
        builder.with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
    } else {
        builder.with_custom_certificate_verifier(Arc::new(rustls_platform_verifier::Verifier::new(
            provider,
        )?))
    };
    Ok(Arc::new(builder.with_no_client_auth()))
}

impl Config {
    async fn open(&self) -> Result<AsyncRustlsFtpStream> {
        let stream = self.net.dial(&self.host, self.port).await?;
        let tls = || AsyncRustlsConnector::from(tokio_rustls::TlsConnector::from(self.tls.clone()));
        let ftp = match self.mode.as_str() {
            "none" => AsyncRustlsFtpStream::connect_with_stream(stream).await?,
            "implicit" => {
                AsyncRustlsFtpStream::connect_secure_implicit_with_stream(stream, tls(), &self.host)
                    .await
                    .context("The encrypted connection failed")?
            }
            _ => AsyncRustlsFtpStream::connect_with_stream(stream)
                .await?
                .into_secure(tls(), &self.host)
                .await
                .context("The encrypted connection failed")?,
        };
        let (net, host) = (self.net.clone(), self.host.clone());
        let mut ftp = ftp.passive_stream_builder(move |addr| {
            // Behind NAT, servers announce an address nobody can reach: keep to the host.
            let (net, host) = (net.clone(), host.clone());
            // Spawned because the library needs a future that is Sync.
            let dial = tokio::spawn(async move { net.dial(&host, addr.port()).await });
            Box::pin(async move {
                dial.await
                    .map_err(std::io::Error::other)
                    .and_then(|r| r.map_err(std::io::Error::other))
                    .map_err(FtpError::ConnectionError)
            })
        });
        ftp.login(&self.user, &self.password)
            .await
            .map_err(|e| anyhow!("{} refused the login: {e}", self.host))?;
        ftp.transfer_type(FileType::Binary).await?;
        let _ = ftp.opts("UTF8", Some("ON")).await;
        Ok(ftp)
    }
}

impl Ftp {
    async fn take(&self) -> Result<AsyncRustlsFtpStream> {
        loop {
            let Some(mut conn) = self.idle.lock().await.pop() else {
                break;
            };
            // Servers close idle connections.
            if conn.noop().await.is_ok() {
                return Ok(conn);
            }
        }
        self.config.open().await
    }

    async fn put(&self, conn: AsyncRustlsFtpStream) {
        let mut idle = self.idle.lock().await;
        if idle.len() < 4 {
            idle.push(conn);
        }
    }

    async fn remove_file(&self, conn: &mut AsyncRustlsFtpStream, e: &Entry) -> Result<()> {
        conn.rm(&e.id)
            .await
            .with_context(|| format!("Cannot delete {}", e.name))
    }

    async fn list_with(&self, conn: &mut AsyncRustlsFtpStream, dir: &str) -> Result<Vec<Entry>> {
        // The folder is entered first: LIST takes spaces in its argument for options.
        conn.cwd(dir)
            .await
            .with_context(|| format!("Cannot open {dir}"))?;
        let files: Vec<File> = match conn.mlsd(None).await {
            Ok(lines) => lines
                .iter()
                .filter(|l| {
                    let l = l.to_ascii_lowercase();
                    !l.contains("type=cdir;") && !l.contains("type=pdir;")
                })
                .filter_map(|l| ListParser::parse_mlsd(l).ok())
                .collect(),
            Err(FtpError::UnexpectedResponse(_)) => {
                // Without -a many servers leave out hidden files. The others take it for a
                // name and find nothing.
                let mut lines = conn.list(Some("-a")).await.unwrap_or_default();
                if lines.is_empty() {
                    lines = conn.list(None).await?;
                }
                parse_list(&lines)?
            }
            Err(err) => return Err(err.into()),
        };
        let mut out = Vec::new();
        for f in files {
            if matches!(f.name(), "." | "..") {
                continue;
            }
            let path = join(dir, f.name());
            // FTP has no way to ask what a link points to, except trying to enter it.
            let folder = f.is_directory() || f.is_symlink() && conn.cwd(&path).await.is_ok();
            let mut e = Entry::new(
                path,
                f.name(),
                if folder { Kind::Folder } else { Kind::File },
            );
            e.link = f.is_symlink();
            e.size = (!folder).then_some(f.size() as u64);
            e.modified = f
                .modified()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs() as i64)
                .filter(|&t| t > 0);
            e.mode = Some(mode(&f));
            out.push(e);
        }
        Ok(out)
    }
}

/// Unix or Windows style `LIST` output.
fn parse_list(lines: &[String]) -> Result<Vec<File>> {
    let lines = lines
        .iter()
        .filter(|l| !l.is_empty() && !l.starts_with("total "));
    let (mut files, mut bad) = (Vec::new(), None);
    for line in lines {
        match ListParser::parse_posix(line).or_else(|_| ListParser::parse_dos(line)) {
            Ok(f) => files.push(f),
            Err(_) => bad = Some(line),
        }
    }
    // An unreadable line means missing files; an all-unreadable list means another format.
    if let (Some(line), true) = (bad, files.is_empty()) {
        bail!("The server lists files in an unknown format: {line}")
    }
    Ok(files)
}

fn mode(f: &File) -> u32 {
    [
        (PosixPexQuery::Owner, 6),
        (PosixPexQuery::Group, 3),
        (PosixPexQuery::Others, 0),
    ]
    .into_iter()
    .map(|(who, shift)| {
        let bits = (f.can_read(who) as u32) << 2
            | (f.can_write(who) as u32) << 1
            | f.can_execute(who) as u32;
        bits << shift
    })
    .sum()
}

#[async_trait]
impl Provider for Ftp {
    async fn start(&self) -> Result<Vec<Entry>> {
        let mut conn = self.take().await?;
        if !self.folder.is_empty() {
            conn.cwd(&self.folder)
                .await
                .with_context(|| format!("Cannot open {}", self.folder))?;
        }
        let path = conn.pwd().await?;
        // Back to the login folder, which is what a relative path means next time.
        conn.cwd("/").await.ok();
        self.put(conn).await;
        Ok(trail(&path))
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        let mut conn = self.take().await?;
        let out = self.list_with(&mut conn, dir).await?;
        self.put(conn).await;
        Ok(out)
    }

    async fn details(&self, _: &Entry) -> Result<Details> {
        Ok(Details {
            can_set_mode: true,
            ..Default::default()
        })
    }

    async fn read(&self, file: &Entry) -> Result<Reader> {
        let mut conn = self.take().await?;
        let mut stream = conn
            .retr_as_stream(&file.id)
            .await
            .with_context(|| format!("Cannot open {}", file.name))?;
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let idle = self.idle.clone();
        tokio::spawn(async move {
            loop {
                let mut buf = vec![0; 256 * 1024];
                match stream.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.send(Ok(buf)).await.is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                }
            }
            // The data ending proves nothing; the server's reply says the file is complete.
            match stream.finish().await {
                Ok(()) => idle.lock().await.push(conn),
                Err(err) => {
                    let _ = tx.send(Err(std::io::Error::other(err))).await;
                }
            }
        });
        Ok(channel_reader(rx))
    }

    async fn write(
        &self,
        dir: &str,
        name: &str,
        _size: Option<u64>,
        replace: Option<&Entry>,
        mut data: Reader,
    ) -> Result<()> {
        let (tmp, path) = (join(dir, &temp_name(name)), join(dir, name));
        let mut conn = self.take().await?;
        let mut only_copy = false;
        let result = async {
            let mut stream = conn.put_with_stream(&tmp).await?;
            tokio::io::copy(&mut data, &mut stream).await?;
            stream.finish().await?;
            if let Some(mode) = replace.and_then(|old| old.mode) {
                // Not every server can; the contents matter more.
                let _ = conn.site(format!("CHMOD {mode:o} {tmp}")).await;
            }
            let Err(err) = conn.rename(&tmp, &path).await else {
                return Ok(());
            };
            if replace.is_none() {
                return Err(err.into());
            }
            // Some servers do not rename over an existing file.
            conn.rm(&path).await?;
            only_copy = true;
            conn.rename(&tmp, &path)
                .await
                .with_context(|| format!("The new contents are in {tmp}, renaming it failed"))
        }
        .await;
        if result.is_err() {
            // The connection may be in the middle of a transfer: clean up with another.
            drop(conn);
            if !only_copy && let Ok(mut conn) = self.take().await {
                let _ = conn.rm(&tmp).await;
                self.put(conn).await;
            }
        } else {
            self.put(conn).await;
        }
        result.with_context(|| format!("Cannot write {name}"))
    }

    async fn mkdir(&self, dir: &str, name: &str) -> Result<Entry> {
        let path = join(dir, name);
        let mut conn = self.take().await?;
        conn.mkdir(&path)
            .await
            .with_context(|| format!("Cannot create {name}"))?;
        self.put(conn).await;
        Ok(Entry::new(path, name, Kind::Folder))
    }

    async fn remove(&self, e: &Entry) -> Result<()> {
        let mut conn = self.take().await?;
        if !e.is_dir() || e.link {
            self.remove_file(&mut conn, e).await?;
        } else {
            let (mut stack, mut folders) = (vec![e.clone()], Vec::new());
            while let Some(dir) = stack.pop() {
                for child in self.list_with(&mut conn, &dir.id).await? {
                    if child.is_dir() && !child.link {
                        stack.push(child);
                    } else {
                        self.remove_file(&mut conn, &child).await?;
                    }
                }
                folders.push(dir);
            }
            // Leave the folder before deleting it.
            conn.cwd("/").await.ok();
            for dir in folders.iter().rev() {
                conn.rmdir(&dir.id)
                    .await
                    .with_context(|| format!("Cannot delete {}", dir.name))?;
            }
        }
        self.put(conn).await;
        Ok(())
    }

    async fn rename(&self, e: &Entry, name: &str) -> Result<()> {
        let mut conn = self.take().await?;
        conn.rename(&e.id, &join(parent(&e.id), name))
            .await
            .with_context(|| format!("Cannot rename {}", e.name))?;
        self.put(conn).await;
        Ok(())
    }

    async fn set_mode(&self, e: &Entry, mode: u32) -> Result<()> {
        let mut conn = self.take().await?;
        conn.site(format!("CHMOD {mode:o} {}", e.id))
            .await
            .context("The server does not let permissions be changed")?;
        self.put(conn).await;
        Ok(())
    }
}

/// Accepts every certificate, when the user asked for it.
#[derive(Debug)]
struct AnyCert(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unix_and_windows_lists() {
        let lines = |t: &str| t.lines().map(String::from).collect::<Vec<_>>();
        let unix = parse_list(&lines(
            "total 8\n\
             drwxr-xr-x    2 1000     1000         4096 Nov 05  2023 my dir\n\
             -rw-r-----    1 1000     1000           12 Nov 05  2023 it's.txt",
        ))
        .unwrap();
        assert_eq!((unix[0].name(), unix[0].is_directory()), ("my dir", true));
        assert_eq!(
            (unix[1].name(), unix[1].size(), mode(&unix[1])),
            ("it's.txt", 12, 0o640)
        );
        let dos = parse_list(&lines("11-05-23  03:04PM       <DIR>          pub")).unwrap();
        assert_eq!((dos[0].name(), dos[0].is_directory()), ("pub", true));
        assert!(parse_list(&lines("what is this")).is_err());
        assert!(parse_list(&[]).unwrap().is_empty());
    }
}
