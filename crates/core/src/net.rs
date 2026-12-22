//! How a connection reaches its server: directly, or through an SSH tunnel.
//!
//! The tunnel is a SOCKS5 proxy on 127.0.0.1 whose connections leave from the SSH server,
//! so host names resolve there and every provider can use it: those that take a socket
//! call [`Net::dial`], HTTP ones use [`Net::http`]. The proxy asks for a random password,
//! because other users of this computer can reach the port too.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use crate::ssh::{SshConfig, SshSession, pipe};

const TIMEOUT: Duration = Duration::from_secs(15);

pub struct Net {
    tunnel: Option<Tunnel>,
}

struct Tunnel {
    session: Arc<SshSession>,
    addr: SocketAddr,
    /// User name and password of the proxy (the same random string).
    secret: String,
    /// Why the last connection through the tunnel failed: SOCKS only carries a code.
    error: Arc<std::sync::Mutex<Option<anyhow::Error>>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl Net {
    pub fn direct() -> Arc<Self> {
        Arc::new(Self { tunnel: None })
    }

    /// Opens the SSH session right away, so a wrong setting shows up as a tunnel error.
    pub async fn tunnel(config: SshConfig) -> Result<Arc<Self>> {
        let host = config.host.clone();
        let session = Arc::new(SshSession::new(config, Self::direct()));
        session
            .check()
            .await
            .with_context(|| format!("The SSH tunnel through {host} could not be opened"))?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let secret = format!("{:032x}", rand::random::<u128>());
        let error = Arc::new(std::sync::Mutex::new(None));
        let accept = tokio::spawn({
            let (session, secret, error) = (session.clone(), secret.clone(), error.clone());
            async move {
                loop {
                    // Failures here are about one client, or pass (too many open files);
                    // ending the loop would end the tunnel.
                    let Ok((client, _)) = listener.accept().await else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    let (session, secret, error) = (session.clone(), secret.clone(), error.clone());
                    tokio::spawn(async move {
                        if let Err(err) = serve(client, &session, &secret).await {
                            *error.lock().unwrap() = Some(err);
                        }
                    });
                }
            }
        });
        Ok(Arc::new(Self {
            tunnel: Some(Tunnel {
                session,
                addr,
                secret,
                error,
                accept,
            }),
        }))
    }

    /// Whether the tunnel's SSH session is up (true without a tunnel).
    pub async fn is_open(&self) -> bool {
        match &self.tunnel {
            Some(t) => t.session.is_open().await,
            None => true,
        }
    }

    pub async fn dial(&self, host: &str, port: u16) -> Result<TcpStream> {
        let connect = async {
            let Some(t) = &self.tunnel else {
                return Ok(TcpStream::connect((bare(host), port)).await?);
            };
            let mut s = TcpStream::connect(t.addr).await?;
            match handshake(&mut s, &t.secret, bare(host), port).await {
                Ok(()) => Ok(s),
                Err(err) => Err(t.error.lock().unwrap().take().unwrap_or(err)),
            }
        };
        let stream = timeout(TIMEOUT, connect)
            .await
            .unwrap_or_else(|_| Err(anyhow!("it did not answer in time")))
            .with_context(|| format!("Cannot connect to {host}:{port}"))?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }

    /// An HTTP client whose requests go the same way.
    pub fn http(self: &Arc<Self>) -> Result<Http> {
        // The first call wins; the others fail harmlessly.
        let _ = crypto().install_default();
        let mut builder = reqwest::Client::builder()
            .connect_timeout(TIMEOUT)
            // It also runs while a part is being sent, which takes long on a slow line.
            .read_timeout(Duration::from_secs(300))
            .tcp_keepalive(Duration::from_secs(30))
            // S3 signs the exact request, so a redirect must not be followed silently.
            .redirect(reqwest::redirect::Policy::none());
        if let Some(t) = &self.tunnel {
            // socks5h: names resolve on the SSH server.
            builder = builder.proxy(
                reqwest::Proxy::all(format!("socks5h://{}", t.addr))?
                    .basic_auth(&t.secret, &t.secret),
            );
        }
        Ok(Http {
            client: builder.build()?,
            _net: self.clone(),
        })
    }
}

/// A client that keeps its tunnel open for as long as it is around.
#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
    _net: Arc<Net>,
}

impl std::fmt::Debug for Http {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Http")
    }
}

impl std::ops::Deref for Http {
    type Target = reqwest::Client;
    fn deref(&self) -> &reqwest::Client {
        &self.client
    }
}

/// IPv6 addresses are written in brackets where a port follows.
fn bare(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

/// The proxy side of SOCKS5 (RFC 1928) with a password (RFC 1929).
async fn serve(mut s: TcpStream, session: &SshSession, secret: &str) -> Result<()> {
    let mut head = [0; 2];
    s.read_exact(&mut head).await?;
    let mut methods = vec![0; head[1].into()];
    s.read_exact(&mut methods).await?;
    if head[0] != 5 || !methods.contains(&2) {
        s.write_all(&[5, 0xff]).await?;
        return Ok(());
    }
    s.write_all(&[5, 2]).await?;
    s.read_exact(&mut head).await?;
    let mut user = vec![0; head[1].into()];
    s.read_exact(&mut user).await?;
    let mut pass = vec![0; s.read_u8().await?.into()];
    s.read_exact(&mut pass).await?;
    if user != secret.as_bytes() || pass != secret.as_bytes() {
        s.write_all(&[1, 1]).await?;
        return Ok(());
    }
    s.write_all(&[1, 0]).await?;

    let mut request = [0; 4];
    s.read_exact(&mut request).await?;
    let host = match request[3] {
        1 => std::net::Ipv4Addr::from(s.read_u32().await?).to_string(),
        4 => std::net::Ipv6Addr::from(s.read_u128().await?).to_string(),
        3 => {
            let mut name = vec![0; s.read_u8().await?.into()];
            s.read_exact(&mut name).await?;
            String::from_utf8(name)?
        }
        _ => bail!("bad SOCKS address type"),
    };
    let port = s.read_u16().await?;
    if request[1] != 1 {
        s.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Ok(());
    }
    match session.open_tcp(&host, port).await {
        Ok(remote) => {
            s.set_nodelay(true)?;
            s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
            // A connection that breaks later is reported by whoever is using it.
            let _ = pipe(s, remote).await;
            Ok(())
        }
        Err(err) => {
            s.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
            Err(err)
        }
    }
}

/// The client side of [`serve`].
async fn handshake(s: &mut TcpStream, secret: &str, host: &str, port: u16) -> Result<()> {
    if host.len() > 255 {
        bail!("the host name is too long")
    }
    let mut hello = vec![5, 1, 2, 1, secret.len() as u8];
    hello.extend_from_slice(secret.as_bytes());
    hello.push(secret.len() as u8);
    hello.extend_from_slice(secret.as_bytes());
    hello.extend_from_slice(&[5, 1, 0, 3, host.len() as u8]);
    hello.extend_from_slice(host.as_bytes());
    hello.extend_from_slice(&port.to_be_bytes());
    s.write_all(&hello).await?;
    let mut reply = [0; 14];
    s.read_exact(&mut reply)
        .await
        .context("the SSH tunnel closed the connection")?;
    if reply[..5] != [5, 2, 1, 0, 5] || reply[5] != 0 {
        bail!("the SSH tunnel refused the connection")
    }
    Ok(())
}

/// `ring` builds on every platform without extra tools; `aws-lc-rs`, which rustls would
/// rather have for its post-quantum key exchange, needs CMake and NASM.
#[allow(deprecated)]
pub(crate) fn crypto() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}
