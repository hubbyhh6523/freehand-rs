//! A WebSocket client for the Responses API's WebSocket mode (parity port of
//! `src/freehand/runtime/wsclient.py`). Text frames of JSON in both directions.
//!
//! The Python original hand-rolls RFC 6455 because the runtime is standard-library only; here
//! tokio-tungstenite does the framing (masked client frames, fragmented server messages, ping
//! answered with pong, close), and this module keeps the parts whose behaviour the provider
//! layer depends on: the HTTP(S) CONNECT proxy from the environment (with NO_PROXY bypass),
//! `HandshakeError` carrying the server's HTTP answer, `Closed` for a connection that ended,
//! and the handshake / idle timeouts. Cancellation is the caller's: dropping the connect or
//! recv future cuts the socket, which is what Python's socket tracker + shutdown did.

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{client_async_with_config, WebSocketStream};

trait BoxedStream: AsyncRead + AsyncWrite + Send {}
impl<T: AsyncRead + AsyncWrite + Send> BoxedStream for T {}
type BoxStream = Pin<Box<dyn BoxedStream>>;
type WsStream = WebSocketStream<BoxStream>;

/// The server did not switch protocols: *status* and *body* are its HTTP answer.
#[derive(Debug, Clone, PartialEq)]
pub struct HandshakeError {
    pub status: u16,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {}", self.status)
    }
}

impl std::error::Error for HandshakeError {}

/// What a WebSocket call can fail with, split the way Python's exceptions split it:
/// `HandshakeError`, `Closed`, `OSError` (Io) and `TimeoutError` (Timeout, a socket timeout).
#[derive(Debug, Clone, PartialEq)]
pub enum WsError {
    Handshake(HandshakeError),
    /// The connection ended (a close frame, or the socket went away).
    Closed(String),
    Io(String),
    Timeout(String),
}

impl fmt::Display for WsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Handshake(e) => write!(f, "{e}"),
            Self::Closed(m) | Self::Io(m) | Self::Timeout(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for WsError {}

pub type Result<T> = std::result::Result<T, WsError>;

fn io_err(e: std::io::Error) -> WsError {
    if e.kind() == std::io::ErrorKind::TimedOut {
        WsError::Timeout(e.to_string())
    } else {
        WsError::Io(e.to_string())
    }
}

/// Whether *host* is bypassed by a NO_PROXY value (comma list; a leading dot or a bare domain
/// covers its subdomains, `*` covers everything). Python's `urllib.request.proxy_bypass`.
fn proxy_bypass(host: &str, no_proxy: &str) -> bool {
    let host = host.to_ascii_lowercase();
    for entry in no_proxy.split(',') {
        let entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        // An entry may carry a port (host:port, [v6]:port); the bypass is about the host.
        let entry_host = match entry.strip_prefix('[') {
            Some(rest) => rest.split(']').next().unwrap_or(rest),
            None if entry.matches(':').count() == 1 => entry.split(':').next().unwrap_or(&entry),
            None => &entry,
        };
        let entry_host = entry_host.strip_prefix('.').unwrap_or(entry_host);
        if host == entry_host || host.ends_with(&format!(".{entry_host}")) {
            return true;
        }
    }
    false
}

/// An HTTP(S) proxy URL for *host* when configured in *env* and not bypassed by NO_PROXY.
/// *env* is `(name, value)` pairs as `urllib.request.getproxies` reads them (lowercase wins).
pub fn proxy_for_with_env(scheme: &str, host: &str, env: &[(String, String)]) -> Option<String> {
    if host.is_empty() || matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    let get = |name: &str| {
        env.iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    if let Some(no_proxy) = get("no_proxy").or_else(|| get("NO_PROXY")) {
        if proxy_bypass(host, &no_proxy) {
            return None;
        }
    }
    let http_scheme = if matches!(scheme, "wss" | "https") {
        "https"
    } else {
        "http"
    };
    let proxy = get(&format!("{http_scheme}_proxy"))
        .or_else(|| get(&format!("{}_PROXY", http_scheme.to_ascii_uppercase())))
        .or_else(|| get("http_proxy"))
        .or_else(|| get("HTTP_PROXY"))?;
    if proxy.starts_with("http://") || proxy.starts_with("https://") {
        Some(proxy)
    } else {
        None
    }
}

fn proxy_for(scheme: &str, host: &str) -> Option<String> {
    let env: Vec<(String, String)> = [
        "http_proxy",
        "https_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "no_proxy",
        "NO_PROXY",
    ]
    .iter()
    .filter_map(|name| std::env::var(name).ok().map(|v| (name.to_string(), v)))
    .collect();
    proxy_for_with_env(scheme, host, &env)
}

/// `host:port`, with IPv6 literals bracketed so the authority is unambiguous.
pub fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn split_url(url: &str) -> Option<(String, String, Option<u16>, String)> {
    // (scheme, host, port, path?query) — enough of urlparse for ws/wss/http/https URLs.
    let (scheme, rest) = url.split_once("://")?;
    let (netloc, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let hostport = netloc.rsplit('@').next().unwrap_or(netloc);
    let (host, port) = if let Some(rest) = hostport.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse().ok());
        (host.to_string(), port)
    } else if let Some((host, port)) = hostport.rsplit_once(':') {
        match port.parse::<u16>() {
            Ok(port) => (host.to_string(), Some(port)),
            Err(_) => (hostport.to_string(), None),
        }
    } else {
        (hostport.to_string(), None)
    };
    Some((scheme.to_string(), host, port, path.to_string()))
}

fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(n) = u8::from_str_radix(hex, 16) {
                out.push(n);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[allow(deprecated)] // the ring provider, as reqwest's rustls-tls uses
async fn tls_wrap(stream: BoxStream, host: &str) -> Result<BoxStream> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| WsError::Io(e.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = rustls_pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| WsError::Io(e.to_string()))?;
    let tls = connector.connect(name, stream).await.map_err(io_err)?;
    Ok(Box::pin(tls))
}

/// Keep the resolver's first choice, but don't make a working family wait
/// behind every address of a stalled one (`tcp._interleave`, upstream 0b9b45f).
fn interleave(addresses: Vec<SocketAddr>) -> VecDeque<SocketAddr> {
    let Some(first) = addresses.first() else {
        return VecDeque::new();
    };
    let first_v6 = first.is_ipv6();
    let mut preferred: VecDeque<SocketAddr> = addresses
        .iter()
        .filter(|a| a.is_ipv6() == first_v6)
        .copied()
        .collect();
    let mut alternate: VecDeque<SocketAddr> = addresses
        .iter()
        .filter(|a| a.is_ipv6() != first_v6)
        .copied()
        .collect();
    let mut ordered = VecDeque::with_capacity(addresses.len());
    while !preferred.is_empty() && !alternate.is_empty() {
        ordered.push_back(preferred.pop_front().unwrap());
        ordered.push_back(alternate.pop_front().unwrap());
    }
    ordered.extend(preferred);
    ordered.extend(alternate);
    ordered
}

/// Stagger TCP attempts across the resolved addresses under one shared
/// *deadline* (`tcp.connect_tcp`, upstream 0b9b45f): a new attempt starts
/// every min(250 ms, remaining/(remaining addresses + 1)), a failure starts
/// the next at once, and only the winning socket survives — dropping this
/// future (cancellation, deadline, success) closes every pending attempt.
async fn connect_staggered(addresses: Vec<SocketAddr>, deadline: Instant) -> Result<TcpStream> {
    connect_staggered_with(addresses, deadline, |target| {
        Box::pin(TcpStream::connect(target))
    })
    .await
}

async fn connect_staggered_with<F>(
    addresses: Vec<SocketAddr>,
    deadline: Instant,
    mut connect: F,
) -> Result<TcpStream>
where
    F: FnMut(SocketAddr) -> Pin<Box<dyn Future<Output = std::io::Result<TcpStream>> + Send>>,
{
    let mut targets = interleave(addresses);
    if targets.is_empty() {
        return Err(WsError::Io("getaddrinfo returned no addresses".into()));
    }
    let mut pending = futures_util::stream::FuturesUnordered::new();
    let mut next_try = Instant::now();
    let mut error: Option<WsError> = None;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(WsError::Timeout("timed out".into()));
        }
        if !targets.is_empty() && (pending.is_empty() || now >= next_try) {
            let target = targets.pop_front().unwrap();
            pending.push(connect(target));
            // Leave each remaining address a chance, even with a short deadline.
            let remaining = deadline.duration_since(now);
            let stagger = (remaining / (targets.len() as u32 + 1)).min(Duration::from_millis(250));
            next_try = now + stagger;
            continue;
        }
        if pending.is_empty() {
            return Err(
                error.unwrap_or_else(|| WsError::Io("getaddrinfo returned no addresses".into()))
            );
        }
        let wait_until = if targets.is_empty() {
            deadline
        } else {
            next_try.min(deadline)
        };
        match tokio::time::timeout_at(wait_until, pending.next()).await {
            Ok(Some(Ok(stream))) => return Ok(stream),
            Ok(Some(Err(e))) => {
                error = Some(io_err(e));
                next_try = Instant::now();
            }
            Ok(None) => {
                return Err(error
                    .unwrap_or_else(|| WsError::Io("getaddrinfo returned no addresses".into())));
            }
            Err(_) => {}
        }
    }
}

/// Resolve *host* and connect under the shared *deadline* (upstream 0b9b45f).
async fn connect_resolved(host: &str, port: u16, deadline: Instant) -> Result<TcpStream> {
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(io_err)?
        .collect();
    connect_staggered(addresses, deadline).await
}

/// A TCP connection to *host*:*port*, through the environment's HTTP(S) CONNECT proxy when one
/// applies. The returned stream is plain (the caller wraps TLS for wss); a proxy CONNECT that
/// is refused is a HandshakeError, as in Python. Both the direct and the proxy
/// connection share the handshake *deadline* (upstream 0b9b45f).
async fn connect_tcp(host: &str, port: u16, scheme: &str, deadline: Instant) -> Result<BoxStream> {
    let Some(proxy_url) = proxy_for(scheme, host) else {
        let stream = connect_resolved(host, port, deadline).await?;
        let _ = stream.set_nodelay(true);
        return Ok(Box::pin(stream));
    };
    let (proxy_scheme, proxy_host, proxy_port, _) =
        split_url(&proxy_url).ok_or_else(|| WsError::Io(format!("bad proxy URL {proxy_url}")))?;
    let proxy_port = proxy_port.unwrap_or(if proxy_scheme == "https" { 443 } else { 8080 });
    let stream = connect_resolved(&proxy_host, proxy_port, deadline).await?;
    let _ = stream.set_nodelay(true);
    let mut stream: BoxStream = Box::pin(stream);
    if proxy_scheme == "https" {
        stream = tls_wrap(stream, &proxy_host).await?;
    }
    let authority = authority(host, port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some((_, rest)) = proxy_url.split_once("://") {
        if let Some((userinfo, _)) = rest.split_once('@') {
            let (user, password) = match userinfo.split_once(':') {
                Some((u, p)) => (u, p),
                None => (userinfo, ""),
            };
            let mut creds = percent_decode(user);
            creds.push(b':');
            creds.extend(percent_decode(password));
            req.push_str(&format!(
                "Proxy-Authorization: Basic {}\r\n",
                base64_encode(&creds)
            ));
        }
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.map_err(io_err)?;
    // Read 1 byte at a time so we never consume tunnel payload bytes past the CONNECT header
    // boundary (the same reason as the Python original).
    let mut buf: Vec<u8> = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8; 1];
        let n = stream.read(&mut byte).await.map_err(io_err)?;
        if n == 0 {
            return Err(WsError::Closed("the proxy closed during CONNECT".into()));
        }
        buf.push(byte[0]);
        if buf.len() > 65536 {
            return Err(WsError::Closed("proxy CONNECT response too large".into()));
        }
    }
    let first = String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let code: u16 = first
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    if code != 200 {
        return Err(WsError::Handshake(HandshakeError {
            status: if code == 0 { 502 } else { code },
            body: first,
            headers: Vec::new(),
        }));
    }
    Ok(stream)
}

fn map_tungstenite(e: tokio_tungstenite::tungstenite::Error) -> WsError {
    use tokio_tungstenite::tungstenite::Error as E;
    match e {
        E::Http(response) => {
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_ascii_lowercase(),
                        v.to_str().unwrap_or("").trim().to_string(),
                    )
                })
                .collect();
            // The body is whatever of it arrived with the handshake head (Python read the whole
            // Content-Length; a refusal body is small and normally in the same packet).
            let body =
                String::from_utf8_lossy(response.body().as_deref().unwrap_or(&[])).into_owned();
            WsError::Handshake(HandshakeError {
                status,
                body,
                headers,
            })
        }
        E::ConnectionClosed => WsError::Closed("the connection closed".into()),
        E::AlreadyClosed => WsError::Closed("the connection is closed".into()),
        E::Io(e) => io_err(e),
        other => WsError::Closed(other.to_string()),
    }
}

/// One WebSocket connection, split so a steer can be sent from another task than the one
/// reading (Python's send lock): clone the `SteerSender` out before reading.
pub struct WebSocket {
    write: Arc<Mutex<SplitSink<WsStream, Message>>>,
    read: SplitStream<WsStream>,
    timeout: Duration,
}

/// The sending half, cloneable across tasks.
#[derive(Clone)]
pub struct SteerSender {
    write: Arc<Mutex<SplitSink<WsStream, Message>>>,
}

impl SteerSender {
    pub async fn send_json(&self, obj: &Value) -> Result<()> {
        let text = serde_json::to_string(obj).unwrap_or_default();
        let mut write = self.write.lock().await;
        write
            .send(Message::Text(text.into()))
            .await
            .map_err(map_tungstenite)
    }
}

impl WebSocket {
    /// Connect and handshake. *timeout* is the idle limit for reads after the handshake (the
    /// socket timeout in Python); the handshake itself gets min(timeout, 15 s).
    pub async fn connect(
        url: &str,
        headers: &[(String, String)],
        timeout: Duration,
    ) -> Result<Self> {
        Self::connect_with_handshake_timeout(url, headers, timeout, Duration::from_secs(15)).await
    }

    pub async fn connect_with_handshake_timeout(
        url: &str,
        headers: &[(String, String)],
        timeout: Duration,
        handshake_timeout: Duration,
    ) -> Result<Self> {
        let deadline = timeout.min(handshake_timeout);
        let tcp_deadline = Instant::now() + deadline;
        let connect = async move {
            let (scheme, host, port, _) =
                split_url(url).ok_or_else(|| WsError::Io(format!("bad WebSocket URL {url}")))?;
            let secure = matches!(scheme.as_str(), "wss" | "https");
            let port = port.unwrap_or(if secure { 443 } else { 80 });
            let stream = connect_tcp(&host, port, &scheme, tcp_deadline).await?;
            let stream = if secure {
                tls_wrap(stream, &host).await?
            } else {
                stream
            };
            let mut request = url
                .into_client_request()
                .map_err(|e| WsError::Io(e.to_string()))?;
            for (name, value) in headers {
                if let (Ok(name), Ok(value)) = (
                    tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(name.as_bytes()),
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_str(value),
                ) {
                    request.headers_mut().insert(name, value);
                }
            }
            // Python's hand-rolled client has no message-size limit; a response can be large.
            let mut config = WebSocketConfig::default();
            config.max_message_size = None;
            config.max_frame_size = None;
            let (ws, _response) = client_async_with_config(request, stream, Some(config))
                .await
                .map_err(map_tungstenite)?;
            Ok::<_, WsError>(ws)
        };
        let ws = match tokio::time::timeout(deadline, connect).await {
            Ok(result) => result?,
            Err(_) => return Err(WsError::Timeout("the WebSocket handshake timed out".into())),
        };
        let (write, read) = ws.split();
        Ok(Self {
            write: Arc::new(Mutex::new(write)),
            read,
            timeout,
        })
    }

    pub fn sender(&self) -> SteerSender {
        SteerSender {
            write: self.write.clone(),
        }
    }

    pub async fn send_json(&self, obj: &Value) -> Result<()> {
        self.sender().send_json(obj).await
    }

    /// The next JSON text message. Ping is answered and pong ignored inside tungstenite's
    /// polling (a ping only surfaces here after the pong is queued); binary messages read as
    /// None, as in Python. A silent socket past the idle timeout is a Timeout; a close frame
    /// or a dropped socket is Closed.
    pub async fn recv_json(&mut self) -> Result<Option<Value>> {
        loop {
            let next = tokio::time::timeout(self.timeout, self.read.next()).await;
            let message = match next {
                Ok(Some(Ok(message))) => message,
                Ok(Some(Err(e))) => return Err(map_tungstenite(e)),
                Ok(None) => return Err(WsError::Closed("the connection closed".into())),
                Err(_) => return Err(WsError::Timeout("the WebSocket read timed out".into())),
            };
            match message {
                Message::Text(text) => {
                    return serde_json::from_str(&text)
                        .map(Some)
                        .map_err(|e| WsError::Io(e.to_string()))
                }
                Message::Binary(_) => return Ok(None),
                Message::Close(frame) => {
                    let detail = match frame {
                        Some(frame) => format!(
                            "closed by the server ({}) {}",
                            u16::from(frame.code),
                            frame.reason
                        ),
                        None => "closed by the server (0)".to_string(),
                    };
                    return Err(WsError::Closed(detail.trim().to_string()));
                }
                // Ping/Pong/Frame: keep reading (tungstenite queues the pong itself).
                _ => continue,
            }
        }
    }

    /// Close the connection, unblocking a read waiting in another task (dropping the halves
    /// does the same; this also sends the close frame first when it can).
    pub async fn close(&self) {
        let mut write = self.write.lock().await;
        let _ = write.send(Message::Close(None)).await;
        let _ = write.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn proxy_connect_uses_an_unambiguous_authority() {
        // test_ws_proxy_ipv6.py
        assert_eq!(authority("2001:db8::1", 443), "[2001:db8::1]:443");
        assert_eq!(authority("api.example.test", 443), "api.example.test:443");
    }

    #[test]
    fn proxy_selection_and_bypass() {
        let e = env(&[("https_proxy", "http://proxy.test:8080")]);
        assert_eq!(
            proxy_for_with_env("wss", "api.openai.com", &e).as_deref(),
            Some("http://proxy.test:8080")
        );
        // Loopback never goes through a proxy; NO_PROXY covers subdomains.
        assert_eq!(proxy_for_with_env("wss", "127.0.0.1", &e), None);
        let e = env(&[
            ("https_proxy", "http://proxy.test:8080"),
            ("no_proxy", ".openai.com, example.test:443"),
        ]);
        assert_eq!(proxy_for_with_env("wss", "api.openai.com", &e), None);
        assert_eq!(proxy_for_with_env("wss", "example.test", &e), None);
        assert!(proxy_for_with_env("wss", "other.test", &e).is_some());
        // A non-HTTP proxy scheme is not usable for CONNECT.
        let e = env(&[("https_proxy", "socks5://proxy.test:1080")]);
        assert_eq!(proxy_for_with_env("wss", "api.openai.com", &e), None);
    }
    #[test]
    fn interleave_alternates_address_families() {
        // Upstream 0b9b45f: resolver's first family leads, then alternate.
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        let ordered: Vec<SocketAddr> = interleave(vec![
            addr("[::1]:80"),
            addr("[::2]:80"),
            addr("127.0.0.1:80"),
            addr("[::3]:80"),
            addr("127.0.0.2:80"),
        ])
        .into_iter()
        .collect();
        assert_eq!(
            ordered,
            vec![
                addr("[::1]:80"),
                addr("127.0.0.1:80"),
                addr("[::2]:80"),
                addr("127.0.0.2:80"),
                addr("[::3]:80"),
            ]
        );
        // One family keeps resolver order; empty stays empty.
        let v4 = vec![addr("127.0.0.1:80"), addr("127.0.0.2:80")];
        assert_eq!(interleave(v4.clone()).into_iter().collect::<Vec<_>>(), v4);
        assert!(interleave(vec![]).is_empty());
    }

    #[tokio::test]
    async fn staggered_connect_skips_a_stalled_first_address() {
        // Upstream 0b9b45f: the first address stalls (never answers), the
        // stagger starts the loopback attempt and it wins well before the
        // shared deadline; the pending attempt is dropped with the winner.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let stall: SocketAddr = format!("192.0.2.1:{port}").parse().unwrap();
        let good: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let started = std::time::Instant::now();
        // The first attempt never answers; the stagger must start the second.
        let stream = connect_staggered_with(
            vec![stall, good],
            Instant::now() + Duration::from_secs(10),
            |target| {
                if target == stall {
                    Box::pin(futures_util::future::pending())
                } else {
                    Box::pin(TcpStream::connect(target))
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(stream.peer_addr().unwrap(), good);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        // A shared deadline bounds every attempt together.
        let err = connect_staggered_with(
            vec![stall],
            Instant::now() + Duration::from_millis(300),
            |_target| Box::pin(futures_util::future::pending()),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, WsError::Timeout(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(6));
    }
}
