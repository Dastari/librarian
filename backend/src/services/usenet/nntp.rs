//! A bounded NNTP reader client (RFC 3977 / RFC 4643) for fetching article bodies.
//!
//! Only what downloading needs: connect (TLS by default), sign in with `AUTHINFO USER/PASS`,
//! `BODY <message-id>` and `QUIT`. Every read has a timeout, every line and every body has a
//! size limit, and no message id that could carry a second command is ever sent
//! ([`super::nzb::valid_message_id`]). Passwords never appear in errors or logs.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::nzb::valid_message_id;
use super::yenc::MAX_PART_BYTES;

/// Longest response line accepted.
const MAX_LINE: usize = 64 * 1024;
/// Most encoded bytes one article body may have (yEnc adds a few percent plus escapes).
const MAX_BODY: usize = (MAX_PART_BYTES as usize) * 2 + MAX_LINE;

/// How to reach and sign in to one news server. Built from a `UsenetServer` row with its
/// password decrypted; never logged as a whole.
#[derive(Clone)]
pub struct NewsServerConfig {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub use_tls: bool,
    pub username: Option<String>,
    pub password: Option<String>,
    /// Connections this server allows at once.
    pub connections: usize,
    pub priority: i32,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
}

impl fmt::Debug for NewsServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewsServerConfig")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("use_tls", &self.use_tls)
            .field("username", &self.username.as_ref().map(|_| "[set]"))
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("connections", &self.connections)
            .finish()
    }
}

impl NewsServerConfig {
    pub fn label(&self) -> String {
        format!("{} ({}:{})", self.name, self.host, self.port)
    }
}

/// Why a news server request failed. Messages never carry credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NntpError {
    /// The server could not be reached, or the connection dropped or timed out.
    Unreachable(String),
    /// The server refused the sign-in (or requires one and none is saved).
    Auth(String),
    /// The article is not on this server (430/423): try another server or repair.
    NoSuchArticle,
    /// The server answered something that is not NNTP, or broke a limit.
    Protocol(String),
}

impl fmt::Display for NntpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(why) => write!(f, "the news server could not be reached: {why}"),
            Self::Auth(why) => write!(f, "the news server refused the sign-in: {why}"),
            Self::NoSuchArticle => f.write_str("the article is not on the news server"),
            Self::Protocol(why) => write!(f, "the news server answered unexpectedly: {why}"),
        }
    }
}

impl std::error::Error for NntpError {}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// One signed-in connection.
pub struct NntpConnection {
    stream: BufReader<Box<dyn Stream>>,
    read_timeout: Duration,
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            Arc::new(
                rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .expect("AWS-LC supports the default TLS versions")
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}

impl NntpConnection {
    /// Connect, read the greeting and sign in if the config has a user name.
    pub async fn connect(config: &NewsServerConfig) -> Result<Self, NntpError> {
        let address = (config.host.as_str(), config.port);
        let tcp = tokio::time::timeout(config.connect_timeout, TcpStream::connect(address))
            .await
            .map_err(|_| NntpError::Unreachable("timed out connecting".into()))?
            .map_err(|error| NntpError::Unreachable(error.kind().to_string()))?;
        let _ = tcp.set_nodelay(true);
        let stream: Box<dyn Stream> = if config.use_tls {
            let name = rustls::pki_types::ServerName::try_from(config.host.clone())
                .map_err(|_| NntpError::Unreachable("the host name is not valid for TLS".into()))?;
            let connector = tokio_rustls::TlsConnector::from(tls_config());
            let tls = tokio::time::timeout(config.connect_timeout, connector.connect(name, tcp))
                .await
                .map_err(|_| NntpError::Unreachable("timed out starting TLS".into()))?
                .map_err(|error| NntpError::Unreachable(format!("TLS failed: {error}")))?;
            Box::new(tls)
        } else {
            Box::new(tcp)
        };
        let mut connection = Self {
            stream: BufReader::new(stream),
            read_timeout: config.read_timeout,
        };
        let (code, _) = connection.read_status().await?;
        match code {
            200 | 201 => {}
            400 | 502 => {
                return Err(NntpError::Unreachable(format!(
                    "the server is not taking connections ({code})"
                )));
            }
            other => return Err(NntpError::Protocol(format!("greeting {other}"))),
        }
        if let Some(user) = config.username.as_deref().filter(|user| !user.is_empty()) {
            connection
                .authenticate(user, config.password.as_deref())
                .await?;
        }
        Ok(connection)
    }

    async fn authenticate(&mut self, user: &str, password: Option<&str>) -> Result<(), NntpError> {
        if user.contains(['\r', '\n']) || password.is_some_and(|p| p.contains(['\r', '\n'])) {
            return Err(NntpError::Auth(
                "the saved sign-in has a line break in it".into(),
            ));
        }
        let (code, _) = self.command(&format!("AUTHINFO USER {user}")).await?;
        let code = match code {
            281 => return Ok(()),
            381 => {
                let password = password
                    .filter(|password| !password.is_empty())
                    .ok_or_else(|| NntpError::Auth("the server needs a password".into()))?;
                self.command(&format!("AUTHINFO PASS {password}")).await?.0
            }
            other => other,
        };
        match code {
            281 => Ok(()),
            481 | 482 | 502 => Err(NntpError::Auth(format!("rejected ({code})"))),
            other => Err(NntpError::Protocol(format!("sign-in answered {other}"))),
        }
    }

    async fn command(&mut self, line: &str) -> Result<(u16, String), NntpError> {
        let stream = self.stream.get_mut();
        let write = async {
            stream.write_all(line.as_bytes()).await?;
            stream.write_all(b"\r\n").await?;
            stream.flush().await
        };
        tokio::time::timeout(self.read_timeout, write)
            .await
            .map_err(|_| NntpError::Unreachable("timed out sending".into()))?
            .map_err(|error| NntpError::Unreachable(error.kind().to_string()))?;
        self.read_status().await
    }

    async fn read_line(&mut self, buffer: &mut Vec<u8>) -> Result<(), NntpError> {
        buffer.clear();
        let read = async {
            loop {
                let available = self.stream.fill_buf().await?;
                if available.is_empty() {
                    return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
                }
                let (used, done) = match available.iter().position(|byte| *byte == b'\n') {
                    Some(index) => (index + 1, true),
                    None => (available.len(), false),
                };
                buffer.extend_from_slice(&available[..used]);
                self.stream.consume(used);
                if buffer.len() > MAX_LINE {
                    return Err(std::io::Error::other("line too long"));
                }
                if done {
                    return Ok(());
                }
            }
        };
        match tokio::time::timeout(self.read_timeout, read).await {
            Err(_) => Err(NntpError::Unreachable(
                "timed out waiting for the server".into(),
            )),
            Ok(Err(error)) if error.to_string() == "line too long" => {
                Err(NntpError::Protocol("a line was too long".into()))
            }
            Ok(Err(error)) => Err(NntpError::Unreachable(error.kind().to_string())),
            Ok(Ok(())) => Ok(()),
        }
    }

    async fn read_status(&mut self) -> Result<(u16, String), NntpError> {
        let mut line = Vec::new();
        self.read_line(&mut line).await?;
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        let code = text
            .get(..3)
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| NntpError::Protocol("a status line had no code".into()))?;
        Ok((code, text.get(4..).unwrap_or_default().to_string()))
    }

    /// Fetch one article body, un-dot-stuffed, lines ending in `\r\n`.
    pub async fn body(&mut self, message_id: &str) -> Result<Vec<u8>, NntpError> {
        if !valid_message_id(message_id) {
            return Err(NntpError::Protocol("refused an unusable message id".into()));
        }
        let (code, _) = self.command(&format!("BODY <{message_id}>")).await?;
        match code {
            222 => {}
            430 | 423 => return Err(NntpError::NoSuchArticle),
            480 => return Err(NntpError::Auth("the server needs a sign-in".into())),
            other => return Err(NntpError::Protocol(format!("BODY answered {other}"))),
        }
        let mut body = Vec::new();
        let mut line = Vec::new();
        loop {
            self.read_line(&mut line).await?;
            let content = line
                .strip_suffix(b"\r\n")
                .or_else(|| line.strip_suffix(b"\n"))
                .unwrap_or(&line);
            if content == b"." {
                break;
            }
            let content = content.strip_prefix(b".").unwrap_or(content);
            if body.len() + content.len() + 2 > MAX_BODY {
                return Err(NntpError::Protocol("an article was too large".into()));
            }
            body.extend_from_slice(content);
            body.extend_from_slice(b"\r\n");
        }
        Ok(body)
    }

    /// Ask the server for its date: a cheap request that proves a signed-in session works.
    pub async fn check(&mut self) -> Result<(), NntpError> {
        let (code, _) = self.command("DATE").await?;
        match code {
            111 => Ok(()),
            480 => Err(NntpError::Auth("the server needs a sign-in".into())),
            // Some servers do not implement DATE; a signed-in connection is enough.
            500 | 501 => Ok(()),
            other => Err(NntpError::Protocol(format!("DATE answered {other}"))),
        }
    }

    pub async fn quit(mut self) {
        let _ = self.command("QUIT").await;
    }
}

/// Connect, sign in and make one request: the news server's own connection test, separate from
/// any indexer's.
pub async fn test_server(config: &NewsServerConfig) -> Result<(), NntpError> {
    let mut connection = NntpConnection::connect(config).await?;
    connection.check().await?;
    connection.quit().await;
    Ok(())
}
