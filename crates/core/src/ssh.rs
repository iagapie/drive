//! An SSH session that reconnects on demand, shared by the SFTP and SSH providers and by
//! the tunnel.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use russh::{
    ChannelMsg,
    client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse},
    keys::{HashAlg, PrivateKeyWithHashAlg, agent::AgentIdentity},
};
use tokio::{io::AsyncReadExt, net::TcpStream, sync::Mutex, time::timeout};

use crate::{
    net::Net,
    profile::Values,
    provider::{Field, FieldKind, Reader, Shell, ShellInput, channel_reader},
};

const TIMEOUT: Duration = Duration::from_secs(15);

/// The server presented a key nobody confirmed yet. The UI shows the fingerprint, saves it
/// under `key` once the user trusts it, and connects again.
#[derive(Debug, thiserror::Error)]
#[error("The identity of {host} is not confirmed yet ({fingerprint})")]
pub struct UnknownHost {
    pub host: String,
    pub fingerprint: String,
    /// The connection setting that holds the trusted fingerprint.
    pub key: String,
}

pub const AUTH: &[(&str, &str)] = &[
    ("key", "Private key"),
    ("password", "Password"),
    ("agent", "SSH agent"),
];

/// Settings of an SSH server. The tunnel uses the same ones with the `tunnel.` prefix.
pub const FIELDS: [Field; 8] = [
    Field::text("host", "Host")
        .placeholder("server.example.com")
        .required(),
    Field::text("port", "Port").default("22"),
    Field::text("user", "User").required(),
    Field::of("auth", "Authentication", FieldKind::Select(AUTH)).default("key"),
    Field::secret("password", "Password").when("auth", "password"),
    Field::of("key_path", "Private key", FieldKind::File)
        .default("~/.ssh/id_ed25519")
        .when("auth", "key"),
    Field::secret("passphrase", "Passphrase")
        .hint("Leave empty when the key has none.")
        .when("auth", "key"),
    Field::text("host_key", "Trusted fingerprint")
        .placeholder("Asked on the first connection")
        .hint("Clear it only if you know why the server's key changed."),
];

#[derive(Clone)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    user: String,
    auth: String,
    password: String,
    key_path: String,
    passphrase: String,
    host_key: String,
    prefix: &'static str,
}

impl SshConfig {
    pub fn new(values: &Values, prefix: &'static str) -> Result<Self> {
        let get = |key: &str| values.get(&format!("{prefix}{key}")).to_string();
        let secret = |key: &str| values.raw(&format!("{prefix}{key}")).to_string();
        let config = Self {
            host: get("host"),
            port: values.port(&format!("{prefix}port"), 22)?,
            user: get("user"),
            auth: get("auth"),
            password: secret("password"),
            key_path: get("key_path"),
            passphrase: secret("passphrase"),
            host_key: get("host_key"),
            prefix,
        };
        if config.host.is_empty() || config.user.is_empty() {
            bail!("SSH host and user are required")
        }
        Ok(config)
    }
}

struct Client {
    config: SshConfig,
    /// Why the server key was refused; russh itself only reports "unknown key".
    refused: Arc<std::sync::Mutex<Option<anyhow::Error>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fingerprint = match key {
            russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => {
                key.fingerprint(HashAlg::Sha256).to_string()
            }
            russh::keys::PublicKeyOrCertificate::Certificate(cert) => {
                cert.public_key().fingerprint(HashAlg::Sha256).to_string()
            }
        };
        let c = &self.config;
        if c.host_key == fingerprint {
            return Ok(true);
        }
        *self.refused.lock().unwrap() = Some(if c.host_key.is_empty() {
            UnknownHost {
                host: c.host.clone(),
                fingerprint,
                key: format!("{}host_key", c.prefix),
            }
            .into()
        } else {
            anyhow!(
                "The key of {} changed: expected {}, got {fingerprint}. Someone may be \
                 intercepting the connection. If the server was reinstalled, clear the \
                 trusted fingerprint in the connection settings.",
                c.host,
                c.host_key
            )
        });
        Ok(false)
    }
}

pub struct SshSession {
    config: SshConfig,
    net: Arc<Net>,
    handle: Mutex<Option<Arc<Handle<Client>>>>,
    /// OpenSSH allows 10 channels per connection by default; stay below it.
    slots: Arc<tokio::sync::Semaphore>,
}

impl SshSession {
    pub fn new(config: SshConfig, net: Arc<Net>) -> Self {
        Self {
            config,
            net,
            handle: Mutex::new(None),
            slots: Arc::new(tokio::sync::Semaphore::new(6)),
        }
    }

    /// Whether the last session is still up; opening a channel reconnects.
    pub async fn is_open(&self) -> bool {
        self.handle
            .lock()
            .await
            .as_ref()
            .is_some_and(|h| !h.is_closed())
    }

    /// Connects now instead of on first use.
    pub async fn check(&self) -> Result<()> {
        self.handle().await.map(drop)
    }

    async fn handle(&self) -> Result<Arc<Handle<Client>>> {
        let mut slot = self.handle.lock().await;
        if let Some(h) = slot.as_ref().filter(|h| !h.is_closed()) {
            return Ok(h.clone());
        }
        *slot = None;
        let c = &self.config;
        let handle = timeout(TIMEOUT, self.connect())
            .await
            .map_err(|_| anyhow!("{}:{} did not answer in time", c.host, c.port))??;
        let handle = Arc::new(handle);
        *slot = Some(handle.clone());
        Ok(handle)
    }

    async fn connect(&self) -> Result<Handle<Client>> {
        let c = &self.config;
        let stream = self.net.dial(&c.host, c.port).await?;
        let refused = Arc::new(std::sync::Mutex::new(None));
        let client = Client {
            config: c.clone(),
            refused: refused.clone(),
        };
        let config = client::Config {
            keepalive_interval: Some(Duration::from_secs(15)),
            keepalive_max: 3,
            nodelay: true,
            window_size: 8 * 1024 * 1024,
            ..Default::default()
        };
        let mut handle = match client::connect_stream(Arc::new(config), stream, client).await {
            Ok(h) => h,
            Err(err) => {
                return Err(match refused.lock().unwrap().take() {
                    Some(reason) => reason,
                    None => anyhow!(err).context(format!("SSH connection to {} failed", c.host)),
                });
            }
        };
        if !self.authenticate(&mut handle).await? {
            bail!("{} refused the credentials of {}", c.host, c.user)
        }
        Ok(handle)
    }

    async fn authenticate(&self, handle: &mut Handle<Client>) -> Result<bool> {
        let c = &self.config;
        match c.auth.as_str() {
            "password" => {
                if handle
                    .authenticate_password(&c.user, &c.password)
                    .await?
                    .success()
                {
                    return Ok(true);
                }
                // Some servers only take passwords through keyboard-interactive.
                let mut step = handle
                    .authenticate_keyboard_interactive_start(&c.user, None::<String>)
                    .await?;
                loop {
                    match step {
                        KeyboardInteractiveAuthResponse::Success => return Ok(true),
                        KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
                        KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                            let answers = prompts.iter().map(|_| c.password.clone()).collect();
                            step = handle
                                .authenticate_keyboard_interactive_respond(answers)
                                .await?;
                        }
                    }
                }
            }
            "agent" => self.authenticate_agent(handle).await,
            _ => {
                let path = expand_home(&c.key_path);
                let pass = (!c.passphrase.is_empty()).then_some(c.passphrase.as_str());
                let key = russh::keys::load_secret_key(&path, pass)
                    .with_context(|| format!("Cannot read the private key {}", path.display()))?;
                let hash = handle.best_supported_rsa_hash().await?.flatten();
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                Ok(handle.authenticate_publickey(&c.user, key).await?.success())
            }
        }
    }

    async fn authenticate_agent(&self, handle: &mut Handle<Client>) -> Result<bool> {
        use russh::keys::agent::client::AgentClient;
        #[cfg(unix)]
        let mut agent = AgentClient::connect_env()
            .await
            .context("No SSH agent is running (SSH_AUTH_SOCK)")?
            .dynamic();
        #[cfg(windows)]
        let mut agent = match AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
            Ok(agent) => agent.dynamic(),
            Err(_) => AgentClient::connect_pageant()
                .await
                .context("No SSH agent is running (OpenSSH agent or Pageant)")?
                .dynamic(),
        };
        let hash = handle.best_supported_rsa_hash().await?.flatten();
        for identity in agent.request_identities().await? {
            let AgentIdentity::PublicKey { key, .. } = identity else {
                continue;
            };
            // A key the agent refuses to sign with must not stop the next one.
            if let Ok(AuthResult::Success) = handle
                .authenticate_publickey_with(&self.config.user, key, hash, &mut agent)
                .await
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn open_tcp(
        &self,
        host: &str,
        port: u16,
    ) -> Result<russh::ChannelStream<client::Msg>> {
        let handle = self.handle().await?;
        let channel = handle
            .channel_open_direct_tcpip(host, port.into(), "127.0.0.1", 0)
            .await
            .with_context(|| format!("The SSH tunnel cannot reach {host}:{port}"))?;
        Ok(channel.into_stream())
    }

    async fn channel(&self) -> Result<russh::Channel<client::Msg>> {
        Ok(self.handle().await?.channel_open_session().await?)
    }

    pub async fn open_sftp(&self) -> Result<russh_sftp::client::SftpSession> {
        let channel = self.channel().await?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .context("The server does not offer SFTP. Try the SSH connection type instead.")?;
        russh_sftp::client::SftpSession::new(channel.into_stream())
            .await
            .context("The server does not offer SFTP. Try the SSH connection type instead.")
    }

    /// Runs a command and returns what it printed; a non-zero exit is an error with stderr.
    pub async fn run(&self, command: &str) -> Result<Vec<u8>> {
        let _slot = self.slots.acquire().await?;
        let mut channel = self.channel().await?;
        channel.exec(true, command).await?;
        channel.eof().await?;
        finish(&mut channel).await
    }

    /// Runs a command with `input` as its standard input.
    pub async fn run_with(&self, command: &str, mut input: Reader) -> Result<()> {
        let _slot = self.slots.acquire().await?;
        let mut channel = self.channel().await?;
        channel.exec(true, command).await?;
        let mut buf = vec![0; 256 * 1024];
        loop {
            let n = input.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            if channel.data(&buf[..n]).await.is_err() {
                // The command ended early; its exit status and stderr say why.
                break;
            }
        }
        let _ = channel.eof().await;
        finish(&mut channel).await.map(drop)
    }

    /// Streams what a command prints. A failure ends the stream with an error.
    pub async fn stream(&self, command: &str) -> Result<Reader> {
        let slot = self.slots.clone().acquire_owned().await?;
        let mut channel = self.channel().await?;
        channel.exec(true, command).await?;
        let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(16);
        tokio::spawn(async move {
            let _slot = slot;
            let (mut errors, mut status) = (Vec::new(), None);
            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { data } => {
                        if tx.send(Ok(data.to_vec())).await.is_err() {
                            return;
                        }
                    }
                    ChannelMsg::ExtendedData { data, .. } => errors.extend_from_slice(&data),
                    ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                    _ => {}
                }
            }
            // Without a status the connection broke, and the file is cut short.
            if status != Some(0) {
                let _ = tx
                    .send(Err(std::io::Error::other(failure(status, &errors))))
                    .await;
            }
        });
        Ok(channel_reader(rx))
    }

    pub async fn shell(&self, cols: u32, rows: u32) -> Result<Shell> {
        let mut channel = self.channel().await?;
        channel
            .request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
            .await?;
        channel.request_shell(true).await?;
        let (out_tx, output) = tokio::sync::mpsc::channel(64);
        let (input, mut in_rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    msg = channel.wait() => match msg {
                        Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                            if out_tx.send(data.to_vec()).await.is_err() { break }
                        }
                        Some(_) => {}
                        None => break,
                    },
                    msg = in_rx.recv() => match msg {
                        Some(ShellInput::Data(data)) => {
                            if channel.data(&data[..]).await.is_err() { break }
                        }
                        Some(ShellInput::Resize { cols, rows }) => {
                            let _ = channel.window_change(cols, rows, 0, 0).await;
                        }
                        // The tab was closed.
                        None => { let _ = channel.close().await; break }
                    },
                }
            }
        });
        Ok(Shell { output, input })
    }
}

async fn finish(channel: &mut russh::Channel<client::Msg>) -> Result<Vec<u8>> {
    let (mut out, mut errors, mut status) = (Vec::new(), Vec::new(), None);
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => out.extend_from_slice(&data),
            ChannelMsg::ExtendedData { data, .. } => errors.extend_from_slice(&data),
            ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
            _ => {}
        }
    }
    if status != Some(0) {
        bail!(failure(status, &errors))
    }
    Ok(out)
}

fn failure(status: Option<u32>, errors: &[u8]) -> String {
    let text = String::from_utf8_lossy(errors).trim().to_string();
    match (status, text.is_empty()) {
        (None, _) => "The SSH connection was lost".into(),
        (Some(_), false) => text,
        (Some(code), true) => format!("The command failed with status {code}"),
    }
}

/// Quotes an argument for a POSIX shell.
pub fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', r"'\''"))
}

pub fn expand_home(path: &str) -> std::path::PathBuf {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => path.into(),
    }
}

/// Copies both ways until each side is done.
pub(crate) async fn pipe(
    mut a: TcpStream,
    mut b: russh::ChannelStream<client::Msg>,
) -> std::io::Result<()> {
    tokio::io::copy_bidirectional(&mut a, &mut b)
        .await
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_survives_a_real_shell() {
        for s in [
            "plain",
            "a b",
            "it's",
            "$(id) `id` \"x\" \\ ;&|",
            "ăș 你好",
            "-rf",
            "",
        ] {
            let out = std::process::Command::new("sh")
                .args(["-c", &format!("printf %s {}", quote(s))])
                .output();
            // Windows runners may have no sh.
            if let Ok(out) = out {
                assert_eq!(String::from_utf8_lossy(&out.stdout), s);
            }
        }
    }
}
