//! The WebSocket to the brain, and an in-memory pair for tests.
//!
//! The skeleton speaks plain `ws://` to a brain on this machine only
//! (127.0.0.1, ::1 or localhost). A remote brain over `wss://` is a later,
//! opt-in step.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use tungstenite::{ClientRequestBuilder, Message, WebSocket};

use crate::protocol::SESSION_PATH;

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Text(String),
    Binary(Vec<u8>),
    Closed,
}

pub trait Transport {
    fn send_text(&mut self, text: String) -> Result<(), String>;
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String>;
    /// None when nothing arrived within `timeout`.
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String>;
}

/// Parse `ws://HOST:PORT/v1/session` and refuse anything that is not loopback.
pub fn loopback_addr(url: &str) -> Result<SocketAddr, String> {
    let rest = url.strip_prefix("ws://").ok_or("only ws:// to a local brain is supported")?;
    let (authority, path) = rest.split_once('/').map(|(a, p)| (a, format!("/{p}"))).unwrap_or((rest, String::new()));
    if path != SESSION_PATH {
        return Err(format!("brain URL must end in {SESSION_PATH}"));
    }
    if authority.contains('@') {
        return Err("no credentials in the brain URL".into());
    }
    let addrs: Vec<SocketAddr> = authority.to_socket_addrs().map_err(|e| format!("bad brain address: {e}"))?.collect();
    let addr = addrs.first().copied().ok_or("bad brain address")?;
    if !addrs.iter().all(|a| a.ip().is_loopback()) {
        return Err("the brain must be on this machine (loopback)".into());
    }
    Ok(addr)
}

/// `/c/Users/...` or `/cygdrive/c/Users/...`. A normal path such as `/tmp/home` is not one of these.
fn msys_home(home: &OsStr) -> bool {
    let text = home.to_string_lossy();
    let rest = text.strip_prefix('/').unwrap_or(&text);
    if let Some(drive) = rest.strip_prefix("cygdrive/") {
        return drive.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && drive.chars().nth(1) == Some('/');
    }
    let mut chars = rest.chars();
    matches!((chars.next(), chars.next()), (Some(c), Some('/')) if c.is_ascii_alphabetic())
}

fn nonempty(value: Option<&OsStr>) -> Option<&OsStr> {
    value.filter(|v| !v.is_empty())
}

/// Directory that holds `session-<port>.json`. `FREEFALL_SESSION_DIR` is that
/// directory; otherwise `HOME/.freefall`, then `USERPROFILE/.freefall`.
pub fn session_directory_from(session_dir: Option<&OsStr>, home: Option<&OsStr>, profile: Option<&OsStr>) -> Result<PathBuf, String> {
    if let Some(dir) = nonempty(session_dir) {
        return Ok(PathBuf::from(dir));
    }
    if let Some(home) = nonempty(home) {
        // Git Bash sets HOME to `/c/Users/...`, which is not a Windows path.
        // Python's home directory on Windows is USERPROFILE. Prefer that when
        // HOME is an MSYS path so both sides read the same session file.
        if !(msys_home(home) && nonempty(profile).is_some()) {
            return Ok(PathBuf::from(home).join(".freefall"));
        }
    }
    if let Some(profile) = nonempty(profile) {
        return Ok(PathBuf::from(profile).join(".freefall"));
    }
    Err("session token is missing".into())
}

fn session_directory() -> Result<PathBuf, String> {
    session_directory_from(
        std::env::var_os("FREEFALL_SESSION_DIR").as_deref(),
        std::env::var_os("HOME").as_deref(),
        std::env::var_os("USERPROFILE").as_deref(),
    )
}

fn usable_token(token: &str) -> Result<String, String> {
    if !token.is_empty() && token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        Ok(token.to_string())
    } else {
        Err("session token cannot be sent".into())
    }
}

/// `FREEFALL_SESSION_TOKEN` when it is set, otherwise `dir/session-<port>.json`
/// (`{"host","port","token"}`). The token is not included in errors.
pub fn read_session_token(port: u16, env_token: Option<&str>, dir: &Path) -> Result<String, String> {
    if let Some(token) = env_token.map(str::trim).filter(|s| !s.is_empty()) {
        return usable_token(token);
    }
    let path = dir.join(format!("session-{port}.json"));
    let text = std::fs::read_to_string(&path).map_err(|_| "session token is missing".to_string())?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| "session token file is unreadable".to_string())?;
    if let Some(file_port) = value.get("port").and_then(|p| p.as_u64())
        && file_port != u64::from(port)
    {
        return Err("session token file is for a different port".into());
    }
    let token = value.get("token").and_then(|t| t.as_str()).unwrap_or("");
    usable_token(token).map_err(|_| "session token is missing".to_string())
}

fn load_session_token(port: u16) -> Result<String, String> {
    let env_token = std::env::var("FREEFALL_SESSION_TOKEN").ok();
    let dir = session_directory()?;
    read_session_token(port, env_token.as_deref(), &dir)
}

fn percent_encode(token: &str) -> String {
    let mut out = String::new();
    for b in token.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn scrub(message: String, token: &str) -> String {
    message.replace(token, "[redacted]").replace(&percent_encode(token), "[redacted]")
}

/// WebSocket target with `?token=` and the matching `Authorization: Bearer` value.
fn authorized_target(url: &str, token: &str) -> Result<(tungstenite::http::Uri, String), String> {
    let token = usable_token(token)?;
    let auth = format!("Bearer {token}");
    tungstenite::http::HeaderValue::from_str(&auth).map_err(|_| "session token cannot be sent")?;
    let joiner = if url.contains('?') { '&' } else { '?' };
    let uri = format!("{url}{joiner}token={}", percent_encode(&token))
        .parse()
        .map_err(|_| "bad brain address".to_string())?;
    Ok((uri, auth))
}

pub struct WsTransport {
    ws: WebSocket<TcpStream>,
}

impl WsTransport {
    pub fn connect(url: &str, timeout: Duration) -> Result<Self, String> {
        let addr = loopback_addr(url)?;
        // Missing token fails before the socket exists, so session.create is never sent.
        let token = load_session_token(addr.port())?;
        let (uri, auth) = authorized_target(url, &token)?;
        let stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("cannot reach the brain: {e}"))?;
        stream.set_nodelay(true).ok();
        stream.set_read_timeout(Some(timeout)).map_err(|e| scrub(e.to_string(), &token))?;
        let request = ClientRequestBuilder::new(uri).with_header("Authorization", auth);
        let (ws, _resp) = tungstenite::client::client(request, stream).map_err(|e| scrub(format!("handshake failed: {e}"), &token))?;
        Ok(WsTransport { ws })
    }
}

impl Transport for WsTransport {
    fn send_text(&mut self, text: String) -> Result<(), String> {
        self.ws.send(Message::text(text)).map_err(|e| e.to_string())
    }
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.ws.send(Message::binary(bytes)).map_err(|e| e.to_string())
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String> {
        self.ws.get_mut().set_read_timeout(Some(timeout.max(Duration::from_millis(1)))).map_err(|e| e.to_string())?;
        loop {
            return match self.ws.read() {
                Ok(Message::Text(t)) => Ok(Some(Incoming::Text(t.as_str().to_string()))),
                Ok(Message::Binary(b)) => Ok(Some(Incoming::Binary(b.to_vec()))),
                Ok(Message::Close(_)) => Ok(Some(Incoming::Closed)),
                Ok(_) => continue, // ping/pong: tungstenite answers on the next write
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    Ok(None)
                }
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => Ok(Some(Incoming::Closed)),
                Err(e) => Err(e.to_string()),
            };
        }
    }
}

/// One end of an in-memory connection.
pub struct MemTransport {
    tx: Sender<Incoming>,
    rx: Receiver<Incoming>,
}

/// (client end, brain end).
pub fn mem_pair() -> (MemTransport, MemTransport) {
    let (a_tx, a_rx) = channel();
    let (b_tx, b_rx) = channel();
    (MemTransport { tx: a_tx, rx: b_rx }, MemTransport { tx: b_tx, rx: a_rx })
}

impl Transport for MemTransport {
    fn send_text(&mut self, text: String) -> Result<(), String> {
        self.tx.send(Incoming::Text(text)).map_err(|_| "peer gone".into())
    }
    fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.tx.send(Incoming::Binary(bytes)).map_err(|_| "peer gone".into())
    }
    fn recv(&mut self, timeout: Duration) -> Result<Option<Incoming>, String> {
        match self.rx.recv_timeout(timeout) {
            Ok(m) => Ok(Some(m)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Ok(Some(Incoming::Closed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_brains() {
        assert!(loopback_addr("ws://127.0.0.1:8765/v1/session").is_ok());
        assert!(loopback_addr("ws://[::1]:8765/v1/session").is_ok());
        assert!(loopback_addr("ws://10.0.0.2:8765/v1/session").is_err());
        assert!(loopback_addr("ws://8.8.8.8:80/v1/session").is_err());
        assert!(loopback_addr("wss://127.0.0.1:8765/v1/session").is_err());
        assert!(loopback_addr("ws://127.0.0.1:8765/other").is_err());
        let with_credentials = format!("ws://user{}127.0.0.1:8765/v1/session", '@');
        assert!(loopback_addr(&with_credentials).is_err());
    }

    #[test]
    fn session_directory_prefers_an_explicit_dir_then_home() {
        let home = Path::new("/tmp/home");
        let profile = Path::new("/tmp/profile");
        assert_eq!(session_directory_from(Some(OsStr::new("/tmp/sessions")), Some(home.as_os_str()), Some(profile.as_os_str())).unwrap(), PathBuf::from("/tmp/sessions"));
        assert_eq!(session_directory_from(None, Some(home.as_os_str()), Some(profile.as_os_str())).unwrap(), home.join(".freefall"));
        assert_eq!(session_directory_from(None, None, Some(profile.as_os_str())).unwrap(), profile.join(".freefall"));
        let msys = OsStr::new("/c/Users/xuong");
        assert_eq!(session_directory_from(None, Some(msys), Some(profile.as_os_str())).unwrap(), profile.join(".freefall"));
        assert_eq!(session_directory_from(None, Some(OsStr::new("/cygdrive/c/Users/xuong")), Some(profile.as_os_str())).unwrap(), profile.join(".freefall"));
        assert!(session_directory_from(None, None, None).is_err());
    }

    #[test]
    fn token_comes_from_the_env_or_the_port_file_and_is_not_echoed() {
        let dir = std::env::temp_dir().join(format!("freefall-token-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = "abcDEF0123456789abcDEF0123456789";
        let other = "zzzDEF0123456789zzzDEF0123456789";
        let body = serde_json::json!({"host": "127.0.0.1", "port": 8765, "token": token});
        std::fs::write(dir.join("session-8765.json"), body.to_string()).unwrap();
        assert_eq!(read_session_token(8765, None, &dir).unwrap(), token);
        assert_eq!(read_session_token(8765, Some(other), &dir).unwrap(), other);
        let missing = read_session_token(1, None, &dir).unwrap_err();
        assert_eq!(missing, "session token is missing");
        assert!(!missing.contains(token));
        std::fs::write(dir.join("session-9.json"), "{\"port\":8,\"token\":\"abcDEF0123456789abcDEF0123456789\"}").unwrap();
        assert_eq!(read_session_token(9, None, &dir).unwrap_err(), "session token file is for a different port");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handshake_sends_the_same_token_as_query_and_bearer() {
        let token = "abcDEF0123456789+/=abcDEF012345";
        let (uri, auth) = authorized_target("ws://127.0.0.1:8765/v1/session", token).unwrap();
        assert_eq!(auth, format!("Bearer {token}"));
        let query = format!("token={}", percent_encode(token));
        assert_eq!(uri.query(), Some(query.as_str()));
        assert!(uri.path() == SESSION_PATH);
        assert!(authorized_target("ws://127.0.0.1:8765/v1/session", "has space").is_err());
    }
}
