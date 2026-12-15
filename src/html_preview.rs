//! Read-only web documents on a separate loopback origin, never on the authenticated application origin.
//!
//! Port of `html_preview.py`: a hand-written HTTP/1.1 server on `std::net::TcpListener`, thread per connection
//! (Python's `ThreadingHTTPServer` with daemon threads), started lazily by the first [`HtmlPreviews::url`] call.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const HTML_FILES: [&str; 2] = [".html", ".htm"];

pub const ASSET_MAX: u64 = 30_000_000;

/// `TYPES`: the only suffixes a preview may serve, with their Content-Type.
pub fn content_type(suffix: &str) -> Option<&'static str> {
    Some(match suffix {
        ".html" | ".htm" => "text/html; charset=utf-8",
        ".css" => "text/css; charset=utf-8",
        ".js" | ".mjs" => "text/javascript; charset=utf-8",
        ".json" => "application/json",
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".gif" => "image/gif",
        ".webp" => "image/webp",
        ".svg" => "image/svg+xml",
        ".ico" => "image/x-icon",
        ".avif" => "image/avif",
        ".woff" => "font/woff",
        ".woff2" => "font/woff2",
        ".ttf" => "font/ttf",
        ".otf" => "font/otf",
        ".mp4" => "video/mp4",
        ".webm" => "video/webm",
        ".mp3" => "audio/mpeg",
        ".wav" => "audio/wav",
        _ => return None,
    })
}

struct Inner {
    /// Grant token -> document directory, in minting order (the oldest is evicted past 128).
    roots: Vec<(String, PathBuf)>,
    port: Option<u16>,
    running: Option<Arc<AtomicBool>>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

pub struct HtmlPreviews {
    inner: Mutex<Inner>,
    shared: Mutex<Option<Arc<Shared>>>,
    asset_max: u64,
}

impl Default for HtmlPreviews {
    fn default() -> Self {
        Self::new()
    }
}

impl HtmlPreviews {
    pub fn new() -> Self {
        HtmlPreviews {
            inner: Mutex::new(Inner {
                roots: Vec::new(),
                port: None,
                running: None,
                accept_thread: None,
            }),
            shared: Mutex::new(None),
            asset_max: ASSET_MAX,
        }
    }

    /// Python tests monkeypatch `html_preview.ASSET_MAX`; this is the same knob per instance.
    pub fn with_asset_max(asset_max: u64) -> Self {
        HtmlPreviews {
            asset_max,
            ..Self::new()
        }
    }

    /// The preview server's port once started (`httpd.server_port`), `None` before the first [`url`](Self::url)
    /// and after [`close`](Self::close).
    pub fn port(&self) -> Option<u16> {
        self.inner.lock().unwrap().port
    }

    pub fn root_count(&self) -> usize {
        self.inner.lock().unwrap().roots.len()
    }

    pub fn url(&self, path: &Path) -> std::io::Result<String> {
        // Only the authenticated file endpoints mint a grant, after resolving the session's allowed roots.
        let mut inner = self.inner.lock().unwrap();
        if inner.port.is_none() {
            let listener = TcpListener::bind(("127.0.0.1", 0))?;
            let port = listener.local_addr()?.port();
            let running = Arc::new(AtomicBool::new(true));
            let shared = Arc::new(Shared {
                roots: Mutex::new(Vec::new()),
                port,
                asset_max: self.asset_max,
            });
            // The accept thread reads grants from `shared`; `url` mirrors `inner.roots` into it on every mint.
            let thread = {
                let running = Arc::clone(&running);
                let shared = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name("freehand-html-preview".into())
                    .spawn(move || accept_loop(listener, shared, running))?
            };
            inner.port = Some(port);
            inner.running = Some(running);
            inner.accept_thread = Some(thread);
            self.shared.lock().unwrap().replace(shared);
        }
        let root = path.parent().map_or_else(PathBuf::new, Path::to_path_buf);
        let grant = match inner.roots.iter().find(|(_, value)| *value == root) {
            Some((key, _)) => key.clone(),
            None => {
                let grant = token_urlsafe(24);
                if inner.roots.len() >= 128 {
                    inner.roots.remove(0);
                }
                inner.roots.push((grant.clone(), root));
                grant
            }
        };
        if let Some(shared) = self.shared.lock().unwrap().as_ref() {
            *shared.roots.lock().unwrap() = inner.roots.clone();
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(format!(
            "http://127.0.0.1:{}/{}/{}",
            inner.port.unwrap(),
            grant,
            quote(&name)
        ))
    }

    pub fn close(&self) {
        let (port, running, thread) = {
            let mut inner = self.inner.lock().unwrap();
            inner.roots.clear();
            (
                inner.port.take(),
                inner.running.take(),
                inner.accept_thread.take(),
            )
        };
        *self.shared.lock().unwrap() = None;
        if let (Some(port), Some(running)) = (port, running) {
            running.store(false, Ordering::SeqCst);
            // Wake the accept loop so it notices; Python's shutdown() does the same dance.
            let _ = TcpStream::connect(("127.0.0.1", port));
        }
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

// The accept thread needs the grants and the port without borrowing `HtmlPreviews`; `url` mirrors the grant
// list into this shared cell on every mint. (Python reads `self.roots` under the same lock from the handler.)
struct Shared {
    roots: Mutex<Vec<(String, PathBuf)>>,
    port: u16,
    asset_max: u64,
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>, running: Arc<AtomicBool>) {
    for stream in listener.incoming() {
        if !running.load(Ordering::SeqCst) {
            return;
        }
        match stream {
            Ok(stream) => {
                let shared = Arc::clone(&shared);
                let _ = std::thread::spawn(move || handle(stream, &shared));
            }
            Err(_) => return,
        }
    }
}

fn handle(stream: TcpStream, shared: &Shared) {
    let _ = serve(stream, shared);
}

fn serve(mut stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        // BaseHTTPRequestHandler answers unimplemented methods with 501.
        return respond(
            &mut stream,
            shared.port,
            501,
            b"Unsupported method.",
            "text/plain; charset=utf-8",
            "",
        );
    }
    if headers.get("host").map(String::as_str) != Some(&format!("127.0.0.1:{}", shared.port)) {
        return respond(
            &mut stream,
            shared.port,
            403,
            b"Not a local preview address.",
            "text/plain; charset=utf-8",
            "",
        );
    }
    let (status, body, kind, grant) = document(shared, target);
    respond(&mut stream, shared.port, status, &body, kind, &grant)
}

/// The `do_GET` body: `(status, body, content-type, grant-for-the-CSP)`.
fn document(shared: &Shared, target: &str) -> (u16, Vec<u8>, &'static str, String) {
    let not_found = || {
        (
            404,
            b"Preview file not found.".to_vec(),
            "text/plain; charset=utf-8",
            String::new(),
        )
    };
    let path_only = target.split(['?', '#']).next().unwrap_or_default();
    let decoded = unquote(path_only);
    let parts: Vec<&str> = decoded.split('/').collect();
    let grant = if parts.len() > 2 { parts[1] } else { "" };
    let relative: &[&str] = if parts.len() > 2 { &parts[2..] } else { &[] };
    let root = shared
        .roots
        .lock()
        .unwrap()
        .iter()
        .find(|(key, _)| key == grant)
        .map(|(_, root)| root.clone());
    // Hidden folders may hold credentials, not page assets. Recheck symlinks after files change on disk.
    if root.is_none()
        || relative.is_empty()
        || relative.iter().any(|p| {
            p.is_empty()
                || p.starts_with('.')
                || p.contains('\\')
                || p.chars().any(|c| (c as u32) < 32)
        })
    {
        return not_found();
    }
    let root = root.unwrap();
    let mut joined = root.clone();
    for part in relative {
        joined.push(part);
    }
    let Ok(path) = joined.canonicalize() else {
        return not_found();
    };
    let suffix = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    let Some(kind) = content_type(&suffix) else {
        return not_found();
    };
    if !path.ancestors().skip(1).any(|parent| parent == root) || !path.is_file() {
        return not_found();
    }
    let Ok(mut file) = std::fs::File::open(&path) else {
        return not_found();
    };
    match file.metadata() {
        Ok(meta) if meta.len() > shared.asset_max => {
            return (
                413,
                b"This preview asset is too large.".to_vec(),
                "text/plain; charset=utf-8",
                String::new(),
            )
        }
        Ok(_) => {}
        Err(_) => return not_found(),
    }
    let mut body = Vec::new();
    if std::io::Read::by_ref(&mut file)
        .take(shared.asset_max + 1)
        .read_to_end(&mut body)
        .is_err()
    {
        return not_found();
    }
    if body.len() as u64 > shared.asset_max {
        return (
            413,
            b"This preview asset is too large.".to_vec(),
            "text/plain; charset=utf-8",
            String::new(),
        );
    }
    (200, body, kind, grant.to_string())
}

fn respond(
    stream: &mut TcpStream,
    port: u16,
    status: u16,
    body: &[u8],
    kind: &str,
    grant: &str,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Request Entity Too Large",
        501 => "Unsupported method",
        _ => "",
    };
    // The opaque sandbox can read its own static assets, including ES modules, but carries no app authority.
    let source = if grant.is_empty() {
        "'none'".to_string()
    } else {
        format!("http://127.0.0.1:{port}/{grant}/")
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {kind}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Content-Security-Policy: sandbox allow-scripts; default-src 'none'; \
         script-src 'unsafe-inline' {source}; style-src 'unsafe-inline' {source}; \
         img-src data: blob: {source}; font-src data: {source}; media-src {source}; \
         connect-src {source}; base-uri 'none'; form-action 'none'; object-src 'none'\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

/// `urllib.parse.quote(name, safe='')`: everything but unreserved `A-Za-z0-9_.-~` is percent-encoded.
fn quote(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `urllib.parse.unquote`: percent-decode, invalid sequences left as-is, bytes decoded as UTF-8 with replacement.
fn unquote(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && (bytes[i + 1] as char).is_ascii_hexdigit()
            && (bytes[i + 2] as char).is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
            out.push(u8::from_str_radix(hex, 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `secrets.token_urlsafe(n)`: `n` random bytes, base64url without padding.
fn token_urlsafe(n: usize) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = vec![0u8; n];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !filled {
        // No urandom (non-Unix): stretch time/pid/counter through SHA-256. Grants only gate loopback reads of
        // files the user already previewed, but keep them unguessable where the OS offers randomness.
        use sha2::{Digest as _, Sha256};
        let seed = format!(
            "{}:{}:{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let digest = Sha256::digest(seed.as_bytes());
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = digest[i % digest.len()];
        }
    }
    crate::auth::b64url(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "freehand-preview-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    struct Response {
        status: u16,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    fn fetch(url: &str) -> Response {
        fetch_as(url, "GET", None)
    }

    fn fetch_as(url: &str, method: &str, host: Option<&str>) -> Response {
        let rest = url.strip_prefix("http://").unwrap();
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let mut stream = TcpStream::connect(authority).unwrap();
        let host = host.unwrap_or(authority);
        stream
            .write_all(
                format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let mut lines = head.lines();
        let status: u16 = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        Response {
            status,
            headers,
            body: raw[split + 4..].to_vec(),
        }
    }

    fn document(tag: &str) -> (HtmlPreviews, PathBuf, String) {
        let cwd = tempdir(tag);
        let folder = cwd.join("site");
        std::fs::create_dir_all(&folder).unwrap();
        let name = "页面 #1 & draft.HTML";
        std::fs::write(
            folder.join(name),
            "<!doctype html><h1>Document</h1><script>window.localOnly = true</script>",
        )
        .unwrap();
        let previews = HtmlPreviews::new();
        let url = previews.url(&folder.join(name)).unwrap();
        (previews, folder, url)
    }

    #[test]
    fn html_gets_an_isolated_origin() {
        let (previews, folder, url) = document("origin");
        let response = fetch(&url);
        assert_eq!(response.status, 200);
        assert_eq!(
            response.body,
            std::fs::read(folder.join("页面 #1 & draft.HTML")).unwrap()
        );
        assert_eq!(response.headers["content-type"], "text/html; charset=utf-8");
        let policy = &response.headers["content-security-policy"];
        assert!(policy.contains("sandbox allow-scripts; default-src 'none'"));
        assert!(!policy.contains("allow-same-origin"));
        assert!(policy.contains("base-uri 'none'") && policy.contains("form-action 'none'"));
        assert_eq!(response.headers["access-control-allow-origin"], "*");
        assert!(!response.headers.contains_key("set-cookie"));
        assert_eq!(response.headers["referrer-policy"], "no-referrer");
        assert_eq!(response.headers["cache-control"], "no-store");
        assert_eq!(response.headers["x-content-type-options"], "nosniff");
        assert_eq!(fetch_as(&url, "POST", None).status, 501);
        assert_eq!(fetch_as(&url, "GET", Some("foreign.example")).status, 403);
        previews.close();
    }

    #[test]
    fn assets_are_relative_bounded_and_do_not_serve_other_files() {
        let (previews, folder, url) = document("assets");
        let cwd = folder.parent().unwrap().to_path_buf();
        let base = format!("{}/", url.rsplit_once('/').unwrap().0);
        std::fs::create_dir_all(folder.join("assets")).unwrap();
        for name in [
            "style.css",
            "main.js",
            "module.mjs",
            "data.json",
            "picture.png",
            "font.woff2",
            "other.htm",
        ] {
            std::fs::write(folder.join("assets").join(name), b"local resource").unwrap();
            let response = fetch(&format!("{base}assets/{name}?v=2"));
            assert_eq!(response.status, 200, "{name}");
            assert_eq!(response.body, b"local resource");
        }
        for name in ["private.txt", ".env", "auth.json", "outside.css"] {
            std::fs::write(cwd.join(name), "must not be served").unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(cwd.join("outside.css"), folder.join("secret.css")).unwrap();
            std::os::unix::fs::symlink(&cwd, folder.join("assets").join("nested")).unwrap();
        }
        std::fs::write(folder.join("private.txt"), "must not be served").unwrap();
        std::fs::write(folder.join(".hidden.json"), "{}").unwrap();
        std::fs::create_dir_all(folder.join(".hidden-dir")).unwrap();
        std::fs::write(folder.join(".hidden-dir").join("data.json"), "{}").unwrap();
        for path in [
            "../outside.css",
            "%2e%2e/outside.css",
            "%2fetc/hosts",
            "secret.css",
            "private.txt",
            "assets/nested/outside.css",
            "assets/%2e%2e/%2e%2e/auth.json",
            "%00.css",
            "..%5coutside.css",
            "",
            "assets/",
            "/etc/hosts",
            "missing.css",
            ".hidden.json",
            ".hidden-dir/data.json",
        ] {
            assert_eq!(fetch(&format!("{base}{path}")).status, 404, "{path}");
        }
        let origin = url.split('/').take(3).collect::<Vec<_>>().join("/");
        assert_eq!(fetch(&format!("{origin}/unknown/index.html")).status, 404);
        assert_eq!(fetch(&format!("{origin}/api/state")).status, 404);
        previews.close();

        let small = HtmlPreviews::with_asset_max(2);
        let url = small.url(&folder.join("assets").join("main.js")).unwrap();
        assert_eq!(fetch(&url).status, 413);
        small.close();
    }

    #[test]
    fn preview_service_starts_lazily_and_closes() {
        let previews = HtmlPreviews::new();
        assert_eq!(previews.port(), None);
        let folder = tempdir("lazy");
        std::fs::write(folder.join("index.html"), "<h1>x</h1>").unwrap();
        let url = previews.url(&folder.join("index.html")).unwrap();
        assert!(previews.port().is_some());
        // The same directory reuses its grant.
        assert_eq!(previews.url(&folder.join("index.html")).unwrap(), url);
        assert_eq!(previews.root_count(), 1);
        previews.close();
        assert_eq!(previews.port(), None);
        assert_eq!(previews.root_count(), 0);
    }

    #[test]
    fn grants_are_evicted_past_128_roots() {
        let previews = HtmlPreviews::new();
        let base = tempdir("evict");
        let mut first = String::new();
        for i in 0..129 {
            let url = previews
                .url(&base.join(format!("dir{i}")).join("index.html"))
                .unwrap();
            if i == 0 {
                first = url;
            }
        }
        assert_eq!(previews.root_count(), 128);
        assert_eq!(fetch(&first).status, 404);
        previews.close();
    }

    #[test]
    fn quote_and_unquote_round_trip() {
        assert_eq!(
            quote("页面 #1 & draft.HTML"),
            "%E9%A1%B5%E9%9D%A2%20%231%20%26%20draft.HTML"
        );
        assert_eq!(unquote("%2e%2e/%00.css"), "../\0.css");
        assert_eq!(unquote("%zz%2"), "%zz%2");
        assert_eq!(content_type(".html"), Some("text/html; charset=utf-8"));
        assert_eq!(content_type(".txt"), None);
        assert!(HTML_FILES.contains(&".htm"));
    }
}
