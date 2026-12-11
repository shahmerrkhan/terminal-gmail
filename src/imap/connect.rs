//! Opening the connection and logging in.
//!
//! The only way to reach Gmail is TLS on port 993. `login` accepts a stream
//! only if it is `Secure`, a sealed trait that nothing outside this file can
//! implement, so a plain TCP stream does not compile.
//!
//! The login command carries the password. The text of server answers is read
//! to tell the failures apart and is never logged or shown.

use std::fmt;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use async_imap::{Client, Session};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use super::ImapError;
use crate::secrets::AppPassword;

pub const HOST: &str = "imap.gmail.com";
pub const PORT: u16 = 993;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);

mod sealed {
    pub trait Sealed {}
}

/// A stream that is encrypted, or in memory and so never on a network.
pub trait Secure: sealed::Sealed + AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug {}

impl sealed::Sealed for TlsStream<TcpStream> {}
impl Secure for TlsStream<TcpStream> {}
// The in-memory pipe the tests use in place of the network.
impl sealed::Sealed for DuplexStream {}
impl Secure for DuplexStream {}

pub type GmailSession = Session<TlsStream<TcpStream>>;

/// Connects to Gmail over TLS and logs in.
pub async fn connect_gmail(
    address: &str,
    password: &AppPassword,
) -> Result<GmailSession, ImapError> {
    let stream = match timeout(CONNECT_TIMEOUT, open_tls()).await {
        Ok(result) => result?,
        Err(_) => {
            log::warn!("connect failed: timeout");
            return Err(ImapError::NoInternet);
        }
    };
    login(stream, address, password).await
}

async fn open_tls() -> Result<TlsStream<TcpStream>, ImapError> {
    let tcp = TcpStream::connect((HOST, PORT)).await.map_err(|error| {
        log::warn!("connect failed: {:?}", error.kind());
        ImapError::NoInternet
    })?;
    let name = ServerName::try_from(HOST).map_err(|_| ImapError::Other)?;
    TlsConnector::from(tls_config())
        .connect(name, tcp)
        .await
        .map_err(|error| {
            log::warn!("tls failed: {:?}", error.kind());
            match error.kind() {
                ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset => {
                    ImapError::ConnectionDropped
                }
                _ => ImapError::SecureConnectionFailed,
            }
        })
}

/// Certificates are always checked, against the bundled public roots.
fn tls_config() -> Arc<rustls::ClientConfig> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // `ring` is deprecated only because it lacks post-quantum key exchange,
    // which needs `aws-lc-rs` and a C build. Gmail does not need it.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

/// Logs in on an already secure stream.
pub async fn login<S: Secure>(
    stream: S,
    address: &str,
    password: &AppPassword,
) -> Result<Session<S>, ImapError> {
    let client = Client::new(stream);
    let result = timeout(LOGIN_TIMEOUT, client.login(address, password.expose())).await;
    match result {
        Ok(Ok(session)) => {
            log::info!("login ok");
            Ok(session)
        }
        Ok(Err((error, _client))) => {
            let kind = classify(&error);
            log::warn!("login failed: {kind:?}");
            Err(kind)
        }
        Err(_) => {
            log::warn!("login failed: timeout");
            Err(ImapError::ConnectionDropped)
        }
    }
}

/// Says goodbye to the server. A failure here changes nothing.
pub async fn logout<S: Secure>(session: &mut Session<S>) {
    let _ = session.logout().await;
}

/// Turns a library error into one of ours. The server's words are used only
/// here, to choose, and are dropped.
fn classify(error: &async_imap::error::Error) -> ImapError {
    use async_imap::error::Error;
    match error {
        Error::No(text) => {
            let text = text.to_ascii_lowercase();
            if text.contains("disabled") || text.contains("not enabled") {
                ImapError::ImapBlocked
            } else {
                ImapError::WrongPassword
            }
        }
        Error::ConnectionLost => ImapError::ConnectionDropped,
        Error::Io(io) => match io.kind() {
            ErrorKind::ConnectionRefused
            | ErrorKind::NotFound
            | ErrorKind::TimedOut
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown => ImapError::NoInternet,
            ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe => ImapError::ConnectionDropped,
            _ => ImapError::Other,
        },
        _ => ImapError::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_imap::error::Error;
    use std::io;

    #[test]
    fn imap_classify_tells_failures_apart() {
        let no = |t: &str| classify(&Error::No(t.into()));
        assert_eq!(
            no("[AUTHENTICATIONFAILED] Invalid credentials (Failure)"),
            ImapError::WrongPassword
        );
        assert_eq!(
            no("[ALERT] Application-specific password required"),
            ImapError::WrongPassword
        );
        assert_eq!(no("IMAP access is disabled"), ImapError::ImapBlocked);
        assert_eq!(
            classify(&Error::ConnectionLost),
            ImapError::ConnectionDropped
        );
        assert_eq!(
            classify(&Error::Io(io::Error::from(ErrorKind::ConnectionRefused))),
            ImapError::NoInternet
        );
        assert_eq!(
            classify(&Error::Io(io::Error::from(ErrorKind::UnexpectedEof))),
            ImapError::ConnectionDropped
        );
        assert_eq!(classify(&Error::Bad("x".into())), ImapError::Other);
    }

    #[test]
    fn imap_error_text_has_no_room_for_secrets() {
        for error in [
            ImapError::WrongPassword,
            ImapError::NoInternet,
            ImapError::ImapBlocked,
            ImapError::ConnectionDropped,
            ImapError::SecureConnectionFailed,
            ImapError::Other,
        ] {
            assert!(!error.to_string().is_empty());
            assert!(!format!("{error:?}").contains(' '));
        }
    }

    #[test]
    fn imap_tls_config_builds() {
        let _ = tls_config();
    }
}
