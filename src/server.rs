//! `freehand web`: the sessions of this machine in a browser window, and what the desktop
//! app shows. Parity port of `server.py`.
//!
//! A small HTTP server on the loopback interface. It serves the page in web/ (embedded in
//! the binary, the files unchanged) and a JSON API over the same sessions the terminal
//! interface uses (control.rs runs them), with one stream of events per session
//! (server-sent events).
//!
//! Whoever can call this API can run commands as you, so three things keep it to the
//! person who started it:
//! - it listens on 127.0.0.1 only;
//! - every request needs the token made at startup. The address `freehand web` opens
//!   carries it once; the page keeps it in this origin's storage and sends it with each
//!   request. URLs the browser loads itself (images, PDFs, EventSource, downloads and the
//!   UI bootstrap) use short-lived, path-scoped tickets instead of the token;
//! - the Host header must be this server's own, so a foreign name that was pointed at
//!   127.0.0.1 (DNS rebinding) is refused, and a request that changes something must come
//!   from this server's own page (Origin).
//!
//! The HTTP layer is hand-written on `std::net` (a thread per connection, HTTP/1.1
//! keep-alive), mirroring Python's ThreadingHTTPServer: handlers block for as long as a
//! turn, a shell command or an event stream takes, and the reply headers, status codes
//! and connection handling stay exactly the original's.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::agent::VERSION;
use crate::auth;
pub use crate::control::ApiError;
use crate::control::{history, history_each, ControlError, Controller, IMAGES_MAX};
use crate::html_preview::{HtmlPreviews, HTML_FILES};
use crate::repo_ops;
use crate::workbench::{self, Failure as WorkbenchFailure, Workbench, WorkbenchError};
use crate::workbench_host::WorkbenchHost;
use crate::{
    attachments, connections, copilot, export, gitflow, mcp, model_catalog, modelicons, present,
    providers, session, usercommands, workbench_state,
};

const PING_S: f64 = 15.0; // a comment line this often keeps an idle event stream open
const TICKET_TTL_S: f64 = 1800.0; // a short-lived, path-scoped ticket for URLs without headers
const TICKET_ROUTES: [&str; 5] = ["images", "queued-images", "file", "pdf", "events"];
const BODY_MAX: i64 = 64_000_000; // a message may carry a few images
                                  // Bounds on unauthenticated connections, checked before any auth: a peer that
                                  // connects and then dribbles or floods a request head must not pin a thread or
                                  // grow memory without limit (the container deployment listens on 0.0.0.0).
const MAX_CONNECTIONS: usize = 256; // concurrent connection threads; excess is dropped
const READ_TIMEOUT: Duration = Duration::from_secs(30); // per-read; SSE only writes
const WRITE_TIMEOUT: Duration = Duration::from_secs(30); // per-write; progress resets it
const REQUEST_LINE_MAX: usize = 16 * 1024;
const HEADER_LINE_MAX: usize = 16 * 1024;
const HEADERS_TOTAL_MAX: usize = 64 * 1024; // all header lines together, CRLFs included
const IMAGE_MAX: usize = attachments::OUTPUT_MAX; // prepared attachments and file previews
const FILES_MAX: usize = 20000; // files looked through for an @ mention
const MAX_LISTED: usize = 60; // projects in the sidebar, and sessions sent for each, at first
/// The page's own slash commands: a command file or skill of the same name does not take
/// their place.
const PAGE_COMMANDS: [&str; 17] = [
    "new", "model", "effort", "diff", "undo", "rewind", "context", "rename", "export", "copy",
    "mcp", "skills", "login", "settings", "help", "pin", "archive",
];
const DOWNLOAD_MAX: u64 = 100_000_000;
const TEXT_PREVIEW_MAX: u64 = 2_000_000;

/// What the page may change in config.json, and the values each takes (null: back to the
/// default).
fn settings_values(key: &str) -> Option<Vec<Value>> {
    match key {
        "show_thinking" => Some(vec![
            Value::Null,
            json!("titles"),
            json!("full"),
            json!("off"),
        ]),
        "web_theme" => Some(vec![
            Value::Null,
            json!("system"),
            json!("light"),
            json!("dark"),
        ]),
        "notify" => Some(vec![
            Value::Null,
            json!("bell"),
            json!("system"),
            json!("off"),
        ]),
        "progress_updates" | "next_question" | "subagents_enabled" => {
            Some(vec![Value::Null, json!(false), json!(true)])
        }
        _ => None,
    }
}

/// Whether the page may set *key* to *value* (null: back to the default). The
/// subagent limits are numbers and the subagent model a name, so they validate by
/// shape instead of by enumeration.
fn settings_value_ok(key: &str, value: &Value) -> bool {
    match key {
        "subagent_max_total" => {
            value.is_null() || value.as_i64().is_some_and(|n| (0..=1024).contains(&n))
        }
        "subagent_max_concurrent" => {
            value.is_null() || value.as_i64().is_some_and(|n| (1..=1024).contains(&n))
        }
        "subagent_model" => {
            value.is_null()
                || value
                    .as_str()
                    .is_some_and(|m| !m.trim().is_empty() && m.chars().count() <= 256)
        }
        _ => settings_values(key).is_some_and(|values| values.contains(value)),
    }
}

const SETTINGS_KEYS: [&str; 9] = [
    "show_thinking",
    "web_theme",
    "notify",
    "progress_updates",
    "next_question",
    "subagents_enabled",
    "subagent_max_total",
    "subagent_max_concurrent",
    "subagent_model",
];

/// The services with an API key: name -> (label, provider, env), in SERVICES order.
fn keys() -> Vec<(String, String, String, String)> {
    session::services()
        .iter()
        .filter_map(|(name, spec)| {
            let spec = spec.as_object()?;
            let env = spec.get("api_key_env").and_then(Value::as_str)?;
            Some((
                name.clone(),
                format!("{} API key", py_str(spec.get("label"))),
                py_str(spec.get("provider")),
                env.to_string(),
            ))
        })
        .collect()
}

/// How a route can fail, and the reply each failure gets (the original's except chain).
#[derive(Debug)]
enum Failure {
    Api(ApiError),
    Workbench(WorkbenchError),
    /// ControlError / SettingsError: 409, code "refused", with the detail kept apart.
    Refused(ControlError),
    /// A failure nobody planned for, said as one.
    Unexpected(String),
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Failure::Api(error)
    }
}

impl From<WorkbenchError> for Failure {
    fn from(error: WorkbenchError) -> Self {
        Failure::Workbench(error)
    }
}

impl From<ControlError> for Failure {
    fn from(error: ControlError) -> Self {
        Failure::Refused(error)
    }
}

impl From<WorkbenchFailure> for Failure {
    fn from(error: WorkbenchFailure) -> Self {
        match error {
            WorkbenchFailure::Workbench(error) => Failure::Workbench(error),
            WorkbenchFailure::Api(error) => Failure::Api(error),
            WorkbenchFailure::Control(error) => Failure::Refused(error),
        }
    }
}

impl From<session::SettingsError> for Failure {
    fn from(error: session::SettingsError) -> Self {
        Failure::Refused(ControlError {
            message: error.0,
            detail: String::new(),
        })
    }
}

type RouteResult<T> = Result<T, Failure>;

fn unexpected(detail: String) -> Failure {
    Failure::Unexpected(detail)
}

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn py_str(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// `secrets.token_urlsafe(24)`: 24 random bytes, base64url without padding.
fn token_urlsafe() -> String {
    let mut bytes = [0u8; 24];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !filled {
        // No urandom (a platform without one): time and pid through xorshift, still
        // unguessable enough for a loopback token's fallback path.
        let mut state =
            (now_s() * 1e9) as u64 ^ (u64::from(std::process::id()) << 32) ^ 0x9e37_79b9;
        for byte in &mut bytes {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = (state >> 32) as u8;
        }
    }
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The hub token: `FREEHAND_WEB_TOKEN` when set (container deployment behind a
/// reverse proxy, where the address is known ahead of time), else a fresh random
/// one per process, as upstream.
fn hub_token() -> String {
    match std::env::var("FREEHAND_WEB_TOKEN") {
        Ok(token) if !token.is_empty() => token,
        _ => token_urlsafe(),
    }
}

/// `hmac.compare_digest` on the token bytes.
fn compare_digest(given: &str, token: &str) -> bool {
    let (given, token) = (given.as_bytes(), token.as_bytes());
    if given.len() != token.len() {
        return false;
    }
    given
        .iter()
        .zip(token)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn expand_user(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" || text.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(text.trim_start_matches("~/").trim_start_matches('~'));
        }
    }
    path.to_path_buf()
}

// ---- the page itself ------------------------------------------------------------------ //

#[derive(rust_embed::RustEmbed)]
#[folder = "src/web"]
struct WebAssets;

/// Every file of the page, by the address it is asked for at, read once: the page a
/// server hands out is the one it was started with, so an update on disk does not pair a
/// new page with the old API until the server restarts. (Embedded in the binary: the
/// files are the original's, unchanged.)
fn static_files() -> &'static HashMap<String, (Vec<u8>, &'static str)> {
    static FILES: OnceLock<HashMap<String, (Vec<u8>, &'static str)>> = OnceLock::new();
    FILES.get_or_init(|| {
        let types: HashMap<&str, &'static str> = HashMap::from([
            (".html", "text/html; charset=utf-8"),
            (".js", "text/javascript; charset=utf-8"),
            (".css", "text/css; charset=utf-8"),
            (".svg", "image/svg+xml"),
        ]);
        let mut files = HashMap::new();
        for name in WebAssets::iter() {
            let suffix = name.rfind('.').map(|at| &name[at..]).unwrap_or_default();
            if let Some(kind) = types.get(suffix) {
                if let Some(file) = WebAssets::get(&name) {
                    let route = if name.as_ref() == "index.html" {
                        "/".to_string()
                    } else {
                        format!("/{name}")
                    };
                    files.insert(route, (file.data.into_owned(), *kind));
                }
            }
        }
        files
    })
}

/// The page with the chosen theme already on it: the opening animation and the first
/// paint come before the script that asks for the settings, and would otherwise be in
/// the system's colours.
fn themed(page: &[u8]) -> Vec<u8> {
    let theme = session::load_settings()
        .get("web_theme")
        .and_then(Value::as_str)
        .unwrap_or("dark")
        .to_string();
    if theme != "light" && theme != "dark" {
        return page.to_vec();
    }
    let needle = b"<html lang=\"en\">";
    if let Some(at) = page
        .windows(needle.len())
        .position(|window| window == needle)
    {
        let mut out = Vec::with_capacity(page.len() + 24);
        out.extend_from_slice(&page[..at]);
        out.extend_from_slice(format!("<html lang=\"en\" data-theme=\"{theme}\">").as_bytes());
        out.extend_from_slice(&page[at + needle.len()..]);
        out
    } else {
        page.to_vec()
    }
}

// ---- files a reply links to ------------------------------------------------------------ //

// A reply may point at a document, not launch a program. Unknown types can still be
// revealed or downloaded.
const PREVIEW_FILES: [&str; 10] = [
    ".pdf", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".tif", ".tiff", ".bmp", ".heic",
];
const OPEN_FILES: [&str; 24] = [
    ".pdf", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".tif", ".tiff", ".bmp", ".heic", ".txt",
    ".md", ".csv", ".tsv", ".json", ".log", ".rtf", ".docx", ".xlsx", ".pptx", ".odt", ".ods",
    ".odp", ".svg",
];
const EDITOR_FILES: [&str; 46] = [
    ".txt",
    ".md",
    ".markdown",
    ".json",
    ".jsonl",
    ".log",
    ".csv",
    ".tsv",
    ".yaml",
    ".yml",
    ".toml",
    ".ini",
    ".cfg",
    ".xml",
    ".svg",
    ".css",
    ".scss",
    ".less",
    ".js",
    ".mjs",
    ".cjs",
    ".jsx",
    ".ts",
    ".tsx",
    ".py",
    ".pyi",
    ".rb",
    ".go",
    ".rs",
    ".java",
    ".c",
    ".h",
    ".cpp",
    ".hpp",
    ".cs",
    ".swift",
    ".kt",
    ".sh",
    ".bash",
    ".zsh",
    ".sql",
    ".r",
    ".vue",
    ".svelte",
    ".html",
    ".htm",
];

fn suffix(path: &Path) -> String {
    path.extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

fn percent_decode(text: &str, plus_as_space: bool) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or_default();
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `urllib.parse.quote(text, safe="")`.
fn percent_quote(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn workdir_of(c: &Controller) -> PathBuf {
    let cfg = c.agent_cfg();
    let workdir = py_str(cfg.get("workdir"));
    let base = if workdir.is_empty() {
        c.cwd().to_path_buf()
    } else {
        PathBuf::from(workdir)
    };
    repo_ops::resolve(&expand_user(&base))
}

/// Use the session's actual cwd (also for No project), never the server's launch
/// directory. Resolve symlinks before checking the same roots and registered Git
/// worktrees used for reply images. A link in a reply is not permission to read or open
/// unrelated files elsewhere on the machine.
fn linked_file(c: &Controller, raw: Option<&Value>) -> Result<PathBuf, ApiError> {
    let raw = match raw {
        Some(Value::String(raw)) if !raw.is_empty() && !raw.chars().any(|ch| (ch as u32) < 32) => {
            raw.clone()
        }
        _ => return Err(ApiError::new(400, "That is not a local file path.")),
    };
    let mut raw = raw;
    if raw.to_lowercase().starts_with("file:") {
        let rest = &raw[5..];
        let (netloc, path) = if let Some(rest) = rest.strip_prefix("//") {
            match rest.find('/') {
                Some(at) => (&rest[..at], &rest[at..]),
                None => (rest, ""),
            }
        } else {
            ("", rest)
        };
        let path = path.split(['?', '#']).next().unwrap_or_default();
        if !matches!(netloc, "" | "localhost") || !path.starts_with('/') {
            return Err(ApiError::new(400, "That is not a local file path."));
        }
        raw = path.to_string();
        #[cfg(windows)]
        {
            let bytes = raw.as_bytes();
            if bytes.len() > 3
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
                && bytes[3] == b'/'
            {
                raw = raw[1..].to_string();
            }
        }
    } else if has_scheme(&raw) {
        return Err(ApiError::new(400, "That is not a local file path."));
    }
    let raw = percent_decode(&raw, false);
    if raw.starts_with("//") || raw.starts_with("\\\\") || raw.chars().any(|ch| (ch as u32) < 32) {
        return Err(ApiError::new(400, "That is not a local file path."));
    }
    let workdir = workdir_of(c);
    let roots = [
        workdir.clone(),
        repo_ops::resolve(c.dir()),
        repo_ops::resolve(&std::env::temp_dir()),
        repo_ops::resolve(Path::new("/tmp")),
    ];
    let given = expand_user(Path::new(&raw));
    let path = repo_ops::resolve(&if given.is_absolute() {
        given
    } else {
        workdir.join(given)
    });
    if !roots
        .iter()
        .any(|root| &path == root || path.starts_with(root))
        && !repo_ops::in_related_worktree(&workdir, &path)
    {
        return Err(ApiError::new(
            404,
            "This file is outside the session's working directory, its Git worktrees, \
             and the session or temporary directories.",
        ));
    }
    if !path.is_file() {
        return Err(ApiError::new(
            404,
            "This file no longer exists, or is not a regular file.",
        ));
    }
    Ok(path)
}

fn has_scheme(raw: &str) -> bool {
    // ^[a-zA-Z][a-zA-Z0-9+.-]*: (a Windows drive path is not a scheme there)
    let bytes = raw.as_bytes();
    if cfg!(windows)
        && bytes.len() > 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
    {
        return false;
    }
    if !bytes.first().is_some_and(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    for byte in &bytes[1..] {
        if *byte == b':' {
            return true;
        }
        if !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-')) {
            return false;
        }
    }
    false
}

fn linked_file_info(path: &Path) -> Map<String, Value> {
    // The executable bit is not meaningful on Windows; the extension allowlist still
    // applies there.
    let ext = suffix(path);
    let can_open = OPEN_FILES.contains(&ext.as_str()) && (cfg!(windows) || !is_executable(path));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    obj(json!({
        "path": path.to_string_lossy(),
        "name": name,
        "can_open": can_open,
        "can_browse": HTML_FILES.contains(&ext.as_str()),
        "can_edit": EDITOR_FILES.contains(&ext.as_str())
            || matches!(name.as_str(), "Makefile" | "Dockerfile"),
        "can_preview": can_open && cfg!(target_os = "macos")
            && PREVIEW_FILES.contains(&ext.as_str()),
        "reveal_label": if cfg!(target_os = "macos") { "Show in Finder" } else { "Show in folder" },
    }))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}
#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    false
}

fn file_preview(path: &Path) -> Result<Map<String, Value>, ApiError> {
    // Only data; executable documents are served separately by HTMLPreviews.
    let info = linked_file_info(path);
    let ext = suffix(path);
    let image = matches!(ext.as_str(), ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp");
    if matches!(
        ext.as_str(),
        ".docx" | ".xlsx" | ".pptx" | ".odt" | ".ods" | ".odp" | ".zip"
    ) {
        return Err(ApiError::new(
            415,
            "This document type has no inline preview. \
             Download it or open it with an app instead.",
        )
        .extra("file", Value::Object(info)));
    }
    if ext == ".pdf" {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if size > 30_000_000 {
            return Err(ApiError::new(
                413,
                "PDF preview is limited to 30 MB. Use Download or Open in app.",
            )
            .extra("file", Value::Object(info)));
        }
        let mut head = [0u8; 5];
        let read = std::fs::File::open(path)
            .and_then(|mut file| file.read(&mut head))
            .unwrap_or(0);
        if !head[..read].starts_with(b"%PDF-") {
            return Err(ApiError::new(415, "This file does not look like a PDF.")
                .extra("file", Value::Object(info)));
        }
        let mut out = info;
        out.insert("kind".into(), json!("pdf"));
        out.insert("size".into(), json!(size));
        return Ok(out);
    }
    let limit = if image {
        IMAGE_MAX as u64
    } else {
        TEXT_PREVIEW_MAX
    };
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size > limit {
        return Err(ApiError::new(
            413,
            format!(
                "This file is too large to preview (limit {} MB). \
                 Download it or open it with an app instead.",
                limit / 1_000_000
            ),
        )
        .extra("file", Value::Object(info)));
    }
    if image {
        let mut out = info;
        out.insert("kind".into(), json!("image"));
        out.insert("size".into(), json!(size));
        return Ok(out);
    }
    let data = std::fs::read(path)
        .map_err(|_| ApiError::new(404, "This file could not be found or read."))?;
    if data.len() as u64 > limit {
        return Err(ApiError::new(
            413,
            "This file grew beyond the preview limit. Download it instead.",
        )
        .extra("file", Value::Object(info)));
    }
    let text = String::from_utf8(data.clone())
        .map(|text| text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
        .map_err(|_| {
            ApiError::new(
                415,
                "This is a binary file or not UTF-8 text. \
                 Download it or open it with an app instead.",
            )
            .extra("file", Value::Object(info.clone()))
        })?;
    if text
        .chars()
        .any(|ch| (ch as u32) < 32 && !matches!(ch, '\n' | '\r' | '\t' | '\u{c}'))
    {
        return Err(ApiError::new(
            415,
            "This is a binary file or not UTF-8 text. \
             Download it or open it with an app instead.",
        )
        .extra("file", Value::Object(info)));
    }
    if matches!(ext.as_str(), ".csv" | ".tsv") {
        let delimiter = if ext == ".tsv" { '\t' } else { ',' };
        let mut rows: Vec<Vec<String>> = workbench::csv_rows(&text, delimiter)
            .into_iter()
            .map(|row| row.into_iter().take(100).collect())
            .collect();
        let cut = rows.len() > 1000;
        rows.truncate(1000);
        let mut out = info;
        out.insert("kind".into(), json!("csv"));
        out.insert("size".into(), json!(data.len()));
        out.insert("rows".into(), json!(rows));
        out.insert("cut".into(), json!(cut));
        return Ok(out);
    }
    let mut out = info;
    let kind = if out.get("can_browse") == Some(&Value::Bool(true)) {
        "html"
    } else {
        "text"
    };
    out.insert("kind".into(), json!(kind));
    out.insert("size".into(), json!(data.len()));
    out.insert("text".into(), json!(text));
    Ok(out)
}

fn linked_file_action(
    path: &Path,
    action: &str,
    browser_url: &str,
    editor: &str,
) -> Result<(), ApiError> {
    let info = linked_file_info(path);
    if !matches!(action, "open" | "reveal" | "preview" | "browser" | "editor") {
        return Err(ApiError::new(400, "Unknown file action."));
    }
    if action == "open" && info.get("can_open") != Some(&Value::Bool(true)) {
        return Err(ApiError::new(
            415,
            "This type of file is not opened automatically. Use Show in folder or Download instead.",
        ));
    }
    if action == "preview" && info.get("can_preview") != Some(&Value::Bool(true)) {
        return Err(ApiError::new(
            415,
            "Preview is available for PDFs and images on macOS.",
        ));
    }
    if action == "browser"
        && (info.get("can_browse") != Some(&Value::Bool(true)) || browser_url.is_empty())
    {
        return Err(ApiError::new(
            415,
            "Open in browser is available for HTML pages.",
        ));
    }
    if action == "editor"
        && (info.get("can_edit") != Some(&Value::Bool(true))
            || !matches!(editor, "code" | "cursor" | "windsurf" | "zed"))
    {
        return Err(ApiError::new(
            415,
            "Choose a supported editor and a text or code file.",
        ));
    }
    let target = if action == "browser" {
        browser_url.to_string()
    } else {
        path.to_string_lossy().into_owned()
    };
    let args: Vec<String> = if action == "editor" {
        if cfg!(windows) {
            // The editor is a .cmd file on Windows; see workbench::windows_editor_command.
            match workbench::windows_editor_command(editor, path, None) {
                Ok(command) => {
                    let mut cmd = repo_ops::editor_command_process(&command);
                    return run_linked_file_command(&mut cmd, action);
                }
                Err(exc) => return Err(ApiError::new(exc.status as u16, exc.message)),
            }
        } else if cfg!(target_os = "macos") {
            let app = match editor {
                "code" => "Visual Studio Code",
                "cursor" => "Cursor",
                "windsurf" => "Windsurf",
                _ => "Zed",
            };
            vec![
                "/usr/bin/open".into(),
                "-a".into(),
                app.into(),
                target.clone(),
            ]
        } else {
            vec![editor.into(), target.clone()]
        }
    } else if cfg!(target_os = "macos") {
        let mut args = vec!["/usr/bin/open".to_string()];
        match action {
            "reveal" => args.push("-R".into()),
            "preview" => args.extend(["-a".into(), "Preview".into()]),
            _ => {}
        }
        args.push(target.clone());
        args
    } else if cfg!(windows) {
        if matches!(action, "open" | "browser") {
            // os.startfile in the original.
            vec![
                "cmd".into(),
                "/C".into(),
                "start".into(),
                String::new(),
                target.clone(),
            ]
        } else {
            // One argument, as Explorer reads it: after "/select, " with a space it
            // opens the Documents folder instead.
            vec![
                "explorer.exe".into(),
                format!("/select,\"{}\"", path.to_string_lossy()),
            ]
        }
    } else {
        vec![
            "xdg-open".into(),
            if action == "reveal" {
                path.parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                target.clone()
            },
        ]
    };
    // Paths are absolute, separate argv entries: spaces, quotes and shell syntax are
    // just filename characters.
    let mut command = std::process::Command::new(&args[0]);
    command.args(&args[1..]);
    run_linked_file_command(&mut command, action)
}

fn run_linked_file_command(
    command: &mut std::process::Command,
    action: &str,
) -> Result<(), ApiError> {
    crate::osutil::no_window(command);
    let spawned = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(_) => {
            return Err(ApiError::new(
                409,
                "The system could not open this file. Use Download or Copy path instead.",
            ))
        }
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Explorer hands the request to the running shell and exits with 1
                // whether or not the window opened.
                if !status.success() && !(cfg!(windows) && action == "reveal") {
                    return Err(ApiError::new(
                        409,
                        "The system could not open this file. Check that a suitable application is installed.",
                    ));
                }
                return Ok(());
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    return Err(ApiError::new(
                        409,
                        "The system could not open this file. Use Download or Copy path instead.",
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                return Err(ApiError::new(
                    409,
                    "The system could not open this file. Use Download or Copy path instead.",
                ))
            }
        }
    }
}

// ---- what one server process holds ----------------------------------------------------- //

/// What one server process holds: the token, the folder it was started in, and the
/// sessions it has open.
pub struct Hub {
    pub cwd: PathBuf,
    token: String,
    tickets: Mutex<HashMap<String, (String, f64)>>,
    controllers: Mutex<HashMap<String, Arc<Controller>>>,
    signin_lock: Mutex<()>,
    /// The sign-in under way, if any: its address, how it ended.
    signin: Mutex<Arc<Mutex<Map<String, Value>>>>,
    /// Set by a background server (daemon.rs), for its client.
    build: Mutex<String>,
    /// The last request: a background server ends once idle.
    active: Mutex<f64>,
    pub workbench: Workbench,
    html_previews: HtmlPreviews,
    /// A background server: how /api/shutdown stops it.
    on_shutdown: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// Case-insensitive substring check without lowercasing the whole
/// haystack (a session journal can be megabytes, searched per query).
/// *needle* is already lowercased; ASCII needles scan bytes, others fall
/// back to a lowercased copy for exact Unicode semantics.
/// Python `str.casefold`: lowercase, plus the foldings lowercase leaves
/// alone (ß -> ss, final sigma, ligatures).
fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            'ß' | 'ẞ' => out.push_str("ss"),
            'ς' => out.push('σ'),
            'ﬀ' => out.push_str("ff"),
            'ﬁ' => out.push_str("fi"),
            'ﬂ' => out.push_str("fl"),
            'ﬃ' => out.push_str("ffi"),
            'ﬄ' => out.push_str("ffl"),
            'ﬅ' | 'ﬆ' => out.push_str("st"),
            _ => out.extend(ch.to_lowercase()),
        }
    }
    out
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if !needle.is_ascii() {
        return haystack.to_lowercase().contains(needle);
    }
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

impl WorkbenchHost for Hub {
    fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn busy(&self) -> bool {
        Hub::busy(self)
    }

    fn build(&self) -> String {
        Hub::build(self)
    }

    fn controller(&self, sid: &str) -> Result<Arc<Controller>, ApiError> {
        Hub::controller(self, sid)
    }

    fn controller_opt(&self, sid: &str) -> Option<Arc<Controller>> {
        Hub::controller_opt(self, sid)
    }

    fn controllers(&self) -> Vec<Arc<Controller>> {
        Hub::controllers(self)
    }

    fn sidebar_projects(&self) -> Vec<Map<String, Value>> {
        Hub::projects(self, Some(&self.cwd), 1_000_000, &[], None)
    }

    fn listed_sessions(&self) -> Vec<Map<String, Value>> {
        Hub::listed_sessions(self)
    }

    fn row(&self, info: &Map<String, Value>) -> Map<String, Value> {
        Hub::row(self, info)
    }

    fn credentials(&self) -> Vec<Map<String, Value>> {
        Hub::credentials(self)
    }

    fn list_project(&self, raw: &Value, listed: bool) -> Result<String, ApiError> {
        Hub::list_project(self, raw, listed)
    }
}

impl Hub {
    pub fn new(cwd: &Path) -> Arc<Hub> {
        let hub = Arc::new(Hub {
            cwd: repo_ops::resolve(cwd),
            token: hub_token(),
            tickets: Mutex::new(HashMap::new()),
            controllers: Mutex::new(HashMap::new()),
            signin_lock: Mutex::new(()),
            signin: Mutex::new(Arc::new(Mutex::new(Map::new()))),
            build: Mutex::new(String::new()),
            active: Mutex::new(now_s()),
            workbench: Workbench::new(),
            html_previews: HtmlPreviews::new(),
            on_shutdown: Mutex::new(None),
        });
        let host: Arc<dyn WorkbenchHost> = hub.clone();
        hub.workbench.attach(Arc::downgrade(&host));
        hub
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn build(&self) -> String {
        self.build.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_build(&self, build: String) {
        *self.build.lock().unwrap_or_else(|e| e.into_inner()) = build;
    }

    pub fn set_on_shutdown(&self, on_shutdown: Arc<dyn Fn() + Send + Sync>) {
        *self.on_shutdown.lock().unwrap_or_else(|e| e.into_inner()) = Some(on_shutdown);
    }

    fn touch(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = now_s();
    }

    /// A value for one GET scope, so an image/PDF/EventSource URL does not have to carry
    /// the session token. *held* is the ticket the page already has for this scope.
    /// While it is still good it is given more time rather than replaced, so the URLs
    /// the page built with it stay good for as long as the page is open, and run out
    /// once it stops asking.
    fn issue_ticket(&self, scope: &str, held: &str) -> String {
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_s();
        tickets.retain(|_, item| item.1 > now);
        let ticket = if !held.is_empty() && tickets.get(held).is_some_and(|item| item.0 == scope) {
            held.to_string()
        } else {
            token_urlsafe()
        };
        tickets.insert(ticket.clone(), (scope.to_string(), now + TICKET_TTL_S));
        ticket
    }

    fn ticket_allows(&self, ticket: &str, path: &str) -> bool {
        let scope = {
            let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
            match tickets.get(ticket) {
                Some(item) if item.1 > now_s() => item.0.clone(),
                _ => {
                    tickets.remove(ticket);
                    return false;
                }
            }
        };
        if scope == "/api/workbench/bootstrap.js" {
            return path == scope;
        }
        if scope.starts_with("/api/sessions/") && scope.ends_with('/') && path.starts_with(&scope) {
            // A ticket that ends up in a copied image URL must not read the whole session.
            let first = path[scope.len()..].split('/').next().unwrap_or_default();
            return TICKET_ROUTES.contains(&first);
        }
        false
    }

    pub fn busy(&self) -> bool {
        self.controllers()
            .iter()
            .any(|controller| controller.busy())
    }

    /// How long nothing has run and no page has been open (0 while either).
    pub fn idle_for(&self) -> f64 {
        let watched = self
            .controllers()
            .iter()
            .any(|controller| controller.listeners_count() > 0);
        if self.busy() || watched || self.workbench.terminals_running() {
            self.touch();
            return 0.0;
        }
        now_s() - *self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn folder(&self, raw: Option<&Value>) -> Result<PathBuf, ApiError> {
        let path = if truthy(raw) {
            expand_user(Path::new(&py_str(raw)))
        } else {
            self.cwd.clone()
        };
        if !path.exists() {
            return Err(ApiError::new(
                400,
                format!("{} does not exist.", path.display()),
            ));
        }
        if !path.is_dir() {
            return Err(ApiError::new(
                400,
                format!("{} is not a folder.", path.display()),
            ));
        }
        Ok(repo_ops::resolve(&path))
    }

    /// An explicit No project selection is different from omitting cwd (the server's
    /// launch folder).
    fn location(&self, data: &Map<String, Value>) -> Result<Option<PathBuf>, ApiError> {
        let no_project = data.get("no_project");
        if no_project == Some(&Value::Bool(true))
            || no_project.and_then(Value::as_str) == Some("1")
            || (data.contains_key("project") && data.get("project") == Some(&Value::Null))
        {
            return Ok(None);
        }
        Ok(Some(self.folder(data.get("cwd"))?))
    }

    pub fn controller(&self, sid: &str) -> Result<Arc<Controller>, ApiError> {
        let mut controllers = self.controllers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(controller) = controllers.get(sid) {
            return Ok(Arc::clone(controller));
        }
        let dir = session::sessions_dir().join(sid);
        if sid.contains('/') || matches!(sid, "." | "..") || !dir.join("session.json").is_file() {
            return Err(ApiError::new(404, "No such session."));
        }
        let cwd = py_str(session::info(&dir).get("cwd"));
        let cwd = if cwd.is_empty() {
            self.cwd.clone()
        } else {
            PathBuf::from(cwd)
        };
        let controller =
            Arc::new(Controller::new_lazy(&dir, &cwd).map_err(|e| ApiError::new(500, e))?);
        controllers.insert(sid.to_string(), Arc::clone(&controller));
        Ok(controller)
    }

    pub fn controller_opt(&self, sid: &str) -> Option<Arc<Controller>> {
        self.controllers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sid)
            .cloned()
    }

    pub fn controllers(&self) -> Vec<Arc<Controller>> {
        self.controllers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    pub fn listed_sessions(&self) -> Vec<Map<String, Value>> {
        let mut found = session::all_sessions();
        let known: HashSet<String> = found.iter().map(|s| py_str(s.get("id"))).collect();
        // A first message being set up (snapshot, files) is not on disk yet.
        let starting: Vec<Arc<Controller>> = self
            .controllers()
            .into_iter()
            .filter(|c| c.busy() && !known.contains(&c.dir_name()))
            .collect();
        for controller in starting {
            let mut info = session::info(controller.dir());
            if !info.is_empty() {
                let asked = controller.asked_at();
                if asked != 0.0 {
                    info.insert("asked".into(), json!(asked));
                }
                found.push(info);
            }
        }
        found.sort_by(|a, b| {
            let asked =
                |s: &Map<String, Value>| s.get("asked").and_then(Value::as_f64).unwrap_or(0.0);
            asked(b)
                .partial_cmp(&asked(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        found
    }

    /// The sidebar's projects, each a folder with its sessions: every folder an
    /// interactive session was started in and every folder added by hand, less the ones
    /// taken off the list. *cwd*, the folder being looked at, is always there. Folders
    /// with sessions come first, the one written to last at the top (a session that is
    /// working does not move it), then folders without a session yet. The first *limit*
    /// projects are listed, each with its first MAX_LISTED sessions, or all of them for
    /// a folder in *every* (the page asked for them); pinned sessions come first in
    /// their project, and archived ones are left out (search finds them).
    pub fn projects(
        &self,
        cwd: Option<&Path>,
        limit: usize,
        every: &[Option<String>],
        found: Option<&[Map<String, Value>]>,
    ) -> Vec<Map<String, Value>> {
        let saved = session::load_settings()
            .get("web_projects")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut order: Vec<String> = Vec::new();
        let mut rows: HashMap<String, Vec<Map<String, Value>>> = HashMap::new();
        let owned;
        let found: &[Map<String, Value>] = match found {
            Some(found) => found,
            None => {
                owned = self.listed_sessions();
                &owned
            }
        };
        let mut archived: HashMap<String, i64> = HashMap::new();
        for session_info in found {
            let folder =
                session::project_path(session_info).and_then(|v| v.as_str().map(str::to_string));
            // A worktree's conversations are listed under its project.
            if truthy(session_info.get("interactive")) {
                if let Some(folder) = folder.filter(|f| !f.is_empty()) {
                    if !rows.contains_key(&folder) {
                        order.push(folder.clone());
                        rows.insert(folder.clone(), Vec::new());
                    }
                    if truthy(session_info.get("archived")) {
                        *archived.entry(folder).or_default() += 1;
                        continue;
                    }
                    rows.get_mut(&folder)
                        .expect("inserted above")
                        .push(self.row(session_info));
                }
            }
        }
        for listed in rows.values_mut() {
            // Stable: pinned first, each part newest first.
            listed.sort_by_key(|row| row.get("pinned") != Some(&Value::Bool(true)));
        }
        let added: Vec<String> = saved
            .get("added")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(|v| py_str(Some(v))).collect())
            .unwrap_or_default();
        let mut fresh: Vec<String> = Vec::new();
        let candidates: Vec<String> = cwd
            .map(|cwd| vec![cwd.to_string_lossy().into_owned()])
            .unwrap_or_default()
            .into_iter()
            .chain(added.iter().rev().cloned())
            .collect();
        for path in candidates {
            if !fresh.contains(&path) && !rows.contains_key(&path) && Path::new(&path).is_dir() {
                fresh.push(path);
            }
        }
        let cwd_text = cwd.map(|cwd| cwd.to_string_lossy().into_owned());
        let hidden: HashSet<String> = saved
            .get("hidden")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|v| py_str(Some(v)))
                    .filter(|path| Some(path) != cwd_text.as_ref())
                    .collect()
            })
            .unwrap_or_default();
        let shown: Vec<String> = order
            .into_iter()
            .chain(fresh)
            .filter(|path| !hidden.contains(path))
            .collect();
        // Two folders of one name (~/a/proj, ~/b/proj) read as two "proj": the one
        // above tells them apart.
        let names: Vec<String> = shown
            .iter()
            .map(|path| {
                Path::new(path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| path.clone())
            })
            .collect();
        let twice: HashSet<String> = names
            .iter()
            .filter(|name| names.iter().filter(|other| other == name).count() > 1)
            .cloned()
            .collect();
        shown
            .into_iter()
            .zip(names)
            .take(limit.max(1))
            .map(|(path, name)| {
                let parent = Path::new(&path)
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let display = if twice.contains(&name) && !parent.is_empty() {
                    format!("{parent}/{name}")
                } else {
                    name
                };
                let sessions = rows.get(&path).cloned().unwrap_or_default();
                let count = sessions.len();
                let sessions: Vec<Map<String, Value>> = if every.contains(&Some(path.clone())) {
                    sessions
                } else {
                    sessions.into_iter().take(MAX_LISTED).collect()
                };
                obj(json!({
                    "path": path,
                    "name": display,
                    "missing": !Path::new(&path).is_dir(),
                    "sessions": sessions,
                    "count": count,
                    "archived": archived.get(&path).copied().unwrap_or(0),
                }))
            })
            .collect()
    }

    /// A session as the sidebar lists it.
    pub fn row(&self, session_info: &Map<String, Value>) -> Map<String, Value> {
        let controller = self.controller_opt(&py_str(session_info.get("id")));
        let controller_state = controller.as_ref().map(|c| c.state());
        let folder = session::project_path(session_info)
            .and_then(|v| v.as_str().map(str::to_string))
            .filter(|f| !f.is_empty());
        let branch = session_info
            .get("worktree")
            .and_then(Value::as_object)
            .and_then(|worktree| worktree.get("branch"))
            .map(|v| py_str(Some(v)))
            .unwrap_or_default();
        obj(json!({
            "id": session_info.get("id").cloned().unwrap_or(Value::Null),
            "title": session_info.get("title").cloned()
                .filter(|v| truthy(Some(v))).unwrap_or(json!("")),
            "updated": session_info.get("updated").cloned().unwrap_or(Value::Null),
            "asked": session_info.get("asked").cloned().unwrap_or(Value::Null),
            "project": folder.as_ref()
                .and_then(|f| Path::new(f).file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "No project".to_string()),
            "branch": branch,
            "calls": session_info.get("turns").cloned().unwrap_or(json!(0)),
            "busy": controller.as_ref().is_some_and(|c| c.busy() || c.elsewhere()),
            "activity": controller_state.as_ref().and_then(|state| state.get("activity")).cloned().unwrap_or(Value::Null),
            "last_turn": controller_state.as_ref().and_then(|state| state.get("last_turn")).cloned().unwrap_or(Value::Null),
            "stopping": controller_state.as_ref().is_some_and(|state| state.get("stopping") == Some(&Value::Bool(true))),
            "elsewhere": controller_state.as_ref().is_some_and(|state| state.get("elsewhere") == Some(&Value::Bool(true))),
            "handoff": controller_state.as_ref().and_then(|state| state.get("handoff")).cloned().unwrap_or(Value::Null),
            "retry": controller_state.as_ref().and_then(|state| state.get("retry")).cloned().unwrap_or(Value::Null),
            "queued_messages": controller_state.as_ref().and_then(|state| state.get("queued_messages")).cloned().unwrap_or(Value::Null),
            "pinned": truthy(session_info.get("pinned")),
            "archived": truthy(session_info.get("archived")),
        }))
    }

    /// Pin a session to the top of its project, or archive it out of the list (search
    /// still finds it). Kept in its session.json, as its title is.
    fn flag(&self, sid: &str, name: &str, on: bool) -> RouteResult<()> {
        let controller = self.controller(sid)?;
        let path = controller.dir().join("session.json");
        let mut data: Map<String, Value> = crate::osutil::read_text(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if on {
            data.insert(name.to_string(), json!(true));
        } else {
            data.remove(name);
        }
        if name == "archived" && on {
            data.remove("pinned"); // an archived session is out of the list, pins too
        }
        session::_atomic_write_json(&path, &Value::Object(data))
            .map_err(|e| unexpected(format!("OSError: {e}")))?;
        let mut event = obj(json!({"type": "flags"}));
        event.insert("state".into(), Value::Object(controller.state()));
        controller.emit(event); // the other tabs
        Ok(())
    }

    /// The sessions whose name, project or conversation (the person's messages and the
    /// replies) has *q* in it, newest first, with the line it is in: the sidebar's
    /// search, which otherwise only sees the names it lists. Archived sessions are
    /// found too, and say so.
    fn search(&self, q: &str, limit: usize) -> Vec<Map<String, Value>> {
        let needle = q.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for session_info in session::all_sessions() {
            if !truthy(session_info.get("interactive")) || !truthy(session_info.get("cwd")) {
                continue;
            }
            let title = py_str(session_info.get("title"));
            let mut line = String::new();
            let project = py_str(self.row(&session_info).get("project"));
            if !title.to_lowercase().contains(&needle) && !project.to_lowercase().contains(&needle)
            {
                let dir = session::sessions_dir().join(py_str(session_info.get("id")));
                let Ok(raw) = std::fs::read_to_string(dir.join("log").join("journal.jsonl")) else {
                    continue;
                };
                if !contains_ci(&raw, &needle) {
                    continue; // most sessions are passed over without parsing
                }
                let mut found_line = String::new();
                for entry in export::timeline(&dir) {
                    let Some(entry) = entry.as_object() else {
                        continue;
                    };
                    if !matches!(
                        entry.get("kind").and_then(Value::as_str),
                        Some("user" | "assistant")
                    ) {
                        continue;
                    }
                    let text = py_str(entry.get("text"));
                    for candidate in text.lines() {
                        if candidate.to_lowercase().contains(&needle) {
                            found_line = candidate.trim().to_string();
                            break;
                        }
                    }
                    if !found_line.is_empty() {
                        break;
                    }
                }
                if found_line.is_empty() {
                    continue; // only in commands or their output
                }
                let at = found_line
                    .to_lowercase()
                    .find(&needle)
                    .map(|byte| found_line[..byte].chars().count())
                    .unwrap_or(0);
                // Slice by char_indices; no Vec<char> copy of a possibly huge line.
                let total = found_line.bytes().filter(|b| b & 0xC0 != 0x80).count();
                let start = at.saturating_sub(40);
                let end = (at + 80).min(total);
                let byte_at = |n: usize| {
                    found_line
                        .char_indices()
                        .nth(n)
                        .map(|(i, _)| i)
                        .unwrap_or(found_line.len())
                };
                line = format!(
                    "{}{}",
                    if at > 40 { "…" } else { "" },
                    &found_line[byte_at(start)..byte_at(end)]
                );
            }
            let mut hit = self.row(&session_info);
            hit.insert("line".into(), json!(line));
            hits.push(hit);
            if hits.len() >= limit {
                break;
            }
        }
        hits
    }

    /// Put a folder on the sidebar's list of projects, or take it off. Its sessions are
    /// not touched.
    pub fn list_project(&self, raw: &Value, listed: bool) -> Result<String, ApiError> {
        let path = if listed {
            self.folder(Some(raw))?.to_string_lossy().into_owned()
        } else {
            py_str(Some(raw))
        };
        if path.is_empty() {
            return Err(ApiError::new(400, "Which folder?"));
        }
        let saved = session::load_settings()
            .get("web_projects")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let list = |key: &str| -> Vec<String> {
            saved
                .get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|v| py_str(Some(v)))
                        .filter(|p| p != &path)
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut added = list("added");
        let mut hidden = list("hidden");
        if listed {
            added.push(path.clone());
        } else {
            hidden.push(path.clone());
        }
        session::save_setting("web_projects", json!({"added": added, "hidden": hidden}))
            .map_err(|e| ApiError::new(500, e))?;
        Ok(path)
    }

    /// The sidebar's projects whose folder name has *q* in it, for the search to offer
    /// them.
    fn found_projects(&self, q: &str, cwd: Option<&Path>) -> Vec<Map<String, Value>> {
        let needle = q.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.projects(cwd, 1_000_000, &[], None)
            .into_iter()
            .filter(|project| {
                py_str(project.get("name")).to_lowercase().contains(&needle)
                    && project.get("missing") != Some(&Value::Bool(true))
            })
            .take(10)
            .map(|project| {
                obj(json!({
                    "path": project.get("path").cloned().unwrap_or(Value::Null),
                    "name": project.get("name").cloned().unwrap_or(Value::Null),
                    "count": project.get("count").cloned().unwrap_or(json!(0)),
                }))
            })
            .collect()
    }

    /// Page one sidebar list independently of the polled overview (upstream
    /// 66ea37a). Filter before slicing, even for older titles. `conversations`
    /// is the no-project list; `sessions` needs a project `path`.
    fn sidebar(&self, query: &Map<String, Value>) -> RouteResult<Map<String, Value>> {
        let get = |key: &str| query.get(key).and_then(Value::as_str).unwrap_or_default();
        let kind = get("kind");
        let needle = casefold(get("q").trim());
        let rows: Vec<Map<String, Value>> = match kind {
            "projects" => {
                let cwd = self.location(query)?;
                self.projects(cwd.as_deref(), 1_000_000, &[], None)
                    .into_iter()
                    .map(|project| {
                        let mut row = Map::new();
                        for key in ["name", "path", "count", "missing", "archived"] {
                            row.insert(
                                key.into(),
                                project.get(key).cloned().unwrap_or(Value::Null),
                            );
                        }
                        row
                    })
                    .collect()
            }
            "conversations" | "sessions" if kind == "conversations" || !get("path").is_empty() => {
                let project: Option<String> = if kind == "sessions" {
                    Some(get("path").to_string())
                } else {
                    None
                };
                let mut rows: Vec<Map<String, Value>> = self
                    .listed_sessions()
                    .iter()
                    .filter(|session_info| {
                        truthy(session_info.get("interactive"))
                            && !truthy(session_info.get("archived"))
                            && session::project_path(session_info)
                                .and_then(|v| v.as_str().map(str::to_string))
                                == project
                    })
                    .map(|session_info| self.row(session_info))
                    .collect();
                // Stable: pinned first, each part newest first.
                rows.sort_by_key(|row| row.get("pinned") != Some(&Value::Bool(true)));
                rows
            }
            _ => return Err(ApiError::new(400, "Choose a sidebar list.").into()),
        };
        let key = if kind == "projects" { "name" } else { "title" };
        let matches: Vec<Map<String, Value>> = if needle.is_empty() {
            rows.clone()
        } else {
            rows.iter()
                .filter(|row| casefold(&py_str(row.get(key))).contains(&needle))
                .cloned()
                .collect()
        };
        let decimal = |key: &str| -> Option<usize> {
            let text = get(key);
            if text.is_empty() || !text.chars().all(|ch| ch.is_ascii_digit()) {
                return None;
            }
            Some(text.parse::<usize>().unwrap_or(usize::MAX))
        };
        let offset = decimal("offset").unwrap_or(0);
        let pages = decimal("pages").unwrap_or(1).max(1);
        let page: Vec<Map<String, Value>> = matches
            .iter()
            .skip(offset)
            .take(pages.saturating_mul(MAX_LISTED))
            .cloned()
            .collect();
        Ok(obj(json!({
            "rows": page,
            "total": rows.len(),
            "matches": matches.len(),
        })))
    }

    fn overview(
        &self,
        cwd: Option<&Path>,
        limit: usize,
        every: &[Option<String>],
    ) -> RouteResult<Map<String, Value>> {
        let found = self.listed_sessions();
        let mut projects = self.projects(cwd, 1_000_000, every, Some(&found));
        // A project taken off the sidebar takes its pins with it.
        let listed: HashSet<String> = projects.iter().map(|p| py_str(p.get("path"))).collect();
        let loose: Vec<&Map<String, Value>> = found
            .iter()
            .filter(|s| {
                truthy(s.get("interactive")) && session::project_path(s).is_none_or(|v| v.is_null())
            })
            .collect();
        let archived = loose.iter().filter(|s| truthy(s.get("archived"))).count();
        let mut loose_rows: Vec<Map<String, Value>> = loose
            .iter()
            .filter(|s| !truthy(s.get("archived")))
            .map(|s| self.row(s))
            .collect();
        loose_rows.sort_by_key(|row| row.get("pinned") != Some(&Value::Bool(true)));
        let no_project_sessions: Vec<Map<String, Value>> = if every.contains(&None) {
            loose_rows.clone()
        } else {
            loose_rows.iter().take(MAX_LISTED).cloned().collect()
        };
        let no_project = obj(json!({
            "path": Value::Null,
            "name": "No project",
            "missing": false,
            "sessions": no_project_sessions,
            "count": loose_rows.len(),
            "archived": archived,
        }));
        // Every pinned conversation, from any project or none, also above both lists:
        // newest first, as found is.
        let pinned: Vec<Map<String, Value>> = found
            .iter()
            .filter(|s| {
                truthy(s.get("interactive"))
                    && truthy(s.get("pinned"))
                    && !truthy(s.get("archived"))
                    && match session::project_path(s) {
                        None => true,
                        Some(Value::Null) => true,
                        Some(path) => listed.contains(&py_str(Some(&path))),
                    }
            })
            .map(|s| self.row(s))
            .collect();
        let total = projects.len();
        projects.truncate(limit.max(1));
        let rows: Vec<Value> = match cwd {
            Some(cwd) => projects
                .iter()
                .find(|p| py_str(p.get("path")) == cwd.to_string_lossy())
                .and_then(|p| p.get("sessions").and_then(Value::as_array).cloned())
                .unwrap_or_default(),
            None => no_project
                .get("sessions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        };
        let settings = session::load_settings();
        let fresh = session::new_config(cwd.unwrap_or(&self.cwd), true, None)
            .map_err(|e| Failure::Refused(ControlError::new(e)))?;
        let connection_names: Map<String, Value> = settings
            .get("connections")
            .and_then(Value::as_object)
            .map(|connections| {
                connections
                    .iter()
                    .filter_map(|(cid, profile)| {
                        let name = profile
                            .as_object()
                            .and_then(|profile| profile.get("name"))
                            .filter(|name| name.is_string())?;
                        Some((cid.clone(), name.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(obj(json!({
            "version": VERSION,
            "message_modes": ["steer", "queue"],
            "cwd": cwd.map(|cwd| cwd.to_string_lossy().into_owned()),
            "no_project": no_project,
            "home": std::env::var("HOME").unwrap_or_default(),
            "sessions": rows,
            "image_input_max": attachments::INPUT_MAX,
            "image_max_bytes": attachments::budget(&fresh),
            "model": fresh.get("model").cloned().unwrap_or(Value::Null),
            "reasoning_effort": fresh.get("reasoning_effort").cloned().unwrap_or(Value::Null),
            "models_scope": present::models_scope(&fresh),
            "service": present::service_text(&fresh, ""),
            "connection": fresh.get("connection_id").cloned()
                .filter(|v| truthy(Some(v))).unwrap_or(json!("current")),
            // An open conversation can still use a different connection from the
            // new-session default.
            "connection_names": connection_names,
            "projects": projects,
            "projects_total": total,
            "pinned": pinned,
            "trust": cwd.and_then(session::trust),
            "project": cwd.map(session::project_key),
            "efforts": session::model_efforts(&fresh, None),
            "default_efforts": present::EFFORTS,
            "theme": settings.get("web_theme").cloned()
                .filter(|v| truthy(Some(v))).unwrap_or(json!("dark")),
            // Not set, the page shows thoughts as text (the terminal, short of room,
            // shows their titles); the work of a turn is folded into one line either way.
            "show_thinking": settings.get("show_thinking").cloned()
                .filter(|v| truthy(Some(v))).unwrap_or(json!("full")),
            "ready": self.ready(&settings)?,
            "git": cwd.is_some_and(|cwd| session::git_root(cwd).is_some()),
        })))
    }

    /// Whether a new session would have something to sign its requests with.
    fn ready(&self, settings: &Map<String, Value>) -> RouteResult<bool> {
        if truthy(settings.get("gateway")) {
            return Ok(true);
        }
        if truthy(settings.get("active_connection")) {
            let credential = connections::credential(settings)?;
            return Ok(credential.get("ready") == Some(&Value::Bool(true)));
        }
        let mut cfg = Map::new();
        for key in ["provider", "api_base", "api_key_env", "auth"] {
            if let Some(value) = settings.get(key).filter(|v| !v.is_null()) {
                cfg.insert(key.to_string(), value.clone());
            }
        }
        Ok(session::credentials_problem(&cfg)
            .map_err(|e| Failure::Refused(ControlError::new(e)))?
            .is_none())
    }

    /// Every credential Freehand could use; never the credentials themselves.
    pub fn credentials(&self) -> Vec<Map<String, Value>> {
        let store = auth::Store::new(None);
        let account = store
            .active()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let signed_in = truthy(account.get("refresh_token"));
        let detail = if signed_in {
            let email = py_str(account.get("email"));
            if email.is_empty() {
                py_str(account.get("plan"))
            } else {
                email
            }
        } else {
            String::new()
        };
        let mut rows = vec![obj(json!({
            "id": "chatgpt",
            "label": "ChatGPT",
            "present": signed_in,
            "source": if signed_in { "sign-in" } else { "" },
            "detail": detail,
            "primary": true,
            "name": "ChatGPT",
        }))];
        let ready = copilot::ready();
        rows.push(obj(json!({
            "id": "copilot",
            "name": "GitHub Copilot",
            "label": "GitHub Copilot",
            "present": ready,
            "source": if ready { "sign-in" } else { "" },
            "detail": py_str(copilot::cached_status().get("login")),
            "provider": providers::COPILOT,
            "primary": true,
        })));
        let saved = store.api_keys();
        let services = session::services();
        for (name, label, provider, env) in keys() {
            let source = if std::env::var_os(&env).is_some_and(|v| !v.is_empty()) {
                "environment"
            } else if truthy(saved.get(&env)) {
                "saved"
            } else {
                ""
            };
            let service_label = services
                .get(&name)
                .and_then(Value::as_object)
                .map(|spec| py_str(spec.get("label")))
                .unwrap_or_default();
            rows.push(obj(json!({
                "id": name,
                "label": label,
                "name": service_label,
                "present": !source.is_empty(),
                "source": source,
                "detail": env,
                "provider": provider,
                "primary": matches!(name.as_str(), "openai" | "anthropic"),
            })));
        }
        // Vertex AI: the Google Cloud sign-in, no key.
        let google = auth::google_problem().is_none();
        for (name, spec) in services.iter() {
            let Some(spec) = spec.as_object() else {
                continue;
            };
            if spec.get("auth").and_then(Value::as_str) == Some("google") {
                rows.push(obj(json!({
                    "id": name,
                    "label": spec.get("label").cloned().unwrap_or(Value::Null),
                    "name": spec.get("label").cloned().unwrap_or(Value::Null),
                    "present": google,
                    "source": if google { "sign-in" } else { "" },
                    "detail": "Google Cloud sign-in",
                    "provider": spec.get("provider").cloned().unwrap_or(Value::Null),
                    "primary": false,
                })));
            }
        }
        rows
    }

    /// Which row of credentials() new sessions use: None for a gateway or an endpoint
    /// of the person's own.
    fn current_service(settings: &Map<String, Value>) -> Option<String> {
        if truthy(settings.get("gateway")) {
            return None;
        }
        let name = py_str(settings.get("provider"));
        let name = if name.is_empty() {
            providers::RESPONSES.to_string()
        } else {
            name
        };
        // A provider this version does not know: not one of the rows.
        let own = providers::get_provider(Some(&name))
            .ok()?
            .api_base()
            .trim_end_matches('/')
            .to_string();
        let base = py_str(settings.get("api_base"));
        let base = if base.is_empty() { own.clone() } else { base }
            .trim_end_matches('/')
            .to_string();
        if name == providers::COPILOT {
            return Some("copilot".to_string());
        }
        if name == providers::RESPONSES && base == own {
            return Some(
                if session::plan_signs(settings) {
                    "chatgpt"
                } else {
                    "openai"
                }
                .to_string(),
            );
        }
        session::service_of(&name, &base)
    }

    /// What the settings panel shows: credentials, the defaults of new sessions, MCP
    /// servers, skills.
    fn settings(&self, cwd: Option<&Path>) -> RouteResult<Map<String, Value>> {
        let settings = session::load_settings();
        let user = session::user_file();
        let signin = self.signin_state();
        let signin: Map<String, Value> = ["url", "error", "done", "code", "service"]
            .into_iter()
            .map(|key| {
                (
                    key.to_string(),
                    signin.get(key).cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        let connection_name = settings
            .get("connections")
            .and_then(Value::as_object)
            .and_then(|connections| connections.get(&py_str(settings.get("active_connection"))))
            .and_then(Value::as_object)
            .and_then(|profile| profile.get("name").cloned())
            .unwrap_or(Value::Null);
        let values: Map<String, Value> = SETTINGS_KEYS
            .into_iter()
            .map(|key| {
                (
                    key.to_string(),
                    settings.get(key).cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        let model = session::new_config(cwd.unwrap_or(&self.cwd), true, None)
            .map_err(|e| Failure::Refused(ControlError::new(e)))?
            .get("model")
            .cloned()
            .unwrap_or(Value::Null);
        // The subagent model picker's options: every configured connection's model
        // list (and its configured model), plus the current and saved choices.
        let mut subagent_models: Vec<String> = Vec::new();
        let mut offer = |name: Option<&str>| {
            if let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) {
                if !subagent_models.iter().any(|m| m == name) {
                    subagent_models.push(name.to_string());
                }
            }
        };
        if let Some(profiles) = settings.get("connections").and_then(Value::as_object) {
            for profile in profiles.values() {
                if let Some(models) = profile.get("models").and_then(Value::as_array) {
                    for m in models {
                        offer(m.as_str());
                    }
                }
                offer(
                    profile
                        .get("config")
                        .and_then(|c| c.get("model"))
                        .and_then(Value::as_str),
                );
            }
        }
        offer(settings.get("model").and_then(Value::as_str));
        offer(model.as_str());
        offer(settings.get("subagent_model").and_then(Value::as_str));
        Ok(obj(json!({
            "credentials": self.credentials(),
            "signin": signin,
            "provider": settings.get("provider").cloned()
                .filter(|v| truthy(Some(v))).unwrap_or(json!(providers::RESPONSES)),
            "model": model,
            "current": Self::current_service(&settings),
            "gateway": truthy(settings.get("gateway")),
            "api_base": settings.get("api_base").cloned().unwrap_or(Value::Null),
            "connection_name": connection_name,
            "connection_credential": connections::credential(&settings)?,
            "values": values,
            "subagent_models": subagent_models,
            "mcp": mcp::servers(&settings).iter().map(|(name, spec)| json!({
                "name": name,
                "target": mcp::describe(spec),
                "kind": if truthy(spec.get("url")) { "url" } else { "command" },
            })).collect::<Vec<_>>(),
            "skills": session::skills(
                cwd.unwrap_or(&auth::home()),
                cwd.is_some_and(|cwd| session::trust(cwd) == Some(true)),
            ),
            "instructions": user.map(|path| path.to_string_lossy().into_owned()),
            "home": auth::home().to_string_lossy(),
            "version": VERSION,
            "paths": {
                "config": session::settings_path().to_string_lossy(),
                "sessions": session::sessions_dir().to_string_lossy(),
            },
        })))
    }

    fn signin_state(&self) -> Map<String, Value> {
        let state = self
            .signin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let current = state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        current
    }

    fn set_signin(&self, state: Arc<Mutex<Map<String, Value>>>) {
        *self.signin.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }

    /// An API key typed into the page: kept in auth.json like `freehand login <service>`
    /// keeps it. The only credential there is (or when *make_default* is set) becomes
    /// what new sessions use.
    fn save_key(&self, service: &str, key: &str, make_default: bool) -> RouteResult<()> {
        let Some((_, _, provider, env)) =
            keys().into_iter().find(|(name, _, _, _)| name == service)
        else {
            return Err(ApiError::new(400, "No key was given.").into());
        };
        if key.trim().is_empty() {
            return Err(ApiError::new(400, "No key was given.").into());
        }
        let store = auth::Store::new(None);
        let others = store.has_login()
            || copilot::ready()
            || keys()
                .iter()
                .any(|(_, _, _, env)| providers::api_key(Some(env)).is_some());
        let preset = if make_default || !others {
            Some(Self::preset(service)?)
        } else {
            None
        };
        store
            .set_api_key(&env, Some(key.trim()))
            .map_err(|e| unexpected(format!("OSError: {e}")))?;
        if let Some(preset) = preset {
            session::set_default_provider(&provider, Some(&preset))
                .map_err(|e| Failure::Refused(ControlError::new(e)))?;
        }
        Ok(())
    }

    /// The settings that pick *service* out of the others on its provider. The sign-in
    /// and an OpenAI key share one provider, and auth says which of the two signs
    /// (without it the sign-in always would).
    fn preset(service: &str) -> Result<Map<String, Value>, ApiError> {
        if service == "chatgpt" {
            return Ok(obj(json!({"auth": "auto"})));
        }
        if service == "openai" {
            return Ok(obj(json!({"auth": "api_key"})));
        }
        // An Azure resource's name: asked for where a connection is added.
        session::service_settings(service, None, None)
            .map_err(|exc| ApiError::new(400, format!("{exc} Add it in Settings → Models.")))
    }

    fn sign_in_copilot(&self, allow_plaintext: bool) -> RouteResult<Map<String, Value>> {
        if !copilot::available() {
            return Err(ApiError::new(400, copilot::INSTALL).into());
        }
        if !allow_plaintext {
            // Nothing is started: the page asks first, so that no device code is issued
            // for a sign-in that the runtime, its keychain turned off, could then only
            // keep in a file the person never agreed to.
            return Ok(obj(json!({
                "service": "copilot",
                "consent": copilot::storage().to_string_lossy(),
                "url": Value::Null,
                "code": Value::Null,
                "error": Value::Null,
                "done": false,
            })));
        }
        let state = Arc::new(Mutex::new(obj(json!({
            "url": Value::Null,
            "code": Value::Null,
            "error": Value::Null,
            "done": false,
            "service": "copilot",
        }))));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        {
            let _lock = self.signin_lock.lock().unwrap_or_else(|e| e.into_inner());
            let current = self.signin_state();
            if current.get("service").and_then(Value::as_str) == Some("copilot")
                && current.get("done") != Some(&Value::Bool(true))
                && !truthy(current.get("error"))
            {
                return Ok(current);
            }
            self.set_signin(Arc::clone(&state));
        }
        let thread_state = Arc::clone(&state);
        std::thread::Builder::new()
            .name("freehand-copilot-signin".into())
            .spawn(move || {
                let notify_state = Arc::clone(&thread_state);
                let notify_ready = ready_tx.clone();
                let mut notify = move |message: &Value| {
                    if let Some(login) = message
                        .as_object()
                        .and_then(|m| m.get("login"))
                        .and_then(Value::as_object)
                    {
                        notify_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend(login.clone());
                        let _ = notify_ready.send(());
                    }
                };
                let data = obj(json!({"allow_plaintext": true}));
                let result = copilot::invoke("login", Some(&data), &mut notify, 600.0);
                let mut state = thread_state.lock().unwrap_or_else(|e| e.into_inner());
                match result {
                    Ok(result)
                        if result.as_object().and_then(|r| r.get("authenticated"))
                            == Some(&Value::Bool(true)) =>
                    {
                        state.insert("done".into(), json!(true));
                    }
                    Ok(_) => {
                        state.insert(
                            "error".into(),
                            json!("GitHub Copilot sign-in was not completed."),
                        );
                    }
                    Err(exc) => {
                        state.insert("error".into(), json!(exc.to_string()));
                    }
                }
                let _ = ready_tx.send(());
            })
            .map_err(|e| unexpected(format!("OSError: {e}")))?;
        let _ = ready_rx.recv_timeout(Duration::from_secs(1));
        let current = state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Ok(current)
    }

    /// Start the ChatGPT sign-in: the browser part happens at the address returned, and
    /// settings() says when it is done.
    fn sign_in(&self) -> Map<String, Value> {
        let state = Arc::new(Mutex::new(obj(json!({
            "url": Value::Null,
            "error": Value::Null,
            "done": false,
        }))));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        self.set_signin(Arc::clone(&state));
        let thread_state = Arc::clone(&state);
        let _ = std::thread::Builder::new()
            .name("freehand-signin".into())
            .spawn(move || {
                let opened_state = Arc::clone(&thread_state);
                let opened_ready = ready_tx.clone();
                let options = auth::LoginOptions {
                    open_browser: Some(Box::new(move |url: &str| {
                        opened_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert("url".into(), json!(url));
                        let _ = opened_ready.send(());
                    })),
                    notify: Box::new(|_| {}),
                    ..Default::default()
                };
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())
                    .and_then(|runtime| {
                        runtime
                            .block_on(auth::login(&auth::Store::new(None), options))
                            .map(|_| ())
                            .map_err(|exc| {
                                let text = exc.to_string();
                                if text.is_empty() {
                                    "AuthError".to_string()
                                } else {
                                    text
                                }
                            })
                    });
                let mut state = thread_state.lock().unwrap_or_else(|e| e.into_inner());
                match result {
                    Ok(()) => {
                        state.insert("done".into(), json!(true));
                    }
                    Err(error) => {
                        state.insert("error".into(), json!(error));
                    }
                }
                let _ = ready_tx.send(());
            });
        let _ = ready_rx.recv_timeout(Duration::from_secs(20));
        let state = state.lock().unwrap_or_else(|e| e.into_inner());
        ["url", "error", "done", "code", "service"]
            .into_iter()
            .map(|key| {
                (
                    key.to_string(),
                    state.get(key).cloned().unwrap_or(Value::Null),
                )
            })
            .collect()
    }

    /// Take a session out of the list. Its directory is moved to trash/ under
    /// Freehand's home, not deleted.
    fn remove(&self, sid: &str) -> RouteResult<()> {
        let controller = self.controller(sid)?;
        controller.idle()?;
        // A completed text reply can still be writing to the directory about to move.
        controller.wait_snapshot();
        if controller.locked_elsewhere() {
            return Err(ApiError::new(
                409,
                "This session is working in another process. Stop it before deleting it.",
            )
            .into());
        }
        let owned: Vec<(String, Arc<crate::terminals::Terminal>)> = self
            .workbench
            .terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, terminal)| terminal.owner == sid)
            .map(|(id, terminal)| (id.clone(), Arc::clone(terminal)))
            .collect();
        if owned.iter().any(|(_, terminal)| terminal.poll().is_none()) {
            return Err(ApiError::new(
                409,
                "Close this conversation's integrated terminals before deleting it.",
            )
            .into());
        }
        // Another process may still be finishing a checkpoint: refused here, the
        // session stays open and nothing is emitted.
        session::trash(controller.dir()).map_err(|exc| ApiError::new(409, exc))?;
        {
            let mut terminals = self
                .workbench
                .terminals
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (id, _) in &owned {
                terminals.remove(id);
            }
        }
        // A page open on it elsewhere moves on, and says why.
        controller.emit(obj(json!({"type": "deleted"})));
        controller.set_closed();
        controller.suggestions_cancel();
        self.controllers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(sid);
        Ok(())
    }

    /// Paths in *cwd* that match what was typed after an @, best first: git's own list
    /// where there is one.
    fn files(&self, cwd: &Path, q: &str) -> Vec<String> {
        // -z: without it Git quotes and escapes a name with non-ASCII bytes, a quote, a
        // backslash or a tab.
        let mut names: Option<Vec<String>> = std::process::Command::new(session::GIT[0])
            .args(&session::GIT[1..])
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .current_dir(cwd)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .split('\0')
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .collect()
            });
        if names.is_none() {
            let mut found = Vec::new();
            walk_files(cwd, cwd, &mut found);
            names = Some(found);
        }
        let names = names.unwrap_or_default();
        let q = q.to_lowercase();
        let mut hits: Vec<String> = names
            .into_iter()
            .take(FILES_MAX)
            .filter(|name| name.to_lowercase().contains(&q))
            .collect();
        hits.sort_by_key(|name| {
            let base = name.rsplit('/').next().unwrap_or(name).to_lowercase();
            (!base.contains(&q), !base.starts_with(&q), name.len())
        });
        hits.truncate(30);
        hits
    }

    /// The slash commands that are messages (usercommands.rs), for the page's `/` menu:
    /// the project's own only where the session (or, before there is one, the folder) is
    /// trusted, as for its skills.
    fn commands(
        &self,
        cwd: Option<&Path>,
        controller: Option<&Controller>,
    ) -> Vec<Map<String, Value>> {
        let project = match controller {
            Some(controller) => {
                controller.agent_cfg().get("project_instructions") != Some(&Value::Bool(false))
            }
            None => cwd.is_some_and(|cwd| session::trust(cwd) == Some(true)),
        };
        let base = controller
            .map(|controller| controller.cwd().to_path_buf())
            .or_else(|| cwd.map(Path::to_path_buf))
            .unwrap_or_else(auth::home);
        usercommands::available(&base, project, &PAGE_COMMANDS)
            .into_iter()
            .map(|command| {
                ["name", "description", "kind"]
                    .into_iter()
                    .map(|key| {
                        (
                            key.to_string(),
                            command.get(key).cloned().unwrap_or(Value::Null),
                        )
                    })
                    .collect()
            })
            .collect()
    }

    /// A message that starts with the name of a command (`/review this`): the text it
    /// stands for. Anything else is sent as it was written.
    fn expand(&self, controller: &Controller, text: &str) -> String {
        if !text.trim_start().starts_with('/') {
            return text.to_string();
        }
        let project =
            controller.agent_cfg().get("project_instructions") != Some(&Value::Bool(false));
        usercommands::expand(controller.cwd(), text, project, &PAGE_COMMANDS)
            .unwrap_or_else(|| text.to_string())
    }

    /// Images kept with the session, by name, to send again (a message tried again or
    /// edited).
    fn pictures(
        &self,
        controller: &Controller,
        names: Option<&Value>,
    ) -> Result<Vec<(String, Vec<u8>)>, ApiError> {
        let mut found = Vec::new();
        let names = names.and_then(Value::as_array).cloned().unwrap_or_default();
        for name in names.iter().take(IMAGES_MAX) {
            let name = py_str(Some(name));
            let path = controller.dir().join("images").join(&name);
            if !is_picture_name(&name) || !path.is_file() {
                return Err(ApiError::new(
                    404,
                    "An image of that message is no longer there.",
                ));
            }
            let data = std::fs::read(&path)
                .map_err(|_| ApiError::new(404, "An image of that message is no longer there."))?;
            found.push((name, data));
        }
        Ok(found)
    }

    /// A new session in *cwd*, started as the terminal interface starts one: whether the
    /// folder's AGENTS.md and skills are loaded follows whether it is trusted, and a
    /// folder nobody has decided about is asked about first (code "needs_trust").
    fn create(&self, cwd: Option<&Path>, worktree: Option<&Value>) -> RouteResult<Arc<Controller>> {
        if Workbench::config_problem().is_some() {
            return Err(ApiError::new(
                409,
                "Fix the invalid configuration in Service health before starting a conversation.",
            )
            .into());
        }
        if let Some(cwd) = cwd {
            if session::trust(cwd).is_none() {
                return Err(ApiError::code(
                    409,
                    "Do you trust the files in this folder?",
                    "needs_trust",
                )
                .extra("project", json!(session::project_key(cwd)))
                .into());
            }
        }
        let dir = if let (true, Some(cwd)) = (truthy(worktree), cwd) {
            // A branch and folder of its own, then the session in it.
            let Some(worktree) = worktree.and_then(Value::as_object) else {
                return Err(ApiError::new(400, "Invalid worktree.").into());
            };
            let base = py_str(worktree.get("base"));
            let target =
                gitflow::new_worktree(cwd, worktree.get("branch").unwrap_or(&Value::Null), &base)?;
            let mut spec = Map::new();
            spec.insert("project".into(), json!(cwd.to_string_lossy()));
            spec.insert(
                "branch".into(),
                worktree.get("branch").cloned().unwrap_or(Value::Null),
            );
            spec.insert("base".into(), json!(base));
            session::create(Some(&target), true, None, true, Some(&spec), true)
                .map_err(|e| Failure::Refused(ControlError::new(e)))?
        } else {
            session::create(cwd, true, None, cwd.is_some(), None, true)
                .map_err(|e| Failure::Refused(ControlError::new(e)))?
        };
        let hidden = session::load_settings()
            .get("web_projects")
            .and_then(Value::as_object)
            .and_then(|saved| saved.get("hidden"))
            .and_then(Value::as_array)
            .is_some_and(|hidden| {
                hidden.iter().any(|path| {
                    py_str(Some(path))
                        == cwd
                            .map(|c| c.to_string_lossy().into_owned())
                            .unwrap_or_default()
                })
            });
        if hidden {
            if let Some(cwd) = cwd {
                // Worked in again: it is a project of the sidebar again.
                self.list_project(&json!(cwd.to_string_lossy()), true)?;
            }
        }
        let info = session::info(&dir);
        let session_cwd = py_str(info.get("cwd"));
        let controller = Arc::new(
            Controller::new_lazy(&dir, &PathBuf::from(session_cwd))
                .map_err(|e| unexpected(format!("RuntimeError: {e}")))?,
        );
        self.controllers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                dir.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                Arc::clone(&controller),
            );
        Ok(controller)
    }

    fn close(&self) {
        for controller in self.controllers() {
            controller.set_closed();
            controller.suggestions_cancel();
        }
        self.workbench.close();
        self.html_previews.close();
    }
}

fn walk_files(root: &Path, dir: &Path, found: &mut Vec<String>) {
    if found.len() > FILES_MAX {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && !path.is_symlink() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') && name != "node_modules" && name != "__pycache__" {
                dirs.push(path);
            }
        } else if let Ok(relative) = path.strip_prefix(root) {
            found.push(relative.to_string_lossy().into_owned());
        }
    }
    for dir in dirs {
        walk_files(root, &dir, found);
        if found.len() > FILES_MAX {
            return;
        }
    }
}

/// `\d{4}\.(png|jpg|gif|webp)` in full: an image kept with a session.
fn is_picture_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 9
        && bytes[..4].iter().all(|b| b.is_ascii_digit())
        && bytes[4] == b'.'
        && matches!(&name[5..], "png" | "jpg" | "gif" | "webp")
}

// ---- routes ---------------------------------------------------------------------------- //

enum Reply {
    Json(Value, u16),
    Bytes {
        status: u16,
        body: Vec<u8>,
        content_type: String,
        headers: Vec<(String, String)>,
    },
    Events(Arc<Controller>, Option<i64>),
}

/// A session's history serialized straight into *out* as a JSON array,
/// entry by entry: a large session's history never exists as a Vec, a root
/// Value, and a 100 MB String at once. Bytes are identical to serializing
/// `history(dir)`.
/// `[0-9]{1,12}:[0-9]{1,20}`: a history page cursor.
fn valid_history_cursor(before: &str) -> bool {
    let Some((turn, offset)) = before.split_once(':') else {
        return false;
    };
    (1..=12).contains(&turn.len())
        && turn.bytes().all(|b| b.is_ascii_digit())
        && (1..=20).contains(&offset.len())
        && offset.bytes().all(|b| b.is_ascii_digit())
}

fn history_json(dir: &Path, out: &mut Vec<u8>) {
    // History runs larger than the journal (bash outputs join it); reserve
    // roughly that much so the buffer does not grow by copying.
    if let Ok(meta) = std::fs::metadata(dir.join("log").join("journal.jsonl")) {
        out.reserve((meta.len() as usize).saturating_mul(13) / 8 + 4096);
    }
    out.push(b'[');
    let mut first = true;
    history_each(dir, &mut |entry| {
        if !first {
            out.push(b',');
        }
        first = false;
        let _ = serde_json::to_writer(&mut *out, &entry);
    });
    out.push(b']');
}

fn json_reply(payload: Map<String, Value>) -> Reply {
    Reply::Json(Value::Object(payload), 200)
}

fn failure_reply(failure: Failure) -> (Reply, bool) {
    // (reply, close the connection) — a POST refused with 400/413 may not have read its
    // body; the caller decides for GET.
    match failure {
        Failure::Workbench(exc) => (
            Reply::Json(
                json!({"error": exc.message, "code": exc.code}),
                exc.status.clamp(100, 599) as u16,
            ),
            false,
        ),
        Failure::Api(exc) => {
            let close = matches!(exc.status, 400 | 413);
            (Reply::Json(Value::Object(exc.payload), exc.status), close)
        }
        Failure::Refused(exc) => (
            Reply::Json(
                json!({"error": exc.message, "code": "refused", "detail": exc.detail}),
                409,
            ),
            false,
        ),
        Failure::Unexpected(detail) => (
            Reply::Json(
                json!({
                    "error": "Something went wrong in Freehand's local service. Try again; \
                              if it happens again, Service health in Settings has diagnostics to copy.",
                    "detail": detail.chars().take(2000).collect::<String>(),
                    "code": "error",
                }),
                500,
            ),
            false,
        ),
    }
}

/// `int(value)` for the routes that take a number from the page: a bad one is the
/// original's unhandled ValueError/TypeError, said as a 500.
fn py_int(value: Option<&Value>, default: i64) -> RouteResult<i64> {
    match value {
        None => Ok(default),
        Some(Value::Number(n)) => Ok(n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64)),
        Some(Value::Bool(b)) => Ok(i64::from(*b)),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .map_err(|_| unexpected(format!("ValueError: invalid literal for int(): {text:?}"))),
        Some(other) => Err(unexpected(format!(
            "TypeError: int() argument must be a string or a number, not '{}'",
            match other {
                Value::Null => "NoneType",
                Value::Array(_) => "list",
                _ => "dict",
            }
        ))),
    }
}

/// json.dumps(value, ensure_ascii=True): non-ASCII as \uXXXX (surrogate pairs beyond
/// the BMP), as the bootstrap script is written.
fn json_ascii(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_default();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if (ch as u32) < 0x80 {
            out.push(ch);
        } else {
            let mut buffer = [0u16; 2];
            for unit in ch.encode_utf16(&mut buffer) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

impl Hub {
    fn get(&self, path: &str, query: &Map<String, Value>) -> RouteResult<Reply> {
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let query_str = |key: &str| query.get(key).and_then(Value::as_str).unwrap_or_default();
        if parts == ["api", "ticket"] {
            let scope = query_str("scope");
            let session_scope = scope.starts_with("/api/sessions/")
                && scope.ends_with('/')
                && scope.len() > "/api/sessions/".len() + 1
                && scope["/api/sessions/".len()..scope.len() - 1]
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'));
            if scope != "/api/workbench/bootstrap.js" && !session_scope {
                return Err(ApiError::new(400, "That scope cannot receive a ticket.").into());
            }
            return Ok(json_reply(obj(json!({
                "ticket": self.issue_ticket(scope, query_str("held")),
                "expires_in": TICKET_TTL_S,
            }))));
        }
        if parts == ["api", "workbench", "bootstrap.js"] {
            let saved = workbench_state::read().map_err(|e| unexpected(format!("OSError: {e}")))?;
            let values = json_ascii(&Value::Object(saved)).replace('<', "\\u003c");
            return Ok(Reply::Bytes {
                status: 200,
                body: format!("window.freehandSavedState={values};").into_bytes(),
                content_type: "text/javascript; charset=utf-8".into(),
                headers: Vec::new(),
            });
        }
        if parts.len() == 3 && parts[..2] == ["api", "workbench"] {
            return Ok(json_reply(self.workbench.get(parts[2], query)?));
        }
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "pdf" {
            let controller = self.controller(parts[2])?;
            let file = linked_file(&controller, query.get("path"))?;
            let info = file_preview(&file)?;
            if info.get("kind").and_then(Value::as_str) != Some("pdf") {
                return Err(ApiError::new(415, "Not a PDF.").into());
            }
            let body = std::fs::read(&file)
                .map_err(|_| ApiError::new(404, "This file could not be found or read."))?;
            if body.len() > 30_000_000 {
                return Err(ApiError::new(413, "PDF is too large.").into());
            }
            return Ok(Reply::Bytes {
                status: 200,
                body,
                content_type: "application/pdf".into(),
                headers: vec![
                    ("Content-Disposition".into(), "inline".into()),
                    (
                        "Content-Security-Policy".into(),
                        "sandbox; frame-ancestors 'self'".into(),
                    ),
                ],
            });
        }
        if parts == ["api", "ping"] {
            // Desktop heartbeat and build replacement safety.
            return Ok(json_reply(obj(json!({
                "build": self.build(),
                "version": VERSION,
                "busy": self.busy() || self.workbench.terminals_running(),
                "pid": std::process::id(),
            }))));
        }
        if parts == ["api", "state"] {
            let limit = query_str("projects")
                .parse::<usize>()
                .ok()
                .filter(|_| {
                    !query_str("projects").is_empty()
                        && query_str("projects").chars().all(|ch| ch.is_ascii_digit())
                })
                .unwrap_or(MAX_LISTED);
            let mut every: Vec<Option<String>> = query_str("all")
                .split('\n')
                .filter(|path| !path.is_empty())
                .map(|path| Some(path.to_string()))
                .collect();
            if query_str("all_no_project") == "1" {
                every.push(None);
            }
            let cwd = self.location(query)?;
            return Ok(json_reply(self.overview(cwd.as_deref(), limit, &every)?));
        }
        if parts == ["api", "models"] {
            // Before there is a session: what one started here could use.
            let cwd = self.location(query)?;
            let base = cwd.as_deref().unwrap_or(&self.cwd);
            let cid = query_str("connection");
            let cfg = if !cid.is_empty() {
                // Another saved connection's models, grouped in the picker.
                connections::picker_config(Some(cid), base)?
            } else {
                session::new_config(base, true, None)
                    .map_err(|e| Failure::Refused(ControlError::new(e)))?
            };
            return Ok(json_reply(models_reply(&cfg)?));
        }
        if parts == ["api", "sidebar"] {
            return Ok(json_reply(self.sidebar(query)?));
        }
        if parts == ["api", "archived"] {
            // A project's archived sessions, which the list leaves out.
            let project: Option<String> = if query_str("no_project") == "1" {
                None
            } else {
                Some(query_str("path").to_string())
            };
            let hits: Vec<Map<String, Value>> = session::all_sessions()
                .into_iter()
                .filter(|s| {
                    truthy(s.get("archived"))
                        && truthy(s.get("interactive"))
                        && session::project_path(s).and_then(|v| v.as_str().map(str::to_string))
                            == project
                })
                .map(|s| self.row(&s))
                .collect();
            return Ok(json_reply(obj(json!({"hits": hits}))));
        }
        if parts == ["api", "commands"] {
            let sid = query_str("session");
            let controller = if sid.is_empty() {
                None
            } else {
                Some(self.controller(sid)?)
            };
            let cwd = self.location(query)?;
            return Ok(json_reply(obj(json!({
                "commands": self.commands(cwd.as_deref(), controller.as_deref()),
            }))));
        }
        if parts == ["api", "settings"] {
            let cwd = self.location(query)?;
            return Ok(json_reply(self.settings(cwd.as_deref())?));
        }
        if parts == ["api", "search"] {
            let q: String = query_str("q").chars().take(200).collect();
            let cwd = self.location(query)?;
            return Ok(json_reply(obj(json!({
                "hits": self.search(&q, 40),
                "projects": self.found_projects(&q, cwd.as_deref()),
            }))));
        }
        if parts == ["api", "files"] {
            let cwd = self.location(query)?;
            let files = match &cwd {
                Some(cwd) => self.files(cwd, query_str("q")),
                None => Vec::new(),
            };
            return Ok(json_reply(obj(json!({"files": files}))));
        }
        if parts.len() == 4 && parts[..2] == ["api", "mcp"] && parts[3] == "tools" {
            let settings = session::load_settings();
            let spec = mcp::servers(&settings)
                .into_iter()
                .find(|(name, _)| name == parts[2])
                .map(|(_, spec)| spec);
            let Some(spec) = spec else {
                return Err(ApiError::new(404, "No such MCP server.").into());
            };
            let tools = (|| -> Result<Vec<Map<String, Value>>, mcp::McpError> {
                let mut client = mcp::open_client(parts[2], &spec, 30.0)?;
                let entered = client.enter().and_then(|()| client.tools());
                client.close();
                entered
            })()
            .map_err(|exc| ApiError::new(502, format!("{}: {exc}", parts[2])))?;
            return Ok(json_reply(obj(json!({
                "tools": tools.iter().map(|tool| json!({
                    "name": tool.get("name").cloned().unwrap_or(Value::Null),
                    "description": py_str(tool.get("description")).trim()
                        .chars().take(400).collect::<String>(),
                })).collect::<Vec<_>>(),
            }))));
        }
        if parts.len() == 3 && parts[..2] == ["api", "sessions"] {
            let controller = self.controller(parts[2])?;
            // ?history=recent pages the newest turns (older ones by cursor);
            // ?history=sent&before= pages the person's messages alone. Opening
            // a conversation also returns the reply being streamed (said) and
            // the event cursor (seq) it pairs with (upstream 4eab151).
            let mode = query_str("history");
            let before = if mode == "recent" || mode == "sent" {
                query_str("before")
            } else {
                ""
            };
            if !before.is_empty() || mode == "sent" {
                if !valid_history_cursor(before) {
                    return Err(ApiError::new(400, "Invalid history cursor.").into());
                }
                let Some(page) = controller.history_page(before, mode == "sent") else {
                    return Err(ApiError::code(
                        409,
                        "Conversation changed. Reopen it to see earlier messages.",
                        "history_changed",
                    )
                    .into());
                };
                return Ok(json_reply(page));
            }
            if mode == "recent" {
                let Some(page) = controller.opening_history(true) else {
                    return Err(ApiError::code(
                        409,
                        "Conversation changed. Reopen it to see earlier messages.",
                        "history_changed",
                    )
                    .into());
                };
                let mut out = Map::new();
                let mut state = controller.state();
                for key in ["plan", "plan_revision", "plan_touched"] {
                    state.shift_remove(key);
                    if let Some(value) = page.get(key) {
                        state.insert(key.into(), value.clone());
                    }
                }
                out.insert("state".into(), Value::Object(state));
                out.extend(page);
                out.insert(
                    "asset_ticket".into(),
                    json!(self.issue_ticket(&format!("/api/sessions/{}/", parts[2]), "")),
                );
                out.insert("asset_ticket_expires_in".into(), json!(TICKET_TTL_S));
                return Ok(json_reply(out));
            }
            // The full history, streamed into one preallocated buffer
            // (Content-Length is kept): no root Value tree and no second
            // 100 MB String for a large session. The bytes are the same
            // object json_reply produced — same key order, same serializer
            // for every part. A reply finishing mid-read retries the read
            // (the buffer is truncated and rewritten), so said never repeats
            // what the history already shows.
            let mut body = Vec::new();
            let mut initial_state = Map::new();
            let mut elapsed = None;
            let opening = controller.opening_streamed(&mut |dir| {
                body.clear();
                initial_state = controller.state();
                body.extend_from_slice(b",\"history\":");
                history_json(dir, &mut body);
                elapsed = crate::control::session_elapsed(dir);
            });
            let Some((said, seq, plan)) = opening else {
                return Err(ApiError::code(
                    409,
                    "Conversation changed. Reopen it to see earlier messages.",
                    "history_changed",
                )
                .into());
            };
            for key in ["plan", "plan_revision", "plan_touched"] {
                initial_state.shift_remove(key);
            }
            initial_state.extend(plan.clone());
            let mut prefix = b"{\"state\":".to_vec();
            let _ = serde_json::to_writer(&mut prefix, &initial_state);
            prefix.extend_from_slice(&body);
            body = prefix;
            for (key, value) in &plan {
                body.push(b',');
                let _ = serde_json::to_writer(&mut body, key);
                body.push(b':');
                let _ = serde_json::to_writer(&mut body, value);
            }
            body.extend_from_slice(b",\"said\":");
            let _ = serde_json::to_writer(&mut body, &said);
            body.extend_from_slice(b",\"seq\":");
            let _ = serde_json::to_writer(&mut body, &seq);
            if let Some(elapsed) = elapsed {
                body.extend_from_slice(b",\"session_elapsed\":");
                let _ = serde_json::to_writer(&mut body, &elapsed);
            }
            body.extend_from_slice(b",\"asset_ticket\":");
            let ticket = self.issue_ticket(&format!("/api/sessions/{}/", parts[2]), "");
            let _ = serde_json::to_writer(&mut body, &ticket);
            body.extend_from_slice(b",\"asset_ticket_expires_in\":");
            let _ = serde_json::to_writer(&mut body, &TICKET_TTL_S);
            body.push(b'}');
            return Ok(Reply::Bytes {
                status: 200,
                body,
                content_type: "application/json; charset=utf-8".into(),
                headers: Vec::new(),
            });
        }
        if parts.len() == 5
            && parts[..2] == ["api", "sessions"]
            && matches!(parts[3], "images" | "queued-images")
        {
            if !is_picture_name(parts[4]) {
                return Err(ApiError::new(404, "No such image.").into());
            }
            let mut folder = self.controller(parts[2])?.dir().to_path_buf();
            if parts[3] == "queued-images" {
                folder = folder.join(".state").join("queue");
            }
            let path = folder.join("images").join(parts[4]);
            if !path.is_file() {
                return Err(ApiError::new(404, "No such image.").into());
            }
            let kind = match parts[4].rsplit('.').next().unwrap_or_default() {
                "png" => "image/png",
                "jpg" => "image/jpeg",
                "gif" => "image/gif",
                _ => "image/webp",
            };
            let body = std::fs::read(&path).map_err(|_| ApiError::new(404, "No such image."))?;
            return Ok(Reply::Bytes {
                status: 200,
                body,
                content_type: kind.into(),
                headers: vec![("Cache-Control".into(), "private, max-age=86400".into())],
            });
        }
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "file" {
            let controller = self.controller(parts[2])?;
            let (data, kind) = controller.image_file(query_str("path"))?;
            return Ok(Reply::Bytes {
                status: 200,
                body: data,
                content_type: kind,
                headers: vec![("Cache-Control".into(), "no-store".into())],
            });
        }
        if parts.len() == 4
            && parts[..2] == ["api", "sessions"]
            && matches!(parts[3], "file-info" | "file-preview" | "download")
        {
            let controller = self.controller(parts[2])?;
            let path = linked_file(&controller, query.get("path"))?;
            if parts[3] == "file-info" {
                return Ok(json_reply(linked_file_info(&path)));
            }
            if parts[3] == "file-preview" {
                let mut info = file_preview(&path)?;
                if info.get("kind").and_then(Value::as_str) == Some("html") {
                    let url = self
                        .html_previews
                        .url(&path)
                        .map_err(|e| unexpected(format!("OSError: {e}")))?;
                    info.insert("preview_url".into(), json!(url));
                }
                return Ok(json_reply(info));
            }
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if size > DOWNLOAD_MAX {
                return Err(ApiError::new(
                    413,
                    "This file is too large to download here. Use Show in folder instead.",
                )
                .into());
            }
            let body = std::fs::read(&path)
                .map_err(|_| ApiError::new(404, "This file could not be found or read."))?;
            if body.len() as u64 > DOWNLOAD_MAX {
                return Err(ApiError::new(
                    413,
                    "This file is too large to download here. Use Show in folder instead.",
                )
                .into());
            }
            // Never serve model-written HTML/SVG as our page's origin, even when opened
            // outside the UI.
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Ok(Reply::Bytes {
                status: 200,
                body,
                content_type: "application/octet-stream".into(),
                headers: vec![
                    (
                        "Content-Disposition".into(),
                        format!(
                            "attachment; filename=download; filename*=UTF-8''{}",
                            percent_quote(&name)
                        ),
                    ),
                    (
                        "Content-Security-Policy".into(),
                        "sandbox; default-src 'none'; frame-ancestors 'none'".into(),
                    ),
                ],
            });
        }
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "changes" {
            let controller = self.controller(parts[2])?;
            for name in ["commit", "to"] {
                let value = query_str(name);
                if !value.is_empty()
                    && !(value.len() >= 7
                        && value.len() <= 64
                        && value
                            .chars()
                            .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch)))
                {
                    return Err(ApiError::new(400, "That is not a checkpoint.").into());
                }
            }
            let commit = query.get("commit").and_then(Value::as_str);
            let to = query.get("to").and_then(Value::as_str);
            return Ok(json_reply(controller.changes(commit, to)?));
        }
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "rewind-preview" {
            let controller = self.controller(parts[2])?;
            let n = py_int(query.get("n"), -1)?;
            let mut preview = controller.rewind_preview(n)?;
            if self
                .workbench
                .idle_folder(&workdir_of(&controller), false)
                .is_err()
            {
                preview = obj(json!({
                    "files": [],
                    "off": "Another conversation is working in this folder. \
                            Only the conversation will be undone.",
                }));
            }
            return Ok(json_reply(preview));
        }
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "context" {
            let controller = self.controller(parts[2])?;
            return Ok(json_reply(controller.context()));
        }
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "export" {
            let controller = self.controller(parts[2])?;
            let md = query_str("format") == "md";
            let body = if md {
                session::export_markdown(controller.dir(), 60)
            } else {
                export::export_html(controller.dir())
            };
            let ext = if md { "md" } else { "html" };
            // Named after the session's title, cleaned of what a file name cannot hold;
            // an ASCII name for old browsers.
            let title = py_str(session::info(controller.dir()).get("title"));
            let cleaned: String = title
                .chars()
                .filter(|ch| {
                    !matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
                        && (*ch as u32) >= 0x20
                })
                .collect();
            let mut title = String::new();
            let mut dashed = false;
            for ch in cleaned.chars() {
                if ch.is_whitespace() || ch == '.' {
                    if !dashed {
                        title.push('-');
                        dashed = true;
                    }
                } else {
                    title.push(ch);
                    dashed = false;
                }
            }
            let title: String = title.trim_matches(['-', '_']).chars().take(80).collect();
            let plain: String = title
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
                .collect();
            let plain = plain.trim_matches(['-', '_']);
            let plain = if plain.is_empty() {
                controller.dir_name()
            } else {
                plain.to_string()
            };
            let wide = percent_quote(&format!(
                "freehand-{}.{ext}",
                if title.is_empty() {
                    controller.dir_name()
                } else {
                    title
                }
            ));
            return Ok(Reply::Bytes {
                status: 200,
                body: body.into_bytes(),
                content_type: if md {
                    "text/markdown; charset=utf-8".into()
                } else {
                    "text/html; charset=utf-8".into()
                },
                headers: vec![
                    (
                        "Content-Disposition".into(),
                        format!(
                            "attachment; filename=\"freehand-{plain}.{ext}\"; \
                             filename*=UTF-8''{wide}"
                        ),
                    ),
                    ("Content-Security-Policy".into(), "sandbox".into()),
                ],
            });
        }
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "models" {
            let controller = self.controller(parts[2])?;
            let cfg = controller.agent_cfg();
            return Ok(json_reply(models_reply(&cfg)?));
        }
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "state" {
            // The page asks when its event stream may have missed the turn's
            // end (a half-open connection on a phone): the state alone, and
            // the newest event's seq, so it can tell a missed idle from
            // missed content. The history is not resent.
            let controller = self.controller(parts[2])?;
            return Ok(json_reply(obj(json!({
                "state": controller.state(), "seq": controller.seq(),
            }))));
        }
        Err(ApiError::new(404, "Not found.").into())
    }

    fn post(&self, parts: &[&str], data: &Map<String, Value>) -> RouteResult<Reply> {
        if parts == ["api", "model-icons"] {
            // The brand icons of model names, asked for in one batch.
            let asked = data
                .get("models")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let names: Vec<String> = asked
                .iter()
                .take(1000)
                .filter(|name| truthy(Some(name)))
                .map(|name| py_str(Some(name)).chars().take(200).collect())
                .collect();
            return Ok(json_reply(obj(json!({
                "icons": modelicons::icons_for(&names),
            }))));
        }
        if parts.len() == 3 && parts[..2] == ["api", "workbench"] {
            return Ok(json_reply(self.workbench.post(parts[2], data)?));
        }
        if parts == ["api", "shutdown"] {
            // A background server being replaced by a newer build.
            let on_shutdown = self
                .on_shutdown
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let Some(on_shutdown) = on_shutdown else {
                return Err(ApiError::new(404, "Not found.").into());
            };
            if self.busy() {
                return Err(ApiError::new(409, "Something is running here.").into());
            }
            on_shutdown();
            return Ok(json_reply(obj(json!({"ok": true}))));
        }
        if parts == ["api", "trust"] {
            let folder = self.folder(data.get("cwd"))?;
            session::set_trust(&folder, truthy(data.get("trusted")))
                .map_err(|e| unexpected(format!("OSError: {e}")))?;
            return Ok(json_reply(obj(json!({"ok": true}))));
        }
        if parts == ["api", "sessions"] {
            let cwd = self.location(data)?;
            let controller = self.create(cwd.as_deref(), data.get("worktree"))?;
            return Ok(json_reply(obj(json!({"id": controller.dir_name()}))));
        }
        if parts == ["api", "projects"] {
            let raw = data.get("path").cloned().unwrap_or(Value::Null);
            let path = self.list_project(&raw, !truthy(data.get("remove")))?;
            return Ok(json_reply(obj(json!({"path": path}))));
        }
        if parts == ["api", "settings"] {
            let key = py_str(data.get("key"));
            let value = data.get("value").cloned().unwrap_or(Value::Null);
            if !settings_value_ok(&key, &value) {
                return Err(
                    ApiError::new(400, format!("{key} cannot be set to that here.")).into(),
                );
            }
            if value.is_null() {
                let mut kept = session::read_settings()?;
                kept.remove(&key);
                session::write_settings(&kept).map_err(|e| unexpected(format!("OSError: {e}")))?;
            } else {
                session::save_setting(&key, value)
                    .map_err(|e| unexpected(format!("OSError: {e}")))?;
            }
            let cwd = self.location(data)?;
            return Ok(json_reply(self.settings(cwd.as_deref())?));
        }
        if parts == ["api", "login"] {
            if data.get("service").and_then(Value::as_str) == Some("chatgpt") {
                return Ok(json_reply(obj(json!({"signin": self.sign_in()}))));
            }
            if data.get("service").and_then(Value::as_str) == Some("copilot") {
                let signin =
                    self.sign_in_copilot(data.get("allow_plaintext") == Some(&Value::Bool(true)))?;
                return Ok(json_reply(obj(json!({"signin": signin}))));
            }
            self.save_key(
                &py_str(data.get("service")),
                &py_str(data.get("key")),
                truthy(data.get("default")),
            )?;
            let cwd = self.location(data)?;
            return Ok(json_reply(self.settings(cwd.as_deref())?));
        }
        if parts == ["api", "mcp"] {
            let name = py_str(data.get("name"));
            let raw = session::read_settings()?
                .get("mcp_servers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if truthy(data.get("remove")) {
                let kept: Map<String, Value> =
                    raw.into_iter().filter(|(key, _)| key != &name).collect();
                session::save_setting("mcp_servers", Value::Object(kept))
                    .map_err(|e| unexpected(format!("OSError: {e}")))?;
                let cwd = self.location(data)?;
                return Ok(json_reply(self.settings(cwd.as_deref())?));
            }
            let name_ok = !name.is_empty()
                && name
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric())
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'));
            if !name_ok {
                return Err(ApiError::new(
                    400,
                    "A server's name is letters, digits, `_`, `.` and `-`.",
                )
                .into());
            }
            let mut data = data.clone();
            if data.contains_key("command_line") || data.contains_key("pairs_line") {
                let (argv, pairs) = workbench::parse_mcp(
                    &py_str(data.get("command_line")),
                    &py_str(data.get("pairs_line")),
                )?;
                data.insert("argv".into(), json!(argv));
                data.insert("pairs".into(), Value::Object(pairs));
            }
            let pairs: Map<String, Value> = data
                .get("pairs")
                .and_then(Value::as_object)
                .map(|pairs| {
                    pairs
                        .iter()
                        .filter(|(_, value)| value.is_string())
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let url = py_str(data.get("url"));
            let spec = if url.starts_with("http://") || url.starts_with("https://") {
                let mut spec = obj(json!({"url": url}));
                if !pairs.is_empty() {
                    spec.insert("headers".into(), Value::Object(pairs));
                }
                spec
            } else if let Some(argv) = data
                .get("argv")
                .and_then(Value::as_array)
                .filter(|argv| !argv.is_empty() && argv.iter().all(|arg| arg.is_string()))
            {
                let mut spec = obj(json!({
                    "command": argv[0],
                    "args": argv[1..],
                }));
                if !pairs.is_empty() {
                    spec.insert("env".into(), Value::Object(pairs));
                }
                spec
            } else {
                return Err(ApiError::new(
                    400,
                    "Give the command that starts the server, or its http(s) address.",
                )
                .into());
            };
            let mut servers = raw;
            servers.insert(name, Value::Object(spec));
            session::save_setting("mcp_servers", Value::Object(servers))
                .map_err(|e| unexpected(format!("OSError: {e}")))?;
            let cwd = self.location(&data)?;
            return Ok(json_reply(self.settings(cwd.as_deref())?));
        }
        if parts.len() == 5
            && parts[..2] == ["api", "sessions"]
            && parts[4] == "stop"
            && parts[3] == "jobs"
        {
            return Err(ApiError::new(400, "A job ID is required.").into());
        }
        if parts.len() == 6
            && parts[..2] == ["api", "sessions"]
            && parts[3] == "jobs"
            && parts[5] == "stop"
        {
            let controller = self.controller(parts[2])?;
            let job = controller.stop_job(parts[4])?;
            return Ok(json_reply(obj(
                json!({"job":job,"state":controller.state()}),
            )));
        }
        if parts.len() == 4 && parts[..2] == ["api", "sessions"] {
            let controller = self.controller(parts[2])?;
            let action = parts[3];
            match action {
                "file-action" => {
                    let path = linked_file(&controller, data.get("path"))?;
                    let action = py_str(data.get("action"));
                    let url = if action == "browser" && HTML_FILES.contains(&suffix(&path).as_str())
                    {
                        self.html_previews
                            .url(&path)
                            .map_err(|e| unexpected(format!("OSError: {e}")))?
                    } else {
                        String::new()
                    };
                    let editor = data
                        .get("editor")
                        .map(|value| py_str(Some(value)))
                        .unwrap_or_else(|| "code".to_string());
                    linked_file_action(&path, &action, &url, &editor)?;
                    return Ok(json_reply(obj(json!({"ok": true}))));
                }
                "message" => {
                    use base64::Engine as _;
                    let mut images: Vec<(String, Vec<u8>)> = Vec::new();
                    let given = data
                        .get("images")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for image in given.iter().take(IMAGES_MAX) {
                        let Some(image) = image.as_object() else {
                            return Err(ApiError::new(400, "An image could not be read.").into());
                        };
                        let encoded = py_str(image.get("data"));
                        let raw = base64::engine::general_purpose::STANDARD
                            .decode(encoded.as_bytes())
                            .map_err(|_| ApiError::new(400, "An image could not be read."))?;
                        if raw.len() > IMAGE_MAX {
                            let name = py_str(image.get("name"));
                            return Err(ApiError::new(
                                413,
                                format!(
                                    "{} is larger than 4 MB.",
                                    if name.is_empty() { "An image" } else { &name }
                                ),
                            )
                            .into());
                        }
                        let name = py_str(image.get("name"));
                        images.push((
                            if name.is_empty() {
                                "image".to_string()
                            } else {
                                name
                            },
                            raw,
                        ));
                    }
                    images.extend(self.pictures(&controller, data.get("pictures"))?);
                    let mode = data
                        .get("mode")
                        .map(|value| py_str(Some(value)))
                        .unwrap_or_else(|| "steer".to_string());
                    if !matches!(mode.as_str(), "steer" | "queue") {
                        return Err(
                            ApiError::new(400, "Message mode must be steer or queue.").into()
                        );
                    }
                    images.truncate(IMAGES_MAX);
                    let text = self.expand(&controller, &py_str(data.get("text")));
                    let result = controller.send_mode(&text, images, &mode)?;
                    return Ok(json_reply(obj(json!({"result": result}))));
                }
                "shell" => {
                    let event = controller.shell(
                        &py_str(data.get("command")),
                        data.get("share") != Some(&Value::Bool(false)),
                    )?;
                    return Ok(json_reply(event));
                }
                "revert-files" => {
                    let paths: Vec<String> = match data.get("paths").and_then(Value::as_array) {
                        Some(paths)
                            if !paths.is_empty() && paths.iter().all(|path| path.is_string()) =>
                        {
                            paths.iter().map(|path| py_str(Some(path))).collect()
                        }
                        _ => return Err(ApiError::new(400, "Choose the files to put back.").into()),
                    };
                    return Ok(json_reply(controller.revert_files(&paths)?));
                }
                "put-back" => {
                    self.workbench
                        .idle_folder(&workdir_of(&controller), false)?;
                    let mut done = controller.put_back()?;
                    done.insert("state".into(), Value::Object(controller.state()));
                    return Ok(json_reply(done));
                }
                "undo" => {
                    self.workbench
                        .idle_folder(&workdir_of(&controller), false)?;
                    let mut done = controller.undo()?;
                    done.insert("state".into(), Value::Object(controller.state()));
                    return Ok(json_reply(done));
                }
                "rewind" => {
                    controller.idle()?;
                    if matches!(
                        data.get("what").and_then(Value::as_str),
                        Some("code" | "both")
                    ) && self
                        .workbench
                        .idle_folder(&workdir_of(&controller), false)
                        .is_err()
                    {
                        return Err(ApiError::code(
                            409,
                            "Another conversation is working in this folder. \
                             Uncheck ‘Revert file changes’ to undo the conversation only, \
                             or stop that conversation first.",
                            "folder_busy",
                        )
                        .into());
                    }
                    let n = py_int(data.get("n"), -1)?;
                    let asked: Vec<Map<String, Value>> = history(controller.dir())
                        .into_iter()
                        .filter(|entry| {
                            entry.get("type").and_then(Value::as_str) == Some("user")
                                && entry.get("n").and_then(Value::as_i64) == Some(n)
                        })
                        .collect();
                    let mut done = controller.rewind(
                        n,
                        &py_str(data.get("what")),
                        data.get("force") == Some(&Value::Bool(true)),
                    )?;
                    // The message's images, for the input (or to send again): they stay
                    // in the session's folder.
                    let pictures = if done.get("conversation") == Some(&Value::Bool(true)) {
                        asked
                            .first()
                            .and_then(|entry| entry.get("pictures").cloned())
                            .unwrap_or(json!([]))
                    } else {
                        json!([])
                    };
                    done.insert("pictures".into(), pictures);
                    done.insert("state".into(), Value::Object(controller.state()));
                    done.insert("history".into(), json!(history(controller.dir())));
                    return Ok(json_reply(done));
                }
                "flag" => {
                    let name = py_str(data.get("name"));
                    if !matches!(name.as_str(), "pinned" | "archived") {
                        return Err(ApiError::new(400, "A session is pinned or archived.").into());
                    }
                    self.flag(parts[2], &name, truthy(data.get("on")))?;
                    return Ok(json_reply(obj(json!({"state": controller.state()}))));
                }
                "branch" => {
                    let n = py_int(data.get("n"), -1)?;
                    let dir = controller.branch(n)?;
                    return Ok(json_reply(obj(json!({
                        "id": dir.file_name().map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    }))));
                }
                "delete" => {
                    self.remove(parts[2])?;
                    return Ok(json_reply(obj(json!({"ok": true}))));
                }
                "interrupt" => {
                    controller.interrupt();
                    return Ok(json_reply(obj(json!({"ok": true}))));
                }
                "unqueue" => {
                    controller.unqueue(&py_str(data.get("text")), &py_str(data.get("queue_id")))?;
                    return Ok(json_reply(obj(json!({"state": controller.state()}))));
                }
                "suggestion" => {
                    return Ok(json_reply(controller.suggest(
                        &py_str(data.get("turn")),
                        data.get("cancel") == Some(&Value::Bool(true)),
                    )));
                }
                "config" => {
                    // The handoff outcome rides along either way: old
                    // clients read only state/error and ignore it.
                    match controller.configure(
                        &py_str(data.get("key")),
                        data.get("value").cloned().unwrap_or(Value::Null),
                    ) {
                        Ok(outcome) => {
                            return Ok(json_reply(config_reply(
                                controller.state(),
                                outcome.handoff,
                            )));
                        }
                        Err(problem) => {
                            return Err(config_refused(controller.state(), problem).into());
                        }
                    }
                }
                "title" => {
                    let title: String = py_str(data.get("title"))
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(200)
                        .collect();
                    session::set_title(controller.dir(), &title)
                        .map_err(|e| unexpected(format!("OSError: {e}")))?;
                    let state = controller.state();
                    // The other tabs.
                    controller.emit(obj(json!({
                        "type": "title",
                        "title": state.get("title").cloned()
                            .filter(|v| truthy(Some(v))).unwrap_or(json!("")),
                    })));
                    return Ok(json_reply(obj(json!({"state": state}))));
                }
                _ => {}
            }
        }
        Err(ApiError::new(404, "Not found.").into())
    }
}

/// A config change that landed (or queued): the fresh state plus the
/// handoff outcome, whose status says applied / pending /
/// recovery-required. Non-model keys carry the same shape.
fn config_reply(state: Map<String, Value>, handoff: Value) -> Map<String, Value> {
    obj(json!({"state": state, "handoff": handoff}))
}

/// A refused config change: 409 in the old refused shape (error /
/// code / detail, so old clients keep working), with the unchanged
/// state and a refused handoff attached for clients that read them.
/// Applied/pending models come from the state's own handoff when it
/// has one, else from its model/pending fields.
fn config_refused(state: Map<String, Value>, problem: String) -> ApiError {
    let mut handoff = state
        .get("handoff")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            obj(json!({
                "applied_model": state.get("model").cloned().unwrap_or(Value::Null),
                "pending_model": state
                    .get("pending")
                    .and_then(Value::as_object)
                    .and_then(|pending| pending.get("model").cloned())
                    .unwrap_or(Value::Null),
            }))
        });
    handoff.insert("status".into(), json!("refused"));
    handoff.insert("problem".into(), json!({"message": problem.clone()}));
    ApiError::code(409, problem, "refused")
        .extra("detail", json!(""))
        .extra("state", Value::Object(state))
        .extra("handoff", Value::Object(handoff))
}

fn models_reply(cfg: &Map<String, Value>) -> RouteResult<Map<String, Value>> {
    model_catalog::models_reply(cfg).map_err(|exc| {
        // No key, no network, a service without a model list.
        let (code, message) = connections::discovery_error(&exc);
        Failure::Api(ApiError::code(502, message, &format!("discovery_{code}")))
    })
}

// ---- the HTTP server ------------------------------------------------------------------- //

/// The running server: `make_server`'s httpd and hub together.
pub struct Server {
    hub: Arc<Hub>,
    listener: Arc<Mutex<Option<TcpListener>>>,
    port: u16,
    shutdown: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>, // live connection threads, capped at MAX_CONNECTIONS
}

pub fn make_server(cwd: &Path, port: u16) -> std::io::Result<Arc<Server>> {
    make_server_on(cwd, "127.0.0.1", port)
}

/// As [`make_server`], on a chosen interface: container deployment binds 0.0.0.0
/// behind the platform's reverse proxy (see FREEHAND_PUBLIC_ORIGIN).
pub fn make_server_on(cwd: &Path, host: &str, port: u16) -> std::io::Result<Arc<Server>> {
    let hub = Hub::new(cwd);
    let listener = TcpListener::bind((host, port))?;
    let port = listener.local_addr()?.port();
    Ok(Arc::new(Server {
        hub,
        listener: Arc::new(Mutex::new(Some(listener))),
        port,
        shutdown: Arc::new(AtomicBool::new(false)),
        closed: Arc::new(AtomicBool::new(false)),
        connections: Arc::new(AtomicUsize::new(0)),
    }))
}

impl Server {
    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}/?token={}", self.port, self.hub.token())
    }

    /// Serve until [`shutdown`](Self::shutdown): a thread per connection, as
    /// ThreadingHTTPServer does, but never more than MAX_CONNECTIONS at once —
    /// a connection past the cap is dropped on accept, before it costs a thread.
    pub fn serve_forever(self: &Arc<Self>) {
        let listener = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(listener) = listener else {
            return;
        };
        let _ = listener.set_nonblocking(true);
        while !self.shutdown.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let Some(slot) = ConnectionSlot::acquire(&self.connections, MAX_CONNECTIONS)
                    else {
                        drop(stream); // at capacity: refuse before spawning a thread
                        continue;
                    };
                    let server = Arc::clone(self);
                    // If the spawn itself fails the closure (and its slot) is dropped.
                    let _ = std::thread::Builder::new()
                        .name("freehand-http".into())
                        .spawn(move || {
                            let _slot = slot; // released when the connection ends
                            handle_connection(&server, stream);
                        });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(25)),
            }
        }
        // Hand the listener back so close() can drop it (server_close).
        *self.listener.lock().unwrap_or_else(|e| e.into_inner()) = Some(listener);
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    /// `server_close`: controllers closed and their suggestions cancelled, the
    /// workbench's terminals and the HTML previews shut, the listener dropped.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.hub.close();
        self.listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    pub fn interrupt_all(&self) {
        for controller in self.hub.controllers() {
            controller.interrupt();
        }
    }

    pub fn join_workers(&self, timeout_s: f64) {
        for controller in self.hub.controllers() {
            controller.join_worker(Duration::from_secs_f64(timeout_s.max(0.0)));
        }
    }
}

impl crate::daemon::BackgroundServer for Server {
    fn address(&self) -> String {
        Server::address(self)
    }

    fn token(&self) -> String {
        self.hub.token().to_string()
    }

    fn idle_for(&self) -> f64 {
        self.hub.idle_for()
    }

    fn serve_forever(&self) {
        // The trait is called on an Arc<dyn BackgroundServer>; connection threads need
        // an Arc<Server>, and every field is shared, so this is the same server.
        let server = Arc::new(Server {
            hub: Arc::clone(&self.hub),
            listener: Arc::clone(&self.listener),
            port: self.port,
            shutdown: Arc::clone(&self.shutdown),
            closed: Arc::clone(&self.closed),
            connections: Arc::clone(&self.connections),
        });
        server.serve_forever();
    }

    fn shutdown(&self) {
        Server::shutdown(self);
    }

    fn set_build(&self, build: String) {
        self.hub.set_build(build);
    }

    fn set_on_shutdown(&self, on_shutdown: Arc<dyn Fn() + Send + Sync>) {
        self.hub.set_on_shutdown(on_shutdown);
    }

    fn interrupt_all(&self) {
        Server::interrupt_all(self);
    }

    fn join_workers(&self, timeout_s: f64) {
        Server::join_workers(self, timeout_s);
    }
}

/// One admitted connection, counted against the cap until dropped.
struct ConnectionSlot(Arc<AtomicUsize>);

impl ConnectionSlot {
    fn acquire(counter: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        // Claim first, then check: racing accepts may push the counter past max
        // briefly, but never the number of admitted connections.
        if counter.fetch_add(1, Ordering::SeqCst) >= max {
            counter.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self(Arc::clone(counter)))
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Request {
    method: String,
    path: String,
    query: Map<String, Value>,
    headers: Vec<(String, String)>,
    close: bool,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn parse_query(query: &str) -> Map<String, Value> {
    // parse_qs: blank values are dropped, the first of a name wins.
    let mut out = Map::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        let value = percent_decode(value, true);
        if value.is_empty() {
            continue;
        }
        out.entry(percent_decode(name, true))
            .or_insert(json!(value));
    }
    out
}

/// One line of at most `max` bytes (newline included), or None on EOF, a read
/// error/timeout, or a longer line. Reads at most max+1 bytes, so an endless
/// line is refused without buffering it.
fn read_capped_line<R: BufRead>(reader: &mut R, max: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let read = reader
        .by_ref()
        .take(max as u64 + 1)
        .read_until(b'\n', &mut buf)
        .ok()?;
    if read == 0 || buf.len() > max {
        return None;
    }
    Some(buf)
}

fn read_request<R: BufRead>(reader: &mut R) -> Option<Request> {
    // Parsed before auth, so every line is byte-capped; over the cap the
    // connection is simply dropped (None), as for a malformed request.
    let line = String::from_utf8(read_capped_line(reader, REQUEST_LINE_MAX)?).ok()?;
    let mut fields = line.split_whitespace();
    let method = fields.next()?.to_string();
    let target = fields.next()?.to_string();
    let version = fields.next().unwrap_or("HTTP/1.1").to_string();
    let mut headers = Vec::new();
    let mut headers_total = 0usize;
    loop {
        let raw = read_capped_line(reader, HEADER_LINE_MAX)?;
        headers_total += raw.len();
        if headers_total > HEADERS_TOTAL_MAX {
            return None;
        }
        let line = String::from_utf8(raw).ok()?;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
        if headers.len() > 200 {
            return None;
        }
    }
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), parse_query(query)),
        None => (target, Map::new()),
    };
    let connection = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("connection"))
        .map(|(_, value)| value.to_lowercase())
        .unwrap_or_default();
    let close = connection.contains("close")
        || (version == "HTTP/1.0" && !connection.contains("keep-alive"));
    Some(Request {
        method,
        path,
        query,
        headers,
        close,
    })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Request Entity Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        _ => "Error",
    }
}

fn write_reply(
    stream: &mut TcpStream,
    status: u16,
    body: &[u8],
    content_type: &str,
    headers: &[(String, String)],
    close: bool,
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n",
        reason(status),
        body.len()
    );
    if close {
        head.push_str("Connection: close\r\n");
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn write_json(
    stream: &mut TcpStream,
    payload: &Value,
    status: u16,
    close: bool,
) -> std::io::Result<()> {
    let body = serde_json::to_string(payload).unwrap_or_default();
    write_reply(
        stream,
        status,
        body.as_bytes(),
        "application/json; charset=utf-8",
        &[],
        close,
    )
}

impl Server {
    fn own_origin(&self) -> Vec<String> {
        let mut origins = vec![
            format!("http://127.0.0.1:{}", self.port),
            format!("http://localhost:{}", self.port),
        ];
        // Behind a reverse proxy (container deployment) the page's origin is the
        // public https address, not the loopback one the proxy forwards to.
        let public = std::env::var("FREEHAND_PUBLIC_ORIGIN").unwrap_or_default();
        let public = public.trim_end_matches('/');
        if !public.is_empty() {
            origins.push(public.to_string());
        }
        origins
    }

    /// The Host header must be this server's own, before any static file is served too
    /// (DNS rebinding).
    fn own_host(&self, request: &Request) -> bool {
        let host = request.header("Host").unwrap_or_default();
        let origins = self.own_origin();
        origins.contains(&format!("http://{host}")) || origins.contains(&format!("https://{host}"))
    }

    fn allowed(&self, request: &Request, changing: bool) -> bool {
        if !self.own_host(request) {
            return false;
        }
        if let Some(origin) = request.header("Origin") {
            if !self.own_origin().iter().any(|own| own == origin) {
                return false;
            }
        }
        if changing {
            let content_type = request
                .header("Content-Type")
                .unwrap_or_default()
                .split(';')
                .next()
                .unwrap_or_default()
                .trim();
            if content_type != "application/json" {
                return false; // a plain form posted from another page cannot be JSON
            }
        }
        if !changing {
            let ticket = request
                .query
                .get("ticket")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !ticket.is_empty() && self.hub.ticket_allows(ticket, &request.path) {
                return true; // EventSource, images, PDF frames and downloads cannot set headers
            }
        }
        let bearer = request.header("Authorization").unwrap_or_default();
        let given = bearer.strip_prefix("Bearer ").unwrap_or_default();
        compare_digest(given, self.hub.token())
    }
}

fn handle_connection(server: &Arc<Server>, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    // A peer that stalls mid-request (or idles on keep-alive) loses the
    // connection instead of pinning this thread. This bounds reads only: the
    // event stream writes on this socket without reading, so SSE is unaffected,
    // and a body that keeps arriving resets the clock on every read.
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    // Likewise a peer that stops reading (dead phone, wedged proxy) must not
    // pin this thread on a blocked write forever. The timeout is per write
    // call, so a slow-but-progressing download or SSE stream is unaffected;
    // only 30s without the kernel accepting bytes drops the connection.
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut stream = stream;
    loop {
        let Some(request) = read_request(&mut reader) else {
            return;
        };
        // BaseHTTPRequestHandler answers Expect: 100-continue while parsing, before
        // the handler runs.
        if request
            .header("Expect")
            .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
            && stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err()
        {
            return;
        }
        let close = match request.method.as_str() {
            "GET" => handle_get(server, &request, &mut stream),
            "POST" => handle_post(server, &request, &mut reader, &mut stream),
            _ => {
                let _ = write_reply(
                    &mut stream,
                    501,
                    b"Unsupported method.\n",
                    "text/plain; charset=utf-8",
                    &[],
                    true,
                );
                true
            }
        };
        if close || request.close {
            return;
        }
    }
}

/// Returns whether the connection closes after this request.
fn handle_get(server: &Arc<Server>, request: &Request, stream: &mut TcpStream) -> bool {
    server.hub.touch();
    let close = request.close;
    if !server.own_host(request) {
        let _ = write_reply(
            stream,
            403,
            b"Not this server's host.\n",
            "text/plain; charset=utf-8",
            &[],
            close,
        );
        return close;
    }
    if request.path.starts_with("/api/model-icons/") && request.path.ends_with(".svg") {
        let slug = &request.path["/api/model-icons/".len()..request.path.len() - 4];
        match modelicons::svg(slug) {
            None => {
                let _ = write_reply(
                    stream,
                    404,
                    b"No such icon.\n",
                    "text/plain; charset=utf-8",
                    &[],
                    close,
                );
            }
            Some(body) => {
                // Public brand assets; still behind Host so a rebound name cannot read
                // them.
                let _ = write_reply(
                    stream,
                    200,
                    &body,
                    "image/svg+xml",
                    &[
                        ("Cache-Control".into(), "max-age=604800".into()),
                        (
                            "Content-Security-Policy".into(),
                            "sandbox; default-src 'none'; style-src 'unsafe-inline'".into(),
                        ),
                    ],
                    close,
                );
            }
        }
        return close;
    }
    if let Some((data, kind)) = static_files().get(&request.path) {
        if request.path == "/" {
            if let Some(token) = request.query.get("token").and_then(Value::as_str) {
                if !compare_digest(token, server.hub.token()) {
                    let _ = write_reply(
                        stream,
                        403,
                        b"This link is not valid for the running server.\n",
                        "text/plain; charset=utf-8",
                        &[],
                        close,
                    );
                    return close;
                }
            }
        }
        let data = if request.path == "/" {
            themed(data)
        } else {
            data.clone()
        };
        let _ = write_reply(
            stream,
            200,
            &data,
            kind,
            &[(
                "Content-Security-Policy".into(),
                "default-src 'self'; img-src 'self' data: blob: \
                 https://www.google.com https://*.gstatic.com; \
                 frame-src 'self' blob: http://localhost:* http://127.0.0.1:*; \
                 frame-ancestors 'none'"
                    .into(),
            )],
            close,
        );
        return close;
    }
    if !server.allowed(request, false) {
        let _ = write_reply(
            stream,
            403,
            b"Open Freehand with the address `freehand web` printed; this one carries no sign-in.\n",
            "text/plain; charset=utf-8",
            &[],
            close,
        );
        return close;
    }
    let parts: Vec<&str> = request
        .path
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "events" {
        let raw_after = request
            .header("Last-Event-ID")
            .map(str::to_string)
            .or_else(|| {
                request
                    .query
                    .get("after")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        let after = raw_after
            .filter(|raw| !raw.is_empty() && raw.chars().all(|ch| ch.is_ascii_digit()))
            .and_then(|raw| raw.parse::<i64>().ok());
        match server.hub.controller(parts[2]) {
            Ok(controller) => {
                events(&controller, after, stream);
                return true;
            }
            Err(exc) => {
                let _ = write_json(stream, &Value::Object(exc.payload), exc.status, close);
                return close;
            }
        }
    }
    match server.hub.get(&request.path, &request.query) {
        Ok(reply) => write_route_reply(stream, reply, close),
        Err(failure) => {
            let (reply, _) = failure_reply(failure);
            write_route_reply(stream, reply, close)
        }
    }
    close
}

fn write_route_reply(stream: &mut TcpStream, reply: Reply, close: bool) {
    match reply {
        Reply::Json(payload, status) => {
            let _ = write_json(stream, &payload, status, close);
        }
        Reply::Bytes {
            status,
            body,
            content_type,
            headers,
        } => {
            let _ = write_reply(stream, status, &body, &content_type, &headers, close);
        }
        Reply::Events(controller, after) => events(&controller, after, stream),
    }
}

/// Server-sent events: the session's state first, then any missed buffered events
/// (Last-Event-ID), then live.
fn events(controller: &Arc<Controller>, after: Option<i64>, stream: &mut TcpStream) {
    let (inbox_tx, inbox_rx) = std::sync::mpsc::channel::<Map<String, Value>>();
    // Subscribe first, atomically with the replay: even if more than a buffer
    // of events arrives while we read a snapshot, none can escape.
    let (listener, missed, mut hello_seq, mut hello_plan) = controller.subscribe(
        after,
        Box::new(move |event: &Map<String, Value>| {
            let _ = inbox_tx.send(event.clone());
        }),
    );
    let mut hello = obj(json!({
        "type": "hello",
        "resumed": missed.is_some(),
        "seq": hello_seq,
        "boot": controller.boot(),
    }));
    if after.is_some() && missed.is_none() {
        // The replay window expired: recover from a history snapshot instead
        // of losing (or repeating) the streamed reply (upstream 4eab151).
        match controller.opening_history(true) {
            Some(snapshot) => {
                hello_seq = snapshot
                    .get("seq")
                    .and_then(Value::as_i64)
                    .unwrap_or(hello_seq);
                hello_plan.clear();
                for key in ["plan", "plan_revision", "plan_touched"] {
                    if let Some(value) = snapshot.get(key) {
                        hello_plan.insert(key.into(), value.clone());
                    }
                }
                hello.insert("snapshot".into(), Value::Object(snapshot));
                hello.insert("seq".into(), json!(hello_seq));
            }
            None => {
                controller.remove_listener(listener);
                let error = ApiError::code(
                    409,
                    "Conversation changed. Reopen it to see new messages.",
                    "history_changed",
                );
                let _ = write_json(stream, &Value::Object(error.payload), error.status, true);
                return;
            }
        }
    }
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
                Cache-Control: no-store\r\nConnection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).is_err() {
        controller.remove_listener(listener);
        return;
    }
    let mut state = controller.state();
    for key in ["plan", "plan_revision", "plan_touched"] {
        state.shift_remove(key);
    }
    state.extend(hello_plan);
    hello.insert("state".into(), Value::Object(state));
    // Keep the hello key order the page has always seen: type, state, ...
    let mut ordered = Map::new();
    ordered.insert("type".into(), json!("hello"));
    ordered.insert(
        "state".into(),
        hello.shift_remove("state").unwrap_or(Value::Null),
    );
    ordered.extend(hello.into_iter().filter(|(key, _)| key != "type"));
    let mut pending: Vec<Map<String, Value>> = vec![ordered];
    pending.extend(missed.unwrap_or_default());
    // Replayed events go out as they are; a live event at or before hello_seq
    // is already in the replay (or in the replacement snapshot).
    loop {
        let replaying = !pending.is_empty();
        let event = if replaying {
            Some(pending.remove(0))
        } else {
            match inbox_rx.recv_timeout(Duration::from_secs_f64(PING_S)) {
                Ok(event) => Some(event),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        let data = match &event {
            Some(event) => {
                let seq = event.get("seq").and_then(Value::as_i64);
                if let Some(seq) = seq {
                    if !replaying
                        && seq <= hello_seq
                        && event.get("type").and_then(Value::as_str) != Some("hello")
                    {
                        continue; // already replayed above
                    }
                }
                let id = if event.get("type").and_then(Value::as_str) == Some("hello") {
                    String::new() // Snapshot cursor must not advance EventSource before replay.
                } else {
                    seq.map(|seq| format!("id: {seq}\n")).unwrap_or_default()
                };
                format!(
                    "{id}data: {}\n\n",
                    serde_json::to_string(event).unwrap_or_default()
                )
            }
            None => ": ping\n\n".to_string(),
        };
        if stream.write_all(data.as_bytes()).is_err() || stream.flush().is_err() {
            break;
        }
    }
    controller.remove_listener(listener);
}

/// Returns whether the connection closes after this request.
fn handle_post(
    server: &Arc<Server>,
    request: &Request,
    reader: &mut BufReader<TcpStream>,
    stream: &mut TcpStream,
) -> bool {
    server.hub.touch();
    if !server.allowed(request, true) {
        // The body is not read: the connection cannot carry another request, which
        // would start inside it.
        let _ = write_json(
            stream,
            &json!({
                "error": "This request did not come from Freehand's own page.",
                "code": "forbidden",
            }),
            403,
            true,
        );
        return true;
    }
    let result = read_body(request, reader).and_then(|data| {
        let parts: Vec<&str> = request
            .path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        server.hub.post(&parts, &data)
    });
    match result {
        Ok(reply) => {
            write_route_reply(stream, reply, request.close);
            request.close
        }
        Err(failure) => {
            let (reply, refused) = failure_reply(failure);
            // Perhaps refused before the body was read: as above.
            let close = request.close || refused;
            write_route_reply(stream, reply, close);
            close
        }
    }
}

fn read_body(
    request: &Request,
    reader: &mut BufReader<TcpStream>,
) -> RouteResult<Map<String, Value>> {
    let raw_len = request.header("Content-Length").unwrap_or("0").trim();
    let length: i64 = raw_len
        .parse()
        .map_err(|_| ApiError::new(400, "Invalid Content-Length header."))?;
    if length < 0 {
        return Err(ApiError::new(400, "Invalid Content-Length header.").into());
    }
    if length > BODY_MAX {
        return Err(ApiError::new(413, "The request is too large.").into());
    }
    let mut body = vec![0u8; length as usize];
    reader
        .read_exact(&mut body)
        .map_err(|e| unexpected(format!("OSError: {e}")))?;
    if body.is_empty() {
        body = b"{}".to_vec();
    }
    let data: Value = serde_json::from_slice(&body)
        .map_err(|_| ApiError::new(400, "The request body is not JSON."))?;
    match data {
        Value::Object(map) => Ok(map),
        _ => Err(ApiError::new(400, "The request body must be a JSON object.").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn model_catalog_guidance_keeps_discovery_error_response() {
        // auth=none guarantees this failure needs neither credentials nor network.
        let cfg = obj(json!({
            "provider": "anthropic", "auth": "none",
            "api_base": "http://127.0.0.1:1/catalog-error-test",
            "api_key_env": "MODEL_CATALOG_TEST_KEY",
        }));
        let Err(Failure::Api(error)) = models_reply(&cfg) else {
            panic!("expected a discovery API error");
        };
        assert_eq!(error.status, 502);
        assert_eq!(
            error.payload,
            obj(json!({
                "code": "discovery_credentials",
                "error": "No Anthropic API key: `freehand login anthropic` saves one (or set $MODEL_CATALOG_TEST_KEY).",
            }))
        );
    }

    #[test]
    fn config_reply_carries_state_and_handoff() {
        let reply = config_reply(
            obj(json!({"model": "new"})),
            json!({"status": "pending", "applied_model": "old", "pending_model": "new",
                   "problem": null}),
        );
        assert_eq!(reply["state"]["model"], json!("new"));
        assert_eq!(reply["handoff"]["status"], json!("pending"));
        assert_eq!(reply["handoff"]["pending_model"], json!("new"));
    }

    #[test]
    fn config_refused_is_409_with_state_and_refused_handoff() {
        // No handoff in state: applied/pending come from model/pending.
        let refused = config_refused(
            obj(json!({"model": "old", "pending": {"model": "queued"}})),
            "too big for the window".to_string(),
        );
        assert_eq!(refused.status, 409);
        assert_eq!(refused.payload["error"], json!("too big for the window"));
        assert_eq!(refused.payload["code"], json!("refused"));
        assert_eq!(refused.payload["state"]["model"], json!("old"));
        assert_eq!(refused.payload["handoff"]["status"], json!("refused"));
        assert_eq!(refused.payload["handoff"]["applied_model"], json!("old"));
        assert_eq!(refused.payload["handoff"]["pending_model"], json!("queued"));
        assert_eq!(
            refused.payload["handoff"]["problem"]["message"],
            json!("too big for the window")
        );
        // A state handoff keeps its diagnostics; only status/problem change.
        let refused = config_refused(
            obj(json!({"model": "old", "pending": {},
                       "handoff": {"status": "applied", "applied_model": "old",
                                   "pending_model": null, "protocol_only": 2,
                                   "problem": null}})),
            "nope".to_string(),
        );
        assert_eq!(refused.payload["handoff"]["status"], json!("refused"));
        assert_eq!(refused.payload["handoff"]["protocol_only"], json!(2));
        assert_eq!(
            refused.payload["handoff"]["problem"]["message"],
            json!("nope")
        );
    }

    #[test]
    fn contains_ci_matches_lowercase_contains() {
        for (hay, needle) in [
            ("Hello World", "hello"),
            ("Hello World", "world"),
            ("Hello", "hello!"),
            ("héllo", "héllo"),
            ("HÉLLO", "héllo"),
            ("abc", ""),
            ("", "a"),
        ] {
            assert_eq!(
                contains_ci(hay, needle),
                hay.to_lowercase().contains(needle),
                "{hay:?} {needle:?}"
            );
        }
    }

    #[test]
    fn history_json_matches_history_bytes() {
        // The streamed form must be byte-identical to serializing history(),
        // including the interrupt "cut" mark on the previous assistant entry,
        // string escapes, and number formatting.
        let root = std::env::temp_dir().join(format!("freehand-histjson-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let log = root.join("log");
        std::fs::create_dir_all(&log).unwrap();
        let lines = [
            json!({"kind": "user", "text": "héllo \"q\" \\ \n\t\u{1}", "ts": 1.50}),
            json!({"kind": "assistant", "text": "part\u{1}ial", "ts": 2}),
            json!({"kind": "interrupt", "ts": 3.25}),
            json!({"kind": "assistant", "text": "whole", "ts": 4}),
            json!({"kind": "turn_end", "status": "replied", "summary": "s", "ts": 5}),
        ];
        std::fs::write(
            log.join("journal.jsonl"),
            lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let mut streamed = Vec::new();
        history_json(&root, &mut streamed);
        assert_eq!(streamed, serde_json::to_vec(&history(&root)).unwrap());
        assert!(String::from_utf8(streamed)
            .unwrap()
            .contains("\"cut\":true"));
        // An empty journal streams an empty array.
        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let mut streamed = Vec::new();
        history_json(&empty, &mut streamed);
        assert_eq!(streamed, b"[]");
        let _ = std::fs::remove_dir_all(&root);
    }

    struct SavedEnvVar {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl SavedEnvVar {
        fn cleared(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }

        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for SavedEnvVar {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    struct Fixture {
        root: PathBuf,
        home: PathBuf,
        project: PathBuf,
        server: Arc<Server>,
        // Declared before `_guard` so these restore while the test environment lock is held.
        _env_guards: Vec<SavedEnvVar>,
        _guard: session::TestEnvGuard,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.shutdown();
            self.server.close();
        }
    }

    fn fixture(tag: &str) -> Fixture {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "freehand-server-test-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let project = root.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let guard = session::test_env_guard(&home);
        let env_guards = vec![
            SavedEnvVar::cleared("FREEHAND_WEB_TOKEN"),
            SavedEnvVar::cleared("FREEHAND_PUBLIC_ORIGIN"),
        ];
        let server = make_server(&project, 0).unwrap();
        {
            let server = Arc::clone(&server);
            std::thread::spawn(move || server.serve_forever());
        }
        Fixture {
            root,
            home,
            project,
            server,
            _env_guards: env_guards,
            _guard: guard,
        }
    }

    impl Fixture {
        fn token(&self) -> String {
            self.server.hub().token().to_string()
        }

        fn request(
            &self,
            method: &str,
            path: &str,
            headers: &[(&str, &str)],
            body: Option<&str>,
        ) -> (u16, Vec<(String, String)>, Vec<u8>) {
            let mut stream = TcpStream::connect(("127.0.0.1", self.server.port())).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut head = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n",
                self.server.port()
            );
            for (name, value) in headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            if let Some(body) = body {
                head.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            head.push_str("\r\n");
            stream.write_all(head.as_bytes()).unwrap();
            if let Some(body) = body {
                stream.write_all(body.as_bytes()).unwrap();
            }
            let mut raw = Vec::new();
            let _ = stream.read_to_end(&mut raw);
            let split = raw
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .unwrap_or(raw.len());
            let head = String::from_utf8_lossy(&raw[..split]).into_owned();
            let mut lines = head.lines();
            let status: u16 = lines
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            let headers = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.trim().to_lowercase(), value.trim().to_string()))
                .collect();
            let body = raw[split + 4.min(raw.len() - split)..].to_vec();
            (status, headers, body)
        }

        fn get(&self, path: &str) -> (u16, Value) {
            let auth = format!("Bearer {}", self.token());
            let (status, _, body) = self.request("GET", path, &[("Authorization", &auth)], None);
            (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
        }

        fn post(&self, path: &str, data: Value) -> (u16, Value) {
            let auth = format!("Bearer {}", self.token());
            let (status, _, body) = self.request(
                "POST",
                path,
                &[
                    ("Authorization", &auth),
                    ("Content-Type", "application/json"),
                ],
                Some(&data.to_string()),
            );
            (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
        }

        fn trust_project(&self) {
            session::set_trust(&self.project, true).unwrap();
        }

        fn create_session(&self) -> String {
            self.trust_project();
            let (status, body) = self.post(
                "/api/sessions",
                json!({"cwd": self.project.to_string_lossy()}),
            );
            assert_eq!(status, 200, "{body}");
            body["id"].as_str().unwrap().to_string()
        }

        fn seed_jobs(&self, sid: &str, revision: u64, jobs: Value) {
            if let Some(controller) = self
                .server
                .hub()
                .controllers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(sid)
            {
                controller.set_closed();
            }
            let dir = self.home.join("sessions").join(sid).join(".state");
            std::fs::create_dir_all(&dir).unwrap();
            session::_atomic_write_json(
                &dir.join("jobs.json"),
                &json!({"revision": revision, "items": jobs}),
            )
            .unwrap();
        }

        fn wait_idle(&self, sid: &str) {
            for _ in 0..200 {
                let (_, body) = self.get(&format!("/api/sessions/{sid}"));
                if body["state"]["busy"] == json!(false) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("session {sid} never went idle");
        }
    }

    fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn static_page_assets_and_theme() {
        let fx = fixture("static");
        let (status, headers, body) = fx.request("GET", "/", &[], None);
        assert_eq!(status, 200);
        let page = String::from_utf8_lossy(&body);
        assert!(page.contains("<title>Freehand</title>"), "{page:.200}");
        assert!(
            page.contains("data-theme=\"dark\""),
            "default theme injected"
        );
        assert!(header(&headers, "content-security-policy")
            .is_some_and(|csp| csp.contains("frame-ancestors 'none'")));
        // Every embedded asset is served; the LICENSE file is not a route.
        for name in WebAssets::iter() {
            let route = if name.as_ref() == "index.html" {
                "/".to_string()
            } else {
                format!("/{name}")
            };
            let (status, _, _) = fx.request("GET", &route, &[], None);
            if name.ends_with(".LICENSE") {
                assert_eq!(status, 403, "{route} needs the token (not static)");
            } else {
                assert_eq!(status, 200, "{route}");
            }
        }
        // A wrong token on the page link is refused; the right one opens it.
        let (status, _, _) = fx.request("GET", "/?token=wrong", &[], None);
        assert_eq!(status, 403);
        let (status, _, _) = fx.request("GET", &format!("/?token={}", fx.token()), &[], None);
        assert_eq!(status, 200);
        // The chosen theme is injected; "system" leaves the page alone.
        session::save_setting("web_theme", json!("light")).unwrap();
        let (_, _, body) = fx.request("GET", "/", &[], None);
        assert!(String::from_utf8_lossy(&body).contains("data-theme=\"light\""));
        session::save_setting("web_theme", json!("system")).unwrap();
        let (_, _, body) = fx.request("GET", "/", &[], None);
        assert!(!String::from_utf8_lossy(&body).contains("data-theme="));
    }

    #[test]
    fn auth_host_origin_and_content_type() {
        let fx = fixture("auth");
        // No token.
        let (status, _, body) = fx.request("GET", "/api/ping", &[], None);
        assert_eq!(status, 403);
        assert!(String::from_utf8_lossy(&body).contains("carries no sign-in"));
        // Wrong token.
        let (status, _, _) = fx.request(
            "GET",
            "/api/ping",
            &[("Authorization", "Bearer nope")],
            None,
        );
        assert_eq!(status, 403);
        // Right token.
        let (status, body) = fx.get("/api/ping");
        assert_eq!(status, 200);
        assert_eq!(body["version"], json!(VERSION));
        assert_eq!(body["busy"], json!(false));
        // A foreign Host is refused before anything, static files included.
        let mut stream = TcpStream::connect(("127.0.0.1", fx.server.port())).unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 403"), "{raw:.120}");
        assert!(raw.contains("Not this server's host."));
        // A foreign Origin is refused even with the token.
        let auth = format!("Bearer {}", fx.token());
        let (status, _, _) = fx.request(
            "GET",
            "/api/ping",
            &[("Authorization", &auth), ("Origin", "http://evil.example")],
            None,
        );
        assert_eq!(status, 403);
        // POST without JSON content type: 403 forbidden, body unread.
        let (status, _, body) = fx.request(
            "POST",
            "/api/trust",
            &[("Authorization", &auth), ("Content-Type", "text/plain")],
            Some("{}"),
        );
        assert_eq!(status, 403);
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], json!("forbidden"));
        // The jobs stop route keeps the token, JSON and Origin boundary.
        let (status, _, body) = fx.request(
            "POST",
            "/api/sessions/no-session/jobs/job-id/stop",
            &[
                ("Authorization", &auth),
                ("Origin", "http://evil.example"),
                ("Content-Type", "application/json"),
            ],
            Some("{}"),
        );
        assert_eq!(status, 403);
        assert!(String::from_utf8_lossy(&body).contains("forbidden"));
        let (status, _) = fx.post("/api/sessions/no-session/jobs/job-id/stop", json!({}));
        assert_eq!(status, 404);
        // Model icons are public but still behind Host.
        let (status, headers, _) = fx.request("GET", "/api/model-icons/openai.svg", &[], None);
        if status == 200 {
            assert_eq!(header(&headers, "cache-control"), Some("max-age=604800"));
        }
        let (status, _, _) = fx.request("GET", "/api/model-icons/no-such-model-xyz.svg", &[], None);
        assert_eq!(status, 404);
        // Two servers do not share a token.
        let other = make_server(&fx.project, 0).unwrap();
        assert_ne!(other.hub().token(), fx.token());
        other.close();
    }

    #[test]
    fn fixed_token_and_public_origin_for_container_deployment() {
        // The fixture holds the env lock, so setting these cannot race other tests.
        let fx = fixture("container");
        let _fixed_token = SavedEnvVar::set("FREEHAND_WEB_TOKEN", "fixed-test-token");
        let _fixed_origin = SavedEnvVar::set(
            "FREEHAND_PUBLIC_ORIGIN",
            "https://freehand-rs.example.test/",
        );
        let server = make_server_on(&fx.project, "0.0.0.0", 0).unwrap();
        assert_eq!(server.hub().token(), "fixed-test-token");
        {
            let server = Arc::clone(&server);
            std::thread::spawn(move || server.serve_forever());
        }
        let raw = |head: &str| -> String {
            let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            stream.write_all(head.as_bytes()).unwrap();
            let mut text = String::new();
            let _ = stream.read_to_string(&mut text);
            text
        };
        // Public Host + Origin + fixed token: allowed (trailing slash on the
        // env origin is stripped, as in the fork).
        let reply = raw(
            "GET /api/ping HTTP/1.1\r\nHost: freehand-rs.example.test\r\n\
             Origin: https://freehand-rs.example.test\r\n\
             Authorization: Bearer fixed-test-token\r\nConnection: close\r\n\r\n",
        );
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply:.160}");
        // Wrong token behind the public host: still refused.
        let reply = raw(
            "GET /api/ping HTTP/1.1\r\nHost: freehand-rs.example.test\r\n\
             Authorization: Bearer wrong\r\nConnection: close\r\n\r\n",
        );
        assert!(reply.starts_with("HTTP/1.1 403"), "{reply:.160}");
        // Without the env, behavior is upstream's: random token, public host refused.
        drop(_fixed_origin);
        drop(_fixed_token);
        let plain = make_server(&fx.project, 0).unwrap();
        assert_ne!(plain.hub().token(), "fixed-test-token");
        assert!(!plain.hub().token().is_empty());
        plain.close();
        let reply =
            raw("GET / HTTP/1.1\r\nHost: freehand-rs.example.test\r\nConnection: close\r\n\r\n");
        assert!(reply.starts_with("HTTP/1.1 403"), "{reply:.160}");
        server.shutdown();
        server.close();
    }

    #[test]
    fn job_stop_is_session_scoped_and_requires_bearer_auth_not_asset_ticket() {
        let fx = fixture("job-stop-auth");
        let session_a = fx.create_session();
        let session_b = fx.create_session();
        fx.seed_jobs(
            &session_a,
            41,
            json!([{
                "job_id":"job-a","session_id":session_a,"kind":"controlled_command",
                "label":"A job","state":"completed","started_at":1.0,"ended_at":2.0,
                "stop_capability":false,"revision":41
            }]),
        );
        fx.seed_jobs(
            &session_b,
            73,
            json!([{
                "job_id":"job-b","session_id":session_b,"kind":"controlled_command",
                "label":"B job","state":"completed","started_at":3.0,"ended_at":4.0,
                "stop_capability":false,"revision":73
            }]),
        );

        let (_, before_a) = fx.get(&format!("/api/sessions/{session_a}/state"));
        assert_eq!(before_a["state"]["jobs"]["revision"], 41);
        assert_eq!(before_a["state"]["jobs"]["items"][0]["job_id"], "job-a");
        assert_eq!(before_a["state"]["jobs"]["items"][0]["state"], "completed");

        let (status, body) = fx.post(
            &format!("/api/sessions/{session_b}/jobs/job-a/stop"),
            json!({}),
        );
        assert_eq!(status, 404, "cross-session job id must not resolve: {body}");
        let (_, after_a) = fx.get(&format!("/api/sessions/{session_a}/state"));
        assert_eq!(after_a["state"]["jobs"], before_a["state"]["jobs"]);

        let stop_b = format!("/api/sessions/{session_b}/jobs/job-b/stop");
        for headers in [
            vec![("Content-Type", "application/json")],
            vec![
                ("Authorization", "Bearer wrong"),
                ("Content-Type", "application/json"),
            ],
        ] {
            let (status, _, body) = fx.request("POST", &stop_b, &headers, Some("{}"));
            assert_eq!(
                status,
                403,
                "unauthorized stop unexpectedly passed: {}",
                String::from_utf8_lossy(&body)
            );
        }

        let (status, ticket_body) =
            fx.get(&format!("/api/ticket?scope=/api/sessions/{session_b}/"));
        assert_eq!(status, 200, "{ticket_body}");
        let ticket = ticket_body["ticket"].as_str().unwrap();
        let (status, _, body) = fx.request(
            "POST",
            &format!("{stop_b}?ticket={ticket}"),
            &[("Content-Type", "application/json")],
            Some("{}"),
        );
        assert_eq!(
            status,
            403,
            "session asset ticket authorized a mutating stop: {}",
            String::from_utf8_lossy(&body)
        );

        let (_, after_b) = fx.get(&format!("/api/sessions/{session_b}/state"));
        assert_eq!(after_b["state"]["jobs"]["revision"], 73);
        assert_eq!(after_b["state"]["jobs"]["items"][0]["state"], "completed");
    }

    #[test]
    fn tickets_are_path_scoped_and_renewed() {
        let fx = fixture("ticket");
        let sid = fx.create_session();
        let (status, body) = fx.get(&format!("/api/ticket?scope=/api/sessions/{sid}/"));
        assert_eq!(status, 200, "{body}");
        let ticket = body["ticket"].as_str().unwrap().to_string();
        assert_eq!(body["expires_in"], json!(1800.0));
        // Held ticket is renewed, not replaced.
        let (_, body) = fx.get(&format!(
            "/api/ticket?scope=/api/sessions/{sid}/&held={ticket}"
        ));
        assert_eq!(body["ticket"], json!(ticket));
        // The ticket opens its routes without the token...
        let (status, _, _) = fx.request(
            "GET",
            &format!("/api/sessions/{sid}/images/0001.png?ticket={ticket}"),
            &[],
            None,
        );
        assert_eq!(status, 404, "allowed through, image missing");
        // ...but not the session itself or another scope.
        let (status, _, _) = fx.request(
            "GET",
            &format!("/api/sessions/{sid}?ticket={ticket}"),
            &[],
            None,
        );
        assert_eq!(status, 403);
        let (status, _, _) = fx.request(
            "GET",
            &format!("/api/workbench/bootstrap.js?ticket={ticket}"),
            &[],
            None,
        );
        assert_eq!(status, 403);
        // A scope that cannot receive a ticket.
        let (status, body) = fx.get("/api/ticket?scope=/api/state");
        assert_eq!(status, 400);
        assert_eq!(body["error"], json!("That scope cannot receive a ticket."));
        // The bootstrap ticket opens only the bootstrap script.
        let (_, body) = fx.get("/api/ticket?scope=/api/workbench/bootstrap.js");
        let ticket = body["ticket"].as_str().unwrap().to_string();
        let (status, _, body) = fx.request(
            "GET",
            &format!("/api/workbench/bootstrap.js?ticket={ticket}"),
            &[],
            None,
        );
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).starts_with("window.freehandSavedState="));
    }

    #[test]
    fn session_history_recent_sent_and_cursor_errors() {
        let fx = fixture("history-pages");
        let sid = fx.create_session();
        let dir = fx.home.join("sessions").join(&sid);
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let mut journal = String::new();
        for i in 0..40 {
            journal.push_str(&format!(
                "{{\"kind\":\"user\",\"ts\":{i},\"text\":\"Question {i}\"}}\n{{\"kind\":\"assistant\",\"text\":\"Answer {i}\"}}\n"
            ));
        }
        std::fs::write(dir.join("log").join("journal.jsonl"), journal).unwrap();
        let url = format!("/api/sessions/{sid}?history=recent");
        let (status, page) = fx.get(&url);
        assert_eq!(status, 200, "{page}");
        assert!(page["state"].is_object());
        assert!(page["asset_ticket"].is_string());
        let shown = page["history"].as_array().unwrap();
        assert!(!shown.is_empty() && shown.len() < 80);
        assert_eq!(
            page["previews"].as_array().unwrap().len() as i64,
            shown[0]["n"].as_i64().unwrap()
        );
        let older = page["older"].as_str().unwrap().to_string();
        // An older page is just the page; sent needs (and uses) the cursor.
        let (status, older_page) = fx.get(&format!("{url}&before={older}"));
        assert_eq!(status, 200, "{older_page}");
        assert!(older_page.get("state").is_none());
        let (status, sent) = fx.get(&format!("/api/sessions/{sid}?history=sent&before={older}"));
        assert_eq!(status, 200, "{sent}");
        assert!(sent["sent"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| { t.as_str().is_some_and(|t| t.starts_with("Question ")) }));
        assert_eq!(sent["older"], older_page["older"]);
        let (status, body) = fx.get(&format!("/api/sessions/{sid}?history=sent"));
        assert_eq!(status, 400);
        assert_eq!(body["error"], "Invalid history cursor.");
        let (status, _) = fx.get(&format!("{url}&before=invalid"));
        assert_eq!(status, 400);
        // A cursor the journal no longer backs is a 409, not a wrong page.
        let (status, body) = fx.get(&format!("{url}&before=39:0"));
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], "history_changed");
        assert_eq!(
            body["error"],
            "Conversation changed. Reopen it to see earlier messages."
        );
        // The unpaged form still streams the whole history.
        let (status, full) = fx.get(&format!("/api/sessions/{sid}"));
        assert_eq!(status, 200);
        assert_eq!(full["history"].as_array().unwrap().len(), 80);
    }

    #[test]
    fn stage3_http_snapshots_and_sse_replay_carry_optional_usage() {
        use std::io::Write;
        let fx = fixture("stage3-http");
        let sid = fx.create_session();
        let controller = fx.server.hub().controller(&sid).unwrap();
        let dir = controller.dir().to_path_buf();
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("log/journal.jsonl"))
            .unwrap();
        let context_snapshot = json!({"tokens":150,"window":100,"sampled_at":1700000000000_i64,
            "source":"provider_report","precision":"exact","stale":false});
        let summary = json!({"turn_id":"http-t1","duration_ms":1200,"usage_complete":true,
            "usage":{"fresh_input":10,"output":5,"cache_read":2,"cache_write":1},
            "context_snapshot":context_snapshot});
        for record in [
            json!({"kind":"user","text":"hi","turn_id":"http-t1"}),
            json!({"kind":"assistant","text":"hi back"}),
            json!({"kind":"turn_summary","turn_summary":summary}),
        ] {
            writeln!(file, "{record}").unwrap();
        }
        drop(file);
        for query in ["", "?history=recent"] {
            let (status, body) = fx.get(&format!("/api/sessions/{sid}{query}"));
            assert_eq!(status, 200);
            assert_eq!(
                body["session_elapsed"],
                json!({"duration_ms":1200,"complete":true})
            );
            assert!(body["history"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["turn_summary"] == summary));
        }
        controller.emit(obj(json!({"type":"turn_end","status":"replied",
            "turn_summary":summary,"session_elapsed":{"duration_ms":1200,"complete":true}})));
        let text = read_events(
            &fx,
            &format!("/api/sessions/{sid}/events?after=0"),
            "\"turn_summary\"",
        );
        assert!(text.contains("\"turn_summary\""));
        assert!(text.contains("\"session_elapsed\""));
        assert!(text.contains("\"context_snapshot\""));
    }

    #[test]
    fn judge_decisions_reach_sse_and_expired_cursor_snapshots() {
        use std::io::Write;
        let fx = fixture("judge-http");
        let sid = fx.create_session();
        let ctl = fx.server.hub().controller(&sid).unwrap();
        let log = ctl.dir().join("log");
        std::fs::create_dir_all(&log).unwrap();
        let decision = json!({"kind":"judge_decision", "judge_id":"j1", "turn_id":"t1",
            "decision":"completion", "backend":"jev:model", "mode":"shadow", "applied":false,
            "probability":{"done":0.93}, "verdict":{"done":"yes"}});
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log.join("journal.jsonl"))
            .unwrap();
        writeln!(
            file,
            "{}",
            json!({"kind":"user", "text":"hello", "turn_id":"t1"})
        )
        .unwrap();
        writeln!(file, "{decision}").unwrap();
        drop(file);
        let mut event = decision.clone();
        event.as_object_mut().unwrap().shift_remove("kind");
        event["type"] = json!("judge_decision");
        ctl.emit(event.as_object().unwrap().clone());
        let live = read_events(
            &fx,
            &format!("/api/sessions/{sid}/events?after=0"),
            "judge_decision",
        );
        assert!(live.contains("\"probability\":{\"done\":0.93}"), "{live}");
        assert!(live.contains("\"mode\":\"shadow\""), "{live}");
        for _ in 0..505 {
            ctl.emit(obj(json!({"type":"block_end"})));
        }
        let resumed = read_events(
            &fx,
            &format!("/api/sessions/{sid}/events?after=0"),
            "snapshot",
        );
        assert!(resumed.contains("\"judge_id\":\"j1\""), "{resumed}");
        assert!(
            resumed.contains("\"verdict\":{\"done\":\"yes\"}"),
            "{resumed}"
        );
    }

    #[test]
    fn opening_a_session_returns_said_and_seq_and_expired_sse_snapshots() {
        // Upstream 4eab151.
        let fx = fixture("opening-said");
        let sid = fx.create_session();
        let controller = fx.server.hub().controller(&sid).unwrap();
        controller.emit(obj(json!({"type": "text", "delta": "Half of "})));
        let (_, recent) = fx.get(&format!("/api/sessions/{sid}?history=recent"));
        let boot = recent["boot"].as_str().unwrap();
        assert!(!boot.is_empty());
        let hello = read_events(
            &fx,
            &format!("/api/sessions/{sid}/events?after=1"),
            "\"type\":\"hello\"",
        );
        assert!(
            hello.contains(&format!("\"boot\":\"{boot}\"")),
            "{hello:.400}"
        );
        for query in ["", "?history=recent"] {
            let (status, body) = fx.get(&format!("/api/sessions/{sid}{query}"));
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["said"], "Half of ");
            assert_eq!(body["seq"], json!(controller.seq()));
        }
        // Push the replay window past the buffer, then reconnect from 0:
        // the hello carries a snapshot instead of the missed events.
        for _ in 0..505 {
            controller.emit(obj(json!({"type": "block_end"})));
        }
        controller.emit(obj(json!({"type": "text", "delta": "a reply"})));
        let text = read_events(
            &fx,
            &format!("/api/sessions/{sid}/events?after=0"),
            "\"snapshot\"",
        );
        assert!(text.contains("\"type\":\"hello\""), "{text:.400}");
        assert!(text.contains("\"resumed\":false"), "{text:.400}");
        assert!(text.contains("\"said\":\"Half of a reply\""), "{text:.600}");
        assert!(
            text.contains(&format!("\"seq\":{}", controller.seq())),
            "{text:.600}"
        );
    }

    #[test]
    fn sidebar_pages_filters_and_validates_kind() {
        let fx = fixture("sidebar");
        let seed = |id: &str, title: &str, project: Option<&Path>, extra: Value| {
            let dir = fx.home.join("sessions").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let mut info = json!({
                "id": id,
                "cwd": project.map_or(fx.home.clone(), Path::to_path_buf).to_string_lossy(),
                "project": project.map(|p| p.to_string_lossy().into_owned()),
                "interactive": true,
                "title": title,
            });
            if let (Value::Object(info), Value::Object(extra)) = (&mut info, extra) {
                info.extend(extra);
            }
            std::fs::write(dir.join("session.json"), info.to_string()).unwrap();
            std::fs::write(
                dir.join("messages.json"),
                json!([{"text": title, "time": 1}]).to_string(),
            )
            .unwrap();
        };
        for i in 0..65 {
            seed(&format!("chat-{i}"), &format!("Chat {i}"), None, json!({}));
        }
        seed("pinned", "Straße notes", None, json!({"pinned": true}));
        seed("archived", "Chat archived", None, json!({"archived": true}));
        seed("in-project", "Project chat", Some(&fx.project), json!({}));

        // First page: pinned first, archived and project sessions left out.
        let (status, body) = fx.get("/api/sidebar?kind=conversations");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["total"], 66);
        assert_eq!(body["matches"], 66);
        assert_eq!(body["rows"].as_array().unwrap().len(), MAX_LISTED);
        assert_eq!(body["rows"][0]["id"], "pinned");
        // Offset and pages slice the filtered list.
        let (_, body) = fx.get("/api/sidebar?kind=conversations&offset=60&pages=2");
        assert_eq!(body["rows"].as_array().unwrap().len(), 6);
        let (_, body) = fx.get("/api/sidebar?kind=conversations&offset=nope&pages=0");
        assert_eq!(body["rows"].as_array().unwrap().len(), MAX_LISTED);
        // Search filters before slicing, casefolded (ß matches ss).
        let (_, body) = fx.get("/api/sidebar?kind=conversations&q=STRASSE");
        assert_eq!(body["matches"], 1);
        assert_eq!(body["rows"][0]["title"], "Straße notes");
        let (_, body) = fx.get("/api/sidebar?kind=conversations&q=chat%206");
        assert_eq!(body["matches"], 6); // Chat 6, 60..64
                                        // A project's sessions, and the projects list itself.
        let path = percent_quote(&fx.project.to_string_lossy());
        let (status, body) = fx.get(&format!("/api/sidebar?kind=sessions&path={path}"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["total"], 1);
        assert_eq!(body["rows"][0]["id"], "in-project");
        let (status, body) = fx.get("/api/sidebar?kind=projects");
        assert_eq!(status, 200, "{body}");
        let row = body["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["path"] == json!(fx.project.to_string_lossy()))
            .expect("project listed");
        assert_eq!(row["count"], 1);
        assert_eq!(row["missing"], false);
        assert!(row.get("sessions").is_none(), "row shape only: {row}");
        // No list chosen, or sessions without a project: refused.
        for url in [
            "/api/sidebar",
            "/api/sidebar?kind=everything",
            "/api/sidebar?kind=sessions",
        ] {
            let (status, body) = fx.get(url);
            assert_eq!(status, 400, "{url} {body}");
            assert_eq!(body["error"], "Choose a sidebar list.");
        }
    }

    #[test]
    fn state_overview_projects_and_search() {
        let fx = fixture("state");
        // Creating in an untrusted folder asks first.
        let (status, body) = fx.post(
            "/api/sessions",
            json!({"cwd": fx.project.to_string_lossy()}),
        );
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], json!("needs_trust"));
        let sid = fx.create_session();
        let (status, body) = fx.get(&format!(
            "/api/state?cwd={}",
            percent_quote(&fx.project.to_string_lossy())
        ));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["version"], json!(VERSION));
        assert_eq!(body["message_modes"], json!(["steer", "queue"]));
        assert_eq!(body["trust"], json!(true));
        let projects = body["projects"].as_array().unwrap();
        assert!(projects
            .iter()
            .any(|p| { p["path"] == json!(fx.project.to_string_lossy()) }));
        // The state alone, for a page whose stream missed the turn's end:
        // busy and the newest seq, without the history.
        let (status, body) = fx.get(&format!("/api/sessions/{sid}/state"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["state"]["id"], json!(sid));
        assert_eq!(body["state"]["busy"], json!(false));
        assert!(body["seq"].is_i64(), "{body}");
        assert!(body.get("history").is_none(), "{body}");
        // Title, pin, archive, search.
        let (status, body) = fx.post(
            &format!("/api/sessions/{sid}/title"),
            json!({"title": "  Hello   world  "}),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["state"]["title"], json!("Hello world"));
        let (_, body) = fx.post(
            &format!("/api/sessions/{sid}/flag"),
            json!({"name": "pinned", "on": true}),
        );
        assert_eq!(body["state"]["pinned"], json!(true));
        // A session with a message in it is what search lists.
        std::fs::write(
            fx.home.join("sessions").join(&sid).join("messages.json"),
            json!([{"text": "hello there", "time": 1.0}]).to_string(),
        )
        .unwrap();
        let (_, body) = fx.get("/api/search?q=hello");
        assert_eq!(body["hits"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["hits"][0]["id"], json!(sid));
        let (_, body) = fx.post(
            &format!("/api/sessions/{sid}/flag"),
            json!({"name": "archived", "on": true}),
        );
        assert_eq!(body["state"]["archived"], json!(true));
        assert_eq!(body["state"]["pinned"], json!(false), "archiving unpins");
        let (_, body) = fx.get(&format!(
            "/api/archived?path={}",
            percent_quote(&fx.project.to_string_lossy())
        ));
        assert_eq!(body["hits"].as_array().unwrap().len(), 1);
        // Files for an @ mention and the slash-command menu.
        std::fs::write(fx.project.join("notes.md"), "hi").unwrap();
        let (_, body) = fx.get(&format!(
            "/api/files?q=notes&cwd={}",
            percent_quote(&fx.project.to_string_lossy())
        ));
        assert_eq!(body["files"], json!(["notes.md"]));
        let (_, body) = fx.get(&format!("/api/commands?session={sid}"));
        assert!(body["commands"].is_array());
        // Settings round trip through the whitelist.
        let (status, body) = fx.post(
            "/api/settings",
            json!({"key": "web_theme", "value": "light"}),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["values"]["web_theme"], json!("light"));
        let (status, _) = fx.post(
            "/api/settings",
            json!({"key": "web_theme", "value": "purple"}),
        );
        assert_eq!(status, 400);
        let (status, body) = fx.post(
            "/api/settings",
            json!({"key": "web_theme", "value": Value::Null}),
        );
        assert_eq!(status, 200);
        assert_eq!(body["values"]["web_theme"], Value::Null);
    }

    #[test]
    fn settings_save_key() {
        let fx = fixture("settings");
        let (status, body) = fx.get("/api/settings");
        assert_eq!(status, 200, "{body}");
        assert!(body["credentials"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| row["id"] == json!("chatgpt"))
                && rows.iter().any(|row| row["id"] == json!("copilot"))
        }));
        // Saving a key does not echo it back.
        let (status, body) = fx.post(
            "/api/login",
            json!({"service": "anthropic", "key": "sk-ant-test-secret"}),
        );
        assert_eq!(status, 200, "{body}");
        assert!(!body.to_string().contains("sk-ant-test-secret"));
        let row = body["credentials"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!("anthropic"))
            .unwrap()
            .clone();
        assert_eq!(row["present"], json!(true));
        assert_eq!(row["source"], json!("saved"));
        // The only credential becomes the default for new sessions.
        assert_eq!(body["current"], json!("anthropic"));
    }

    #[test]
    fn settings_subagent_round_trip() {
        let fx = fixture("subagents");
        // A configured connection's models are offered for the subagent model picker.
        session::save_setting(
            "connections",
            json!({"c1": {"name": "mine", "models": ["model-a", "model-b"],
                          "config": {"provider": "openai-chat", "model": "model-a"}}}),
        )
        .unwrap();
        session::save_setting("active_connection", json!("c1")).unwrap();
        let (status, body) = fx.get("/api/settings");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["values"]["subagents_enabled"], Value::Null);
        assert_eq!(body["values"]["subagent_max_total"], Value::Null);
        assert_eq!(body["values"]["subagent_model"], Value::Null);
        let offered: Vec<&str> = body["subagent_models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            offered.contains(&"model-a") && offered.contains(&"model-b"),
            "{offered:?}"
        );

        for (key, value) in [
            ("subagents_enabled", json!(false)),
            ("subagent_max_total", json!(8)),
            ("subagent_max_concurrent", json!(4)),
            ("subagent_model", json!("model-b")),
        ] {
            let (status, body) = fx.post("/api/settings", json!({"key": key, "value": value}));
            assert_eq!(status, 200, "{key}: {body}");
            assert_eq!(body["values"][key], value, "{key}");
        }
        // The saved values reach a new session's config.
        let cfg = session::new_config(&fx.project, true, None).unwrap();
        assert_eq!(cfg["subagents_enabled"], json!(false));
        assert_eq!(cfg["subagent_max_total"], json!(8));
        assert_eq!(cfg["subagent_max_concurrent"], json!(4));
        assert_eq!(cfg["subagent_model"], json!("model-b"));

        // Out-of-shape values are refused; null goes back to the default.
        for (key, value) in [
            ("subagents_enabled", json!("yes")),
            ("subagent_max_total", json!(-1)),
            ("subagent_max_total", json!(1025)),
            ("subagent_max_concurrent", json!(0)),
            ("subagent_model", json!("")),
            ("subagent_model", json!(7)),
        ] {
            let (status, _) = fx.post("/api/settings", json!({"key": key, "value": value}));
            assert_eq!(status, 400, "{key}={value}");
        }
        let (status, body) = fx.post(
            "/api/settings",
            json!({"key": "subagent_model", "value": Value::Null}),
        );
        assert_eq!(status, 200);
        assert_eq!(body["values"]["subagent_model"], Value::Null);
    }

    #[test]
    fn mcp_add_tools_remove() {
        let fx = fixture("mcp");
        // A tiny stdio MCP server in Python, as the original's tests use.
        let script = fx.root.join("fake_mcp.py");
        std::fs::write(
            &script,
            "import json, sys\n\
             for line in sys.stdin:\n\
             \x20   msg = json.loads(line)\n\
             \x20   if msg.get('method') == 'initialize':\n\
             \x20       result = {'protocolVersion': '2024-11-05', 'capabilities': {},\n\
             \x20                 'serverInfo': {'name': 'fake', 'version': '1'}}\n\
             \x20   elif msg.get('method') == 'tools/list':\n\
             \x20       result = {'tools': [{'name': 'echo', 'description': ' Echo things ',\n\
             \x20                            'inputSchema': {'type': 'object'}}]}\n\
             \x20   else:\n\
             \x20       continue\n\
             \x20   print(json.dumps({'jsonrpc': '2.0', 'id': msg['id'], 'result': result}), flush=True)\n",
        )
        .unwrap();
        let (status, body) = fx.post(
            "/api/mcp",
            json!({
                "name": "fake",
                "command_line": format!("python3 {}", script.display()),
                "pairs_line": "",
            }),
        );
        assert_eq!(status, 200, "{body}");
        assert!(body["mcp"]
            .as_array()
            .is_some_and(|servers| { servers.iter().any(|s| s["name"] == json!("fake")) }));
        let (status, body) = fx.get("/api/mcp/fake/tools");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["tools"][0]["name"], json!("echo"));
        assert_eq!(body["tools"][0]["description"], json!("Echo things"));
        let (status, _) = fx.get("/api/mcp/missing/tools");
        assert_eq!(status, 404);
        let (status, body) = fx.post("/api/mcp", json!({"name": "fake", "remove": true}));
        assert_eq!(status, 200, "{body}");
        assert!(body["mcp"]
            .as_array()
            .is_some_and(|servers| servers.is_empty()));
        let (status, _) = fx.post(
            "/api/mcp",
            json!({"name": "bad name!", "command_line": "true"}),
        );
        assert_eq!(status, 400);
    }

    /// A fake Responses provider: each request pops the next scripted output items.
    struct FakeResponses {
        url: String,
        requests: Arc<Mutex<Vec<Value>>>,
    }

    fn say(text: &str) -> Value {
        json!({"type": "message", "id": "msg1", "role": "assistant",
               "status": "completed",
               "content": [{"type": "output_text", "text": text}]})
    }

    fn call(name: &str, k: i64, args: Value) -> Value {
        json!({"type": "function_call", "id": format!("fc_{name}_{k}"),
               "call_id": format!("call_{name}_{k}"), "name": name,
               "arguments": args.to_string()})
    }

    impl FakeResponses {
        fn new(script: Vec<Vec<Value>>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
            let script = Arc::new(Mutex::new(VecDeque::from(script)));
            let thread_requests = Arc::clone(&requests);
            std::thread::spawn(move || {
                let requests = thread_requests;
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    let requests = Arc::clone(&requests);
                    let script = Arc::clone(&script);
                    std::thread::spawn(move || {
                        let mut stream = stream;
                        let Ok(read_half) = stream.try_clone() else {
                            return;
                        };
                        let mut reader = BufReader::new(read_half);
                        let mut length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                            if let Some((name, value)) = line.split_once(':') {
                                if name.trim().eq_ignore_ascii_case("content-length") {
                                    length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        let mut body = vec![0u8; length];
                        let _ = reader.read_exact(&mut body);
                        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let k = {
                            let mut requests = requests.lock().unwrap();
                            requests.push(request);
                            requests.len() - 1
                        };
                        let output = script
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or_else(|| vec![say("script exhausted")]);
                        let mut items = vec![json!({
                            "type": "reasoning", "id": format!("rs{k}"),
                            "summary": [], "encrypted_content": format!("enc{k}"),
                        })];
                        items.extend(output);
                        let resp = json!({
                            "id": format!("resp{k}"), "status": "completed",
                            "model": "fake", "output": items,
                            "usage": {"input_tokens": 1000 + k,
                                      "input_tokens_details": {"cached_tokens": 900},
                                      "output_tokens": 50,
                                      "output_tokens_details": {"reasoning_tokens": 20}},
                        });
                        let mut events = vec![json!({
                            "type": "response.created",
                            "response": {"id": resp["id"], "status": "in_progress",
                                         "output": []},
                        })];
                        for (i, item) in items.iter().enumerate() {
                            let mut added = item.clone();
                            added["status"] = json!("in_progress");
                            events.push(json!({
                                "type": "response.output_item.added",
                                "output_index": i, "item": added,
                            }));
                            if item["type"] == json!("message") {
                                for part in item["content"].as_array().unwrap() {
                                    events.push(json!({
                                        "type": "response.output_text.delta",
                                        "output_index": i,
                                        "delta": part["text"],
                                    }));
                                }
                            }
                            events.push(json!({
                                "type": "response.output_item.done",
                                "output_index": i, "item": item,
                            }));
                        }
                        let mut completed = resp.clone();
                        completed["output"] = json!([]);
                        events.push(json!({
                            "type": "response.completed", "response": completed,
                        }));
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                        );
                        for event in events {
                            let _ = stream.write_all(
                                format!(
                                    "event: {}\ndata: {event}\n\n",
                                    event["type"].as_str().unwrap_or_default()
                                )
                                .as_bytes(),
                            );
                        }
                        let _ = stream.flush();
                    });
                }
            });
            FakeResponses {
                url: format!("http://127.0.0.1:{port}"),
                requests,
            }
        }

        fn configure(&self) {
            std::env::set_var("FREEHAND_SERVER_TEST_KEY", "offline-test");
            session::write_settings(
                &json!({
                    "api_base": self.url, "provider": "openai-responses",
                    "api_key_env": "FREEHAND_SERVER_TEST_KEY", "model": "offline",
                    "session_titles": "off", "next_question": false,
                })
                .as_object()
                .unwrap()
                .clone(),
            )
            .unwrap();
        }
    }

    fn read_events(fx: &Fixture, path: &str, needle: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", fx.server.port())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let head = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\n\r\n",
            fx.server.port(),
            fx.token()
        );
        stream.write_all(head.as_bytes()).unwrap();
        let mut text = String::new();
        let mut buffer = [0u8; 4096];
        while !text.contains(needle) {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => text.push_str(&String::from_utf8_lossy(&buffer[..n])),
                Err(_) => break,
            }
        }
        text
    }

    #[test]
    fn a_turn_over_http_and_sse() {
        let fx = fixture("turn");
        let fake = FakeResponses::new(vec![
            vec![call(
                "bash",
                0,
                json!({"command": "echo from-the-tool", "timeout_s": 10}),
            )],
            vec![say("All done.")],
        ]);
        fake.configure();
        let sid = fx.create_session();
        // Listen first, then send: hello, the user message, the tool, the reply, idle.
        let (hello_tx, hello_rx) = std::sync::mpsc::channel::<()>();
        let events = {
            let port = fx.server.port();
            let token = fx.token();
            let sid = sid.clone();
            std::thread::spawn(move || {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let head = format!(
                    "GET /api/sessions/{sid}/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
                     Authorization: Bearer {token}\r\n\r\n"
                );
                stream.write_all(head.as_bytes()).unwrap();
                let mut text = String::new();
                let mut buffer = [0u8; 4096];
                let mut greeted = false;
                while !text.contains("\"type\":\"idle\"") {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            text.push_str(&String::from_utf8_lossy(&buffer[..n]));
                            if !greeted && text.contains("\"type\":\"hello\"") {
                                greeted = true;
                                let _ = hello_tx.send(());
                            }
                        }
                        Err(_) => break,
                    }
                }
                text
            })
        };
        hello_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the event stream says hello");
        let (status, body) = fx.post(
            &format!("/api/sessions/{sid}/message"),
            json!({"text": "run the tool"}),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["result"], json!("started"));
        let text = events.join().unwrap();
        for needle in [
            "\"type\":\"hello\"",
            "\"type\":\"user\"",
            "from-the-tool",
            "All done.",
            "\"type\":\"idle\"",
            "\"state\":",
        ] {
            assert!(text.contains(needle), "missing {needle} in:\n{text}");
        }
        let identity: Value = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["type"] == "turn_identity")
            .expect("the live user is associated with its journal turn");
        fx.wait_idle(&sid);
        let (_, body) = fx.get(&format!("/api/sessions/{sid}"));
        let user = body["history"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["type"] == "user")
            .unwrap();
        assert_eq!(identity["n"], user["n"]);
        assert_eq!(identity["turn_id"], user["turn_id"]);
        assert!(identity["turn_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()));
        assert_eq!(body["state"]["busy"], json!(false));
        assert!(body["history"]
            .as_array()
            .is_some_and(|history| { history.iter().any(|entry| entry["type"] == json!("user")) }));
        assert_eq!(fake.requests.lock().unwrap().len(), 2);
        // Replay from a Last-Event-ID: resumed hello plus the missed events.
        let text = read_events(
            &fx,
            &format!("/api/sessions/{sid}/events?after=0"),
            "\"type\":\"idle\"",
        );
        assert!(text.contains("\"resumed\":true"), "{text:.400}");
        // Context view and export.
        let (status, body) = fx.get(&format!("/api/sessions/{sid}/context"));
        assert_eq!(status, 200, "{body}");
        assert!(body["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()));
        let auth = format!("Bearer {}", fx.token());
        let (status, headers, body) = fx.request(
            "GET",
            &format!("/api/sessions/{sid}/export?format=md"),
            &[("Authorization", &auth)],
            None,
        );
        assert_eq!(status, 200);
        assert!(header(&headers, "content-disposition").is_some_and(|value| value.contains(".md")));
        assert!(String::from_utf8_lossy(&body).contains("run the tool"));
    }

    #[test]
    fn send_without_credentials_is_refused() {
        let fx = fixture("nocreds");
        // No key anywhere: a fresh home, the default provider.
        std::env::remove_var("OPENAI_API_KEY");
        let sid = fx.create_session();
        let (status, body) = fx.post(
            &format!("/api/sessions/{sid}/message"),
            json!({"text": "hello"}),
        );
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], json!("refused"));
    }

    #[test]
    fn shell_config_and_delete() {
        let fx = fixture("shell");
        let fake = FakeResponses::new(vec![vec![say("hi")]]);
        fake.configure();
        let sid = fx.create_session();
        let (status, body) = fx.post(
            &format!("/api/sessions/{sid}/shell"),
            json!({"command": "echo shell-marker", "share": true}),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["type"], json!("shell"));
        assert!(body["output"].as_str().unwrap().contains("shell-marker"));
        assert_eq!(body["shared"], json!(true));
        // Configure: a bad effort is refused with the offered list; a good one sticks.
        let (status, body) = fx.post(
            &format!("/api/sessions/{sid}/config"),
            json!({"key": "reasoning_effort", "value": "ludicrous"}),
        );
        assert_eq!(status, 409, "{body}");
        let (status, body) = fx.post(
            &format!("/api/sessions/{sid}/config"),
            json!({"key": "reasoning_effort", "value": "low"}),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["state"]["reasoning_effort"], json!("low"));
        // Delete moves the session to trash; workbench sees and restores it.
        let (status, _) = fx.post(&format!("/api/sessions/{sid}/delete"), json!({}));
        assert_eq!(status, 200);
        let (status, _) = fx.get(&format!("/api/sessions/{sid}"));
        assert_eq!(status, 404);
        assert!(fx.home.join("trash").join(&sid).is_dir());
        let (status, body) = fx.get("/api/workbench/trash");
        assert_eq!(status, 200, "{body}");
        assert!(body.to_string().contains(&sid), "{body}");
    }

    #[test]
    fn linked_files_preview_download_and_bounds() {
        let fx = fixture("files");
        let sid = fx.create_session();
        std::fs::write(fx.project.join("report.txt"), "hello file").unwrap();
        std::fs::write(fx.project.join("data.csv"), "a,b\n1,2\n").unwrap();
        // Outside every root (the fixture itself is under /tmp, which is a root).
        let outside = Path::new("/etc/hosts");
        let quoted = |path: &Path| percent_quote(&path.to_string_lossy());
        let (status, body) = fx.get(&format!(
            "/api/sessions/{sid}/file-info?path={}",
            quoted(&fx.project.join("report.txt"))
        ));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["can_open"], json!(true));
        assert_eq!(body["can_edit"], json!(true));
        let (status, body) = fx.get(&format!(
            "/api/sessions/{sid}/file-preview?path={}",
            quoted(&fx.project.join("data.csv"))
        ));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["kind"], json!("csv"));
        assert_eq!(body["rows"], json!([["a", "b"], ["1", "2"]]));
        // Outside the working directory: refused.
        let (status, body) = fx.get(&format!(
            "/api/sessions/{sid}/file-preview?path={}",
            quoted(outside)
        ));
        assert_eq!(status, 404, "{body}");
        // Download carries the attachment name and the sandbox CSP.
        let auth = format!("Bearer {}", fx.token());
        let (status, headers, body) = fx.request(
            "GET",
            &format!(
                "/api/sessions/{sid}/download?path={}",
                quoted(&fx.project.join("report.txt"))
            ),
            &[("Authorization", &auth)],
            None,
        );
        assert_eq!(status, 200);
        assert_eq!(body, b"hello file");
        assert!(header(&headers, "content-disposition")
            .is_some_and(|value| value.contains("filename*=UTF-8''report.txt")));
        // A non-image through the image route is refused.
        let (status, _) = fx.get(&format!(
            "/api/sessions/{sid}/file?path={}",
            quoted(&fx.project.join("report.txt"))
        ));
        assert_eq!(status, 404);
        // A scheme is not a local path.
        let (status, _) = fx.get(&format!(
            "/api/sessions/{sid}/file-info?path={}",
            percent_quote("https://example.com/x.txt")
        ));
        assert_eq!(status, 400);
    }

    #[test]
    fn workbench_files_git_and_state() {
        let fx = fixture("workbench");
        let sid = fx.create_session();
        std::fs::write(fx.project.join("a.txt"), "one").unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&fx.project)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .unwrap()
        };
        assert!(run(&["init", "-q"]).status.success());
        assert!(run(&["add", "."]).status.success());
        assert!(run(&["commit", "-qm", "first"]).status.success());
        std::fs::write(fx.project.join("a.txt"), "two").unwrap();
        // Files and git status for the session's folder.
        let (status, body) = fx.get(&format!("/api/workbench/files?session={sid}"));
        assert_eq!(status, 200, "{body}");
        assert!(body.to_string().contains("a.txt"), "{body}");
        let (status, body) = fx.get(&format!("/api/workbench/git?session={sid}"));
        assert_eq!(status, 200, "{body}");
        assert!(body.to_string().contains("a.txt"), "{body}");
        // Stage and commit through the workbench.
        let (status, body) = fx.post(
            "/api/workbench/git",
            json!({"session": sid, "action": "stage", "paths": ["a.txt"]}),
        );
        assert_eq!(status, 200, "{body}");
        let (status, body) = fx.post(
            "/api/workbench/git",
            json!({"session": sid, "action": "commit", "message": "second"}),
        );
        assert_eq!(status, 200, "{body}");
        let log = run(&["log", "--oneline"]);
        assert!(String::from_utf8_lossy(&log.stdout).contains("second"));
        // Saved UI state round trip (workbench_state behind the route).
        let (status, body) = fx.post(
            "/api/workbench/state",
            json!({
                "changes": {"theme": "dark"},
                "client": "test-client",
                "seq": 1,
            }),
        );
        assert_eq!(status, 200, "{body}");
        let (status, body) = fx.get("/api/workbench/state");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["theme"], json!("dark"));
        // Health and connections answer.
        let (status, body) = fx.get("/api/workbench/health");
        assert_eq!(status, 200, "{body}");
        let (status, _) = fx.get("/api/workbench/connections");
        assert_eq!(status, 200);
        let (status, _) = fx.get("/api/workbench/no-such-action");
        assert!(status >= 400);
    }

    #[cfg(unix)]
    #[test]
    fn workbench_terminal_round_trip() {
        let fx = fixture("terminal");
        let sid = fx.create_session();
        let (status, body) = fx.post(
            "/api/workbench/terminal",
            json!({"session": sid, "action": "start"}),
        );
        assert_eq!(status, 200, "{body}");
        let terminal = body["id"].as_str().unwrap_or_default().to_string();
        assert!(!terminal.is_empty(), "{body}");
        let (status, body) = fx.post(
            "/api/workbench/terminal",
            json!({
                "session": sid, "action": "input", "id": terminal,
                "text": "echo terminal-marker\r",
            }),
        );
        assert_eq!(status, 200, "{body}");
        let mut seen = String::new();
        for _ in 0..100 {
            let (status, body) = fx.get(&format!("/api/workbench/terminals?session={sid}"));
            assert_eq!(status, 200, "{body}");
            seen = body.to_string();
            if seen.contains("terminal-marker") {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(seen.contains("terminal-marker"), "{seen:.500}");
        let (status, body) = fx.post(
            "/api/workbench/terminal",
            json!({
                "session": sid, "action": "resize", "id": terminal,
                "rows": 40, "cols": 120,
            }),
        );
        assert_eq!(status, 200, "{body}");
        let (status, body) = fx.post(
            "/api/workbench/terminal",
            json!({"session": sid, "action": "close", "id": terminal}),
        );
        assert_eq!(status, 200, "{body}");
    }

    #[test]
    fn undo_rewind_branch_after_a_turn() {
        let fx = fixture("rewind");
        let fake = FakeResponses::new(vec![
            vec![call(
                "bash",
                0,
                json!({"command": "echo changed > made.txt", "timeout_s": 10}),
            )],
            vec![say("Wrote it.")],
            vec![say("Second answer.")],
        ]);
        fake.configure();
        std::fs::write(fx.project.join("made.txt"), "original").unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&fx.project)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .unwrap()
        };
        assert!(run(&["init", "-q"]).status.success());
        assert!(run(&["add", "."]).status.success());
        assert!(run(&["commit", "-qm", "first"]).status.success());
        let sid = fx.create_session();
        let (status, _) = fx.post(
            &format!("/api/sessions/{sid}/message"),
            json!({"text": "change the file"}),
        );
        assert_eq!(status, 200);
        fx.wait_idle(&sid);
        assert_eq!(
            std::fs::read_to_string(fx.project.join("made.txt"))
                .unwrap()
                .trim(),
            "changed"
        );
        // Changes since the person's message, then undo puts the file back.
        let (status, body) = fx.get(&format!("/api/sessions/{sid}/changes"));
        assert_eq!(status, 200, "{body}");
        assert!(body.to_string().contains("made.txt"), "{body}");
        let (status, body) = fx.post(&format!("/api/sessions/{sid}/undo"), json!({}));
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            std::fs::read_to_string(fx.project.join("made.txt"))
                .unwrap()
                .trim(),
            "original"
        );
        // A second turn, then branch from the first reply and rewind the conversation.
        let (status, _) = fx.post(
            &format!("/api/sessions/{sid}/message"),
            json!({"text": "again"}),
        );
        assert_eq!(status, 200);
        fx.wait_idle(&sid);
        let (status, body) = fx.post(&format!("/api/sessions/{sid}/branch"), json!({"n": 0}));
        assert_eq!(status, 200, "{body}");
        let branch = body["id"].as_str().unwrap().to_string();
        assert_ne!(branch, sid);
        let (status, body) = fx.get(&format!("/api/sessions/{branch}"));
        assert_eq!(status, 200, "{body}");
        assert!(body["state"]["title"]
            .as_str()
            .unwrap_or_default()
            .contains("(branch)"));
        let (status, body) = fx.post(
            &format!("/api/sessions/{sid}/rewind"),
            json!({"n": 1, "what": "conversation"}),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["text"], json!("again"));
        assert_eq!(body["conversation"], json!(true));
    }

    #[test]
    fn body_limits_and_bad_json() {
        let fx = fixture("body");
        let auth = format!("Bearer {}", fx.token());
        // Not JSON.
        let (status, _, body) = fx.request(
            "POST",
            "/api/trust",
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            Some("not json"),
        );
        assert_eq!(status, 400);
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], json!("The request body is not JSON."));
        // Not an object.
        let (status, _, _) = fx.request(
            "POST",
            "/api/trust",
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            Some("[1,2]"),
        );
        assert_eq!(status, 400);
        // Empty body is {}.
        let (status, _) = fx.post("/api/model-icons", json!({"models": ["gpt-6"]}));
        assert_eq!(status, 200);
        // An invalid Content-Length.
        let mut stream = TcpStream::connect(("127.0.0.1", fx.server.port())).unwrap();
        stream
            .write_all(
                format!(
                    "POST /api/trust HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
                     Authorization: Bearer {}\r\nContent-Type: application/json\r\n\
                     Content-Length: banana\r\nConnection: close\r\n\r\n",
                    fx.server.port(),
                    fx.token()
                )
                .as_bytes(),
            )
            .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        assert!(raw.starts_with("HTTP/1.1 400"), "{raw:.200}");
        assert!(raw.contains("Invalid Content-Length header."));
        // Unknown routes.
        let (status, body) = fx.get("/api/nope");
        assert_eq!(status, 404);
        assert_eq!(body["error"], json!("Not found."));
        let (status, _) = fx.post("/api/nope", json!({}));
        assert_eq!(status, 404);
        // Shutdown is not offered by a foreground server.
        let (status, _) = fx.post("/api/shutdown", json!({}));
        assert_eq!(status, 404);
    }
    // ---- P6 transcript lazy loading: open defers parse+repair to first use ---- //

    fn lazy_root(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "freehand-lazy-test-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn lazy_home(tag: &str) -> (PathBuf, session::TestEnvGuard) {
        let root = lazy_root(tag);
        let guard = session::test_env_guard(&root.join("home"));
        (root, guard)
    }

    fn lazy_session(tag: &str, items: Value, cfg: Value) -> PathBuf {
        let root = lazy_root(tag);
        let (h, work) = (root.join("session"), root.join("work"));
        std::fs::create_dir_all(h.join(".state")).unwrap();
        std::fs::create_dir_all(h.join("log")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(h.join("prompt.md"), crate::agent::PROMPT_MD).unwrap();
        std::fs::write(
            h.join("session.json"),
            json!({"id": "s", "cwd": work.to_string_lossy(), "title": "t"}).to_string(),
        )
        .unwrap();
        let mut config = json!({"api_base": "http://127.0.0.1:9/v1", "model": "fake",
            "workdir": work.to_string_lossy(), "api_key_env": null});
        if let (Value::Object(c), Value::Object(extra)) = (&mut config, cfg) {
            c.extend(extra);
        }
        std::fs::write(h.join("config.json"), config.to_string()).unwrap();
        std::fs::write(
            h.join("transcript.json"),
            json!({"items": items}).to_string(),
        )
        .unwrap();
        std::fs::write(h.join(".state/meta.json"), json!({"turn": 1}).to_string()).unwrap();
        h
    }

    fn lazy_agent(h: &Path) -> crate::agent::Agent {
        let mut agent = crate::agent::Agent::new(h.to_path_buf());
        agent.log_to_stderr = false;
        agent.retry_delay_scale = 0.0;
        agent
    }

    fn mock_say(
        agent: &mut crate::agent::Agent,
        text: &str,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<Value>>> {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (seen2, text) = (seen.clone(), text.to_string());
        agent.send_override = Some(std::sync::Arc::new(move |agent, _t, _k| {
            seen2.lock().unwrap().push(json!(agent.items));
            Ok(json!({"status": "completed", "model": "fake",
                "usage": {"input_tokens": 10, "output_tokens": 5},
                "output": [{"type": "message", "id": "m", "role": "assistant",
                    "content": [{"type": "output_text", "text": text}]}]}))
        }));
        seen
    }

    fn journal_text(h: &Path) -> String {
        std::fs::read_to_string(h.join("log/journal.jsonl")).unwrap_or_default()
    }

    fn unpaired() -> Value {
        json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{}"},
            {"type": "function_call", "call_id": "c2", "name": "bash", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "ok"},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "yo"}]},
        ])
    }

    #[tokio::test]
    async fn lazy_open_defers_repair_and_submit_matches_eager() {
        let (_root, _guard) = lazy_home("lazy-repair");
        // Web open: state counts the unrepaired items, nothing is parsed or
        // repaired yet, the transcript bytes and journal are untouched.
        let h = lazy_session("lazy-repair-web", unpaired(), json!({}));
        let before = std::fs::read(h.join("transcript.json")).unwrap();
        let ctl = crate::control::Controller::new_lazy(&h, &h).unwrap();
        assert_eq!(ctl.state()["items"], json!(5));
        assert!(!ctl.fresh());
        assert_eq!(std::fs::read(h.join("transcript.json")).unwrap(), before);
        assert!(!journal_text(&h).contains("tool_result_repair"));
        ctl.set_closed();
        std::thread::spawn(move || drop(ctl)).join().unwrap();
        // First message: repair happens then, with the same journal record,
        // note and items the eager open produced.
        let mut seen_items = Vec::new();
        for lazy in [false, true] {
            let h = lazy_session(
                if lazy {
                    "lazy-repair-l"
                } else {
                    "lazy-repair-e"
                },
                unpaired(),
                json!({}),
            );
            let mut agent = lazy_agent(&h);
            if lazy {
                assert!(agent.start_lazy().unwrap());
                assert!(agent.deferred && agent.items.is_empty() && agent.items_len() == 5);
                assert!(!journal_text(&h).contains("tool_result_repair"));
            } else {
                assert!(agent.start().unwrap());
            }
            let seen = mock_say(&mut agent, "done");
            agent.submit("next", Vec::new(), true, true).await.unwrap();
            assert!(
                journal_text(&h).contains("\"tool_result_repair\""),
                "{}",
                journal_text(&h)
            );
            assert!(journal_text(&h).contains("\"added\": 1"));
            seen_items.push(seen.lock().unwrap()[0].clone());
        }
        assert_eq!(
            seen_items[0], seen_items[1],
            "lazy submit sends what eager sent"
        );
    }

    #[tokio::test]
    async fn lazy_external_edit_and_sync_are_detected_on_submit() {
        let (_root, _guard) = lazy_home("lazy-edit");
        let items = json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "old"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ans"}]},
        ]);
        // Manual edit while the session is open in the web UI.
        let h = lazy_session("lazy-edit-manual", items.clone(), json!({}));
        let mut agent = lazy_agent(&h);
        assert!(agent.start_lazy().unwrap());
        let mut edited = items.as_array().unwrap().clone();
        edited[0]["content"][0]["text"] = json!("edited by hand");
        std::fs::write(
            h.join("transcript.json"),
            json!({"items": edited}).to_string(),
        )
        .unwrap();
        let seen = mock_say(&mut agent, "done");
        agent.submit("next", Vec::new(), true, true).await.unwrap();
        let sent = seen.lock().unwrap()[0].to_string();
        assert!(sent.contains("edited by hand"), "{sent}");
        assert!(
            sent.contains("loaded your edited transcript.json (2 -> 2 items)"),
            "{sent}"
        );
        assert!(
            journal_text(&h).contains("\"transcript_edit\""),
            "{}",
            journal_text(&h)
        );
        // Another Freehand process saves a turn while this one is open:
        // sync takes it up (still deferred), the next message goes on from it.
        let h = lazy_session("lazy-edit-sync", items, json!({}));
        let mut agent = lazy_agent(&h);
        assert!(agent.start_lazy().unwrap());
        let mut other = lazy_agent(&h);
        assert!(other.start().unwrap());
        other.items.push(json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "from elsewhere"}]}));
        other.meta.insert("turn".into(), json!(7));
        other.save_transcript(true);
        other.save_meta();
        assert!(agent.sync());
        assert!(agent.deferred && agent.items_len() == 3);
        assert_eq!(agent.meta["turn"], json!(7));
        let seen = mock_say(&mut agent, "done");
        agent.submit("next", Vec::new(), true, true).await.unwrap();
        assert!(seen.lock().unwrap()[0]
            .to_string()
            .contains("from elsewhere"));
        assert!(!journal_text(&h).contains("transcript_edit"));
    }

    #[test]
    fn lazy_fresh_empty_and_corrupt_open_like_eager() {
        let (_root, _guard) = lazy_home("lazy-fresh");
        // No meta: the transcript alone resumes the session (recovered
        // without counters), it is not fresh.
        let h = lazy_session("lazy-fresh-none", unpaired(), json!({}));
        std::fs::remove_file(h.join(".state/meta.json")).unwrap();
        let ctl = crate::control::Controller::new_lazy(&h, &h).unwrap();
        assert!(!ctl.fresh() && ctl.state()["items"] == json!(5));
        ctl.set_closed();
        // Empty transcript: resumed but fresh, count 0 without parsing.
        let h = lazy_session("lazy-fresh-empty", json!([]), json!({}));
        let ctl = crate::control::Controller::new_lazy(&h, &h).unwrap();
        assert!(ctl.fresh() && ctl.state()["items"] == json!(0));
        ctl.set_closed();
        // Corrupt transcript: count and items come from last_good, sha empty.
        let h = lazy_session("lazy-fresh-corrupt", json!([]), json!({}));
        std::fs::write(h.join("transcript.json"), "{\"items\": [").unwrap();
        std::fs::write(
            h.join(".state/transcript.last_good.json"),
            json!({"items": [{"role": "user", "content": "good"}]}).to_string(),
        )
        .unwrap();
        let ctl = crate::control::Controller::new_lazy(&h, &h).unwrap();
        assert!(!ctl.fresh() && ctl.state()["items"] == json!(1));
        assert_eq!(ctl.context()["items"].as_array().unwrap().len(), 1);
        ctl.set_closed();
        let mut agent = lazy_agent(&h);
        assert!(agent.start_lazy().unwrap());
        agent.ensure_items();
        assert_eq!(agent.items.len(), 1);
        assert!(agent.transcript_sha.is_empty());
        // Corrupt with no last_good: the open fails rather than treating
        // the history as fresh and overwriting it.
        let h = lazy_session("lazy-fresh-corrupt2", json!([]), json!({}));
        std::fs::write(h.join("transcript.json"), "not json").unwrap();
        assert!(crate::control::Controller::new_lazy(&h, &h).is_err());
        assert_eq!(
            std::fs::read_to_string(h.join("transcript.json")).unwrap(),
            "not json"
        );
    }

    #[tokio::test]
    async fn lazy_compact_context_and_rewind_materialize() {
        let (_root, _guard) = lazy_home("lazy-compact");
        let items = json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "old task ".repeat(50)}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "old answer ".repeat(50)}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "recent"}]},
        ]);
        let h = lazy_session(
            "lazy-compact-a",
            items,
            json!({"compaction":
            {"enabled": true, "threshold_tokens": 10, "keep_recent_tokens": 5}}),
        );
        let mut agent = lazy_agent(&h);
        assert!(agent.start_lazy().unwrap());
        mock_say(&mut agent, "the summary");
        assert!(agent.compact_context(false).await.unwrap().is_some());
        assert!(agent.items[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("the summary"));
        // Rewind through the controller: asked from the journal, cut in items.
        let items = json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "first ask"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "one"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "second ask"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "two"}]},
        ]);
        let h = lazy_session("lazy-rewind", items, json!({}));
        std::fs::write(
            h.join("log/journal.jsonl"),
            "{\"ts\": 1, \"turn\": 1, \"kind\": \"user\", \"text\": \"first ask\"}\n\
             {\"ts\": 2, \"turn\": 2, \"kind\": \"user\", \"text\": \"second ask\"}\n",
        )
        .unwrap();
        std::fs::write(
            h.join("messages.json"),
            json!([{"items": 0, "text": "first ask"}, {"items": 2, "text": "second ask"}])
                .to_string(),
        )
        .unwrap();
        let ctl = crate::control::Controller::new_lazy(&h, &h).unwrap();
        assert_eq!(ctl.state()["items"], json!(4));
        let done = ctl.rewind(1, "conversation", false).unwrap();
        assert_eq!(done["text"], json!("second ask"));
        assert_eq!(ctl.state()["items"], json!(2));
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(h.join("transcript.json")).unwrap())
                .unwrap();
        assert_eq!(saved["items"].as_array().unwrap().len(), 2);
        ctl.set_closed();
        std::thread::spawn(move || drop(ctl)).join().unwrap();
    }

    #[test]
    fn transcript_scan_counts_like_the_typed_parse() {
        let root = lazy_root("lazy-scan");
        for (raw, expected) in [
            (
                r#"{"items": [{"a": 1}, {"b": [1, {"c": "x\"y"}]}]}"#,
                Some(2),
            ),
            (r#"{"items": [{"a": 1}], "items": [{"b": 2}]}"#, Some(1)),
            (r#"{"it\u0065ms": [{"a": 1}]}"#, Some(1)),
            (r#"{"items": []}"#, Some(0)),
            (r#"[{"a": 1}, {"b": 2}]"#, Some(2)),
            (r#"{"items": [1]}"#, None),
            (r#"[1]"#, None),
            (r#"{"items": {"a": 1}}"#, None),
            (r#"{"items": "x"}"#, None),
            (r#"{"items": [{"a": 1}]"#, None),
            (r#"{"items": [{"a": 1}]} trailing"#, None),
            (r#"{"other": [1, 2]}"#, None),
        ] {
            let p = root.join("transcript.json");
            std::fs::write(&p, raw).unwrap();
            assert_eq!(session::transcript_scan(&p).0, expected, "{raw}");
        }
    }

    #[test]
    fn request_head_is_byte_capped() {
        use std::io::Cursor;
        let parse = |raw: Vec<u8>| read_request(&mut Cursor::new(raw));

        // A normal request still parses.
        let request = parse(b"GET /api/ping?x=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_vec())
            .expect("normal request");
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/ping");
        assert_eq!(request.header("host"), Some("127.0.0.1"));

        // An endless request line is refused at the cap, not buffered whole.
        let mut raw = b"GET /".to_vec();
        raw.extend(vec![b'a'; REQUEST_LINE_MAX]);
        assert!(parse(raw).is_none(), "oversized request line");

        // A single oversized header line.
        let mut raw = b"GET / HTTP/1.1\r\nX-Flood: ".to_vec();
        raw.extend(vec![b'a'; HEADER_LINE_MAX]);
        raw.extend_from_slice(b"\r\n\r\n");
        assert!(parse(raw).is_none(), "oversized header line");

        // Many individually legal headers past the total cap (count under 200).
        let mut raw = b"GET / HTTP/1.1\r\n".to_vec();
        for _ in 0..100 {
            raw.extend_from_slice(b"X-Pad: ");
            raw.extend(vec![b'a'; 1024]);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"\r\n");
        assert!(parse(raw).is_none(), "headers over the total cap");

        // The pre-existing header-count cap still applies.
        let mut raw = b"GET / HTTP/1.1\r\n".to_vec();
        for i in 0..201 {
            raw.extend_from_slice(format!("X-{i}: v\r\n").as_bytes());
        }
        raw.extend_from_slice(b"\r\n");
        assert!(parse(raw).is_none(), "too many headers");

        // Large but legal headers still parse.
        let mut raw = b"GET / HTTP/1.1\r\nX-Pad: ".to_vec();
        raw.extend(vec![b'a'; 15 * 1024]);
        raw.extend_from_slice(b"\r\n\r\n");
        assert!(parse(raw).is_some(), "large but legal headers");
    }

    #[test]
    fn connection_slots_cap_and_release() {
        let counter = Arc::new(AtomicUsize::new(0));
        let first = ConnectionSlot::acquire(&counter, 2).expect("first");
        let second = ConnectionSlot::acquire(&counter, 2).expect("second");
        assert!(ConnectionSlot::acquire(&counter, 2).is_none(), "at cap");
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        drop(first);
        let third = ConnectionSlot::acquire(&counter, 2).expect("after release");
        drop((second, third));
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn oversized_request_line_over_a_socket_is_dropped() {
        // The cap bites on a real stream without waiting for a newline or EOF:
        // the server side refuses after REQUEST_LINE_MAX+1 bytes while the peer
        // still holds the connection open.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let mut reader = BufReader::new(stream);
            read_request(&mut reader).is_none()
        });
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = client.set_write_timeout(Some(Duration::from_secs(10)));
        let flood = vec![b'a'; REQUEST_LINE_MAX * 4];
        let _ = client.write_all(&flood); // may break once the server drops us
        assert!(server.join().unwrap(), "oversized line refused");
    }
    mod plan_acceptance {
        use super::*;
        // Keep HTTP acceptance on the same isolated
        // HOME, ephemeral listener and deterministic Responses provider as existing tests.
        use std::time::Instant;

        struct PlanEventStream {
            reader: BufReader<TcpStream>,
            deadline: Instant,
        }

        impl PlanEventStream {
            fn open(fx: &Fixture, sid: &str, query: &str, last_id: Option<&str>) -> Self {
                Self::open_with_auth(fx, sid, query, last_id, Some(fx.token()))
            }

            fn open_with_auth(
                fx: &Fixture,
                sid: &str,
                query: &str,
                last_id: Option<&str>,
                token: Option<String>,
            ) -> Self {
                let mut stream = TcpStream::connect(("127.0.0.1", fx.server.port())).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(15)))
                    .unwrap();
                let extra = last_id
                    .map(|id| format!("Last-Event-ID: {id}\r\n"))
                    .unwrap_or_default();
                let auth = token
                    .map(|token| format!("Authorization: Bearer {token}\r\n"))
                    .unwrap_or_default();
                write!(stream, "GET /api/sessions/{sid}/events{query} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{auth}{extra}\r\n", fx.server.port()).unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("HTTP/1.1 200"), "SSE rejected: {line}");
                loop {
                    line.clear();
                    assert_ne!(
                        reader.read_line(&mut line).unwrap(),
                        0,
                        "SSE headers truncated"
                    );
                    if line == "\r\n" {
                        break;
                    }
                }
                Self {
                    reader,
                    deadline: Instant::now() + Duration::from_secs(20),
                }
            }

            fn next(&mut self) -> Value {
                let mut id = None;
                let mut data = None;
                loop {
                    let remaining = self
                        .deadline
                        .checked_duration_since(Instant::now())
                        .expect("expected SSE event did not arrive within 20 seconds");
                    self.reader
                        .get_ref()
                        .set_read_timeout(Some(remaining))
                        .unwrap();
                    let mut line = String::new();
                    assert_ne!(
                        self.reader
                            .read_line(&mut line)
                            .expect("expected SSE frame did not arrive"),
                        0,
                        "SSE closed before expected frame"
                    );
                    let line = line.trim_end_matches(['\r', '\n']);
                    if let Some(value) = line.strip_prefix("id: ") {
                        id = Some(value.parse::<i64>().unwrap());
                    }
                    if let Some(value) = line.strip_prefix("data: ") {
                        data = Some(serde_json::from_str::<Value>(value).unwrap());
                    }
                    if line.is_empty() {
                        if let Some(event) = data.take() {
                            if event["type"] == "hello" {
                                assert!(
                                    id.is_none(),
                                    "hello snapshot must not advance Last-Event-ID"
                                );
                            } else if event["seq"].as_i64().is_some() {
                                assert_eq!(id, event["seq"].as_i64(), "event IDs follow sequence");
                            }
                            return event;
                        }
                        id = None;
                    }
                }
            }
        }

        fn plan_turn(fx: &Fixture, sid: &str, text: &str) -> Vec<Value> {
            let mut events = PlanEventStream::open(fx, sid, "", None);
            assert_eq!(events.next()["type"], "hello");
            let (status, body) = fx.post(
                &format!("/api/sessions/{sid}/message"),
                json!({"text":text}),
            );
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["result"], "started");
            let mut rows = Vec::new();
            loop {
                let event = events.next();
                let idle = event["type"] == "idle";
                rows.push(event);
                if idle {
                    return rows;
                }
            }
        }

        fn plan_openings(fx: &Fixture, sid: &str, revision: u64, steps: &Value) -> Value {
            let mut captured = Value::Null;
            for query in ["", "?history=recent"] {
                let (status, body) = fx.get(&format!("/api/sessions/{sid}{query}"));
                assert_eq!(status, 200, "{body}");
                assert_eq!(body["plan_touched"], true);
                assert_eq!(body["plan_revision"], revision);
                assert_eq!(body["state"]["plan"], body["plan"]);
                assert_eq!(body["state"]["plan_revision"], revision);
                assert_eq!(body["state"]["plan_touched"], true);
                if steps.as_array().unwrap().is_empty() {
                    assert!(body["plan"].is_null());
                } else {
                    assert_eq!(body["plan"]["revision"], revision);
                    assert_eq!(body["plan"]["steps"], *steps);
                }
                captured = body;
            }
            let mut stream = PlanEventStream::open(fx, sid, "", None);
            let hello = stream.next();
            assert_eq!(hello["state"]["plan"], captured["plan"]);
            assert_eq!(hello["state"]["plan_revision"], revision);
            captured
        }

        fn restart_plan_fixture(fx: &mut Fixture) {
            // Only this test's port-0 server is closed; no running user service is touched.
            fx.server.shutdown();
            fx.server.close();
            fx.server = make_server(&fx.project, 0).unwrap();
            let server = Arc::clone(&fx.server);
            std::thread::spawn(move || server.serve_forever());
        }

        #[test]
        fn hello_snapshot_does_not_advance_cursor_before_replayed_events() {
            let fx = fixture("hello-cursor");
            let sid = fx.create_session();
            let controller = fx.server.hub().controller(&sid).unwrap();
            controller.emit(obj(json!({"type":"text", "delta":"first"})));
            controller.emit(obj(json!({"type":"text", "delta":"second"})));
            let mut stream = PlanEventStream::open(&fx, &sid, "?after=0", None);
            let hello = stream.next();
            assert_eq!(hello["seq"], 2);
            let first = stream.next();
            let second = stream.next();
            assert_eq!(first["seq"], 1);
            assert_eq!(second["seq"], 2);
            assert_eq!(first["type"], "text");
            assert_eq!(second["type"], "text");
        }

        #[test]
        fn plan_http_fake_provider_replaces_rejects_clears_and_recovers_after_restart() {
            let mut fx = fixture("plan-http-lifecycle");
            let initial = json!([
                {"id":"a","title":"检查 <script>alert(1)</script>","status":"in_progress"},
                {"id":"b","title":"Build","status":"in_progress"},
                {"id":"gone","title":"Remove me","status":"pending"}
            ]);
            let replacement = json!([
                {"id":"b","title":"Built & checked","status":"completed"},
                {"id":"a","title":"检查","status":"pending"}
            ]);
            let invalid = json!({"steps":[{"id":"dup","title":"one","status":"pending"},{"id":"dup","title":"two","status":"completed"}]});
            let fake = FakeResponses::new(vec![
                vec![call("plan", 0, json!({"steps":initial}))],
                vec![say("created")],
                vec![call("plan", 1, json!({"steps":replacement}))],
                vec![say("replaced")],
                vec![call("plan", 2, invalid)],
                vec![say("rejected")],
                vec![call("plan", 3, json!({"steps":[]}))],
                vec![say("cleared")],
                vec![call("plan", 4, json!({"steps":replacement}))],
                vec![say("recreated")],
            ]);
            let _key = SavedEnvVar::set("FREEHAND_SERVER_TEST_KEY", "offline-test");
            fake.configure();
            let sid = fx.create_session();
            let mut accepted = Vec::new();
            let mut old_id = Value::Null;
            for (index, steps) in [
                &initial,
                &replacement,
                &replacement,
                &json!([]),
                &replacement,
            ]
            .into_iter()
            .enumerate()
            {
                let rows = plan_turn(&fx, &sid, &format!("plan lifecycle {index}"));
                let updates: Vec<_> = rows
                    .iter()
                    .filter(|e| e["type"] == "plan_updated")
                    .collect();
                if index == 2 {
                    assert!(
                        updates.is_empty(),
                        "invalid call must not publish a plan event"
                    );
                } else {
                    assert_eq!(updates.len(), 1, "{rows:?}");
                    accepted.push(updates[0].clone());
                }
                let revision = [1, 2, 2, 3, 4][index];
                let opening = plan_openings(&fx, &sid, revision, steps);
                if index != 2 {
                    let event = updates[0];
                    assert_eq!(event["plan"], opening["plan"]);
                    assert_eq!(event["session"], sid);
                    assert_eq!(event["boot"], opening["boot"]);
                    assert_eq!(event["plan_revision"], revision);
                    assert_eq!(event["plan_touched"], true);
                }
                if index == 0 {
                    old_id = opening["plan"]["plan_id"].clone();
                    assert_eq!(
                        opening["plan"]["counts"],
                        json!({"pending":1,"in_progress":2,"completed":0,"total":3})
                    );
                }
                if index == 1 {
                    assert_eq!(opening["plan"]["plan_id"], old_id);
                    assert_eq!(
                        opening["plan"]["counts"],
                        json!({"pending":1,"in_progress":0,"completed":1,"total":2})
                    );
                }
                if index == 3 {
                    let boot = opening["boot"].clone();
                    restart_plan_fixture(&mut fx);
                    let restored = plan_openings(&fx, &sid, 3, &json!([]));
                    assert_ne!(restored["boot"], boot);
                }
                if index == 4 {
                    assert_ne!(opening["plan"]["plan_id"], old_id);
                }
            }
            assert_eq!(fake.requests.lock().unwrap().len(), 10);
            let (_, full) = fx.get(&format!("/api/sessions/{sid}"));
            let history: Vec<_> = full["history"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["type"] == "plan")
                .collect();
            assert_eq!(history.len(), 4);
            for (row, event) in history.iter().zip(&accepted) {
                assert_eq!(row["plan"], event["plan"]);
                assert_eq!(row["plan_revision"], event["plan_revision"]);
            }
            let raw = std::fs::read_to_string(
                fx.home
                    .join("sessions")
                    .join(&sid)
                    .join("log/journal.jsonl"),
            )
            .unwrap();
            let journal: Vec<Value> = raw
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .filter(|e: &Value| e["kind"] == "plan_updated")
                .collect();
            assert_eq!(journal.len(), 4);
            for (record, event) in journal.iter().zip(&accepted) {
                assert_eq!(record["plan_revision"], event["plan_revision"]);
                assert_eq!(record["plan_id"], event["plan"]["plan_id"]);
                if !event["plan"].is_null() {
                    assert_eq!(record["steps"], event["plan"]["steps"]);
                    assert_eq!(record["turn_id"], event["plan"]["turn_id"]);
                    assert!(record["turn_id"].as_str().unwrap().contains("-t"));
                } else {
                    assert_eq!(record["steps"], json!([]));
                }
            }
            let auth = format!("Bearer {}", fx.token());
            let (status, _, html) = fx.request(
                "GET",
                &format!("/api/sessions/{sid}/export"),
                &[("Authorization", &auth)],
                None,
            );
            assert_eq!(status, 200);
            let html = String::from_utf8(html).unwrap();
            assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
            assert!(!html.contains("检查 <script>alert(1)</script>"));
            assert!(html.contains("计划已清除"));
            let (_, recent) = fx.get(&format!("/api/sessions/{sid}?history=recent"));
            let boot = recent["boot"].clone();
            restart_plan_fixture(&mut fx);
            let restored = plan_openings(&fx, &sid, 4, &replacement);
            assert_eq!(restored["plan"], full["plan"]);
            assert_ne!(restored["boot"], boot);
        }

        #[test]
        fn plan_http_cursor_header_precedence_replay_and_replacement_snapshots() {
            let fx = fixture("plan-http-cursors");
            let sid = fx.create_session();
            let ctl = fx.server.hub().controller(&sid).unwrap();
            let plan = json!({"plan_id":"plan-0123456789abcdef0123456789abcdef","revision":7,"turn_id":null,"updated_at_ms":1,"steps":[{"id":"a","title":"cursor plan","status":"pending"}],"counts":{"pending":1,"in_progress":0,"completed":0,"total":1}});
            ctl.emit(obj(json!({"type":"block_end"})));
            let before = ctl.seq();
            ctl.emit(obj(
                json!({"type":"plan_updated","plan_touched":true,"plan_revision":7,"plan":plan}),
            ));
            ctl.emit(obj(json!({"type":"block_end"})));
            let current = ctl.seq();
            // A real Last-Event-ID wins over a conflicting future query cursor.
            let mut stream =
                PlanEventStream::open(&fx, &sid, "?after=999999", Some(&before.to_string()));
            let hello = stream.next();
            assert_eq!(hello["resumed"], true);
            assert_eq!(hello["seq"], current);
            assert_eq!(hello["state"]["plan"], plan);
            assert!(hello.get("snapshot").is_none());
            let replay = stream.next();
            assert_eq!(replay["type"], "plan_updated");
            assert_eq!(replay["plan_revision"], 7);
            assert_eq!(stream.next()["seq"], current);
            // Query fallback, an exact cursor and malformed header precedence.
            let mut stream = PlanEventStream::open(&fx, &sid, &format!("?after={before}"), None);
            assert_eq!(stream.next()["resumed"], true);
            assert_eq!(stream.next()["type"], "plan_updated");
            let mut stream = PlanEventStream::open(&fx, &sid, &format!("?after={current}"), None);
            assert_eq!(stream.next()["resumed"], true);
            let mut stream = PlanEventStream::open(&fx, &sid, "?after=0", Some("not-a-number"));
            let hello = stream.next();
            assert_eq!(hello["resumed"], false);
            assert!(hello.get("snapshot").is_none());
            for query in ["?after=999999", "?after=9223372036854775807"] {
                let mut stream = PlanEventStream::open(&fx, &sid, query, None);
                let hello = stream.next();
                assert_eq!(hello["resumed"], false);
                assert_eq!(hello["snapshot"]["plan"], plan);
                assert_eq!(hello["state"]["plan"], hello["snapshot"]["plan"]);
                assert_eq!(hello["snapshot"]["seq"], hello["seq"]);
            }
            for _ in 0..505 {
                ctl.emit(obj(json!({"type":"block_end"})));
            }
            let mut stream = PlanEventStream::open(&fx, &sid, "?after=0", None);
            let hello = stream.next();
            assert_eq!(hello["resumed"], false);
            assert_eq!(hello["state"]["plan_revision"], 7);
            assert_eq!(hello["snapshot"]["plan"], plan);
            assert_eq!(hello["seq"], ctl.seq());
        }

        #[test]
        fn plan_http_history_pages_keep_current_snapshot_and_sent_excludes_plan() {
            let mut fx = fixture("plan-http-pages");
            let sid = fx.create_session();
            let dir = fx.home.join("sessions").join(&sid);
            std::fs::create_dir_all(dir.join("log")).unwrap();
            let mut raw = String::new();
            for i in 0..40 {
                for record in [
                    json!({"kind":"user","text":format!("Question {i}")}),
                    json!({"kind":"plan_updated","plan_id":"plan-0123456789abcdef0123456789abcdef","plan_revision":i+1,"updated_at_ms":i,"steps":[{"id":"a","title":format!("Plan {i}"),"status":"pending"}]}),
                    json!({"kind":"assistant","text":format!("Answer {i}")}),
                ] {
                    raw.push_str(&format!("{record}\n"));
                }
            }
            std::fs::write(dir.join("log/journal.jsonl"), raw).unwrap();
            // Reload the journal through a fresh controller: no watcher timing dependency.
            restart_plan_fixture(&mut fx);
            let (status, recent) = fx.get(&format!("/api/sessions/{sid}?history=recent"));
            assert_eq!(status, 200);
            assert_eq!(recent["plan_revision"], 40);
            assert_eq!(recent["plan"]["steps"][0]["title"], "Plan 39");
            let mut revisions = Vec::new();
            let mut page = recent.clone();
            loop {
                revisions.splice(
                    0..0,
                    page["history"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|r| r["type"] == "plan")
                        .map(|r| r["plan_revision"].as_u64().unwrap()),
                );
                let Some(cursor) = page["older"].as_str().map(str::to_string) else {
                    break;
                };
                let (status, sent) =
                    fx.get(&format!("/api/sessions/{sid}?history=sent&before={cursor}"));
                assert_eq!(status, 200, "{sent}");
                assert!(sent.get("plan").is_none());
                assert!(sent["sent"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|s| s.as_str().unwrap().starts_with("Question ")));
                let (status, older) = fx.get(&format!(
                    "/api/sessions/{sid}?history=recent&before={cursor}"
                ));
                assert_eq!(status, 200);
                assert!(older.get("state").is_none());
                assert!(older.get("plan").is_none());
                assert_eq!(older["older"], sent["older"]);
                page = older;
            }
            assert_eq!(revisions, (1..=40).collect::<Vec<_>>());
            let (_, full) = fx.get(&format!("/api/sessions/{sid}"));
            assert_eq!(full["plan"], recent["plan"]);
            assert_eq!(
                full["history"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|r| r["type"] == "plan")
                    .count(),
                40
            );
        }

        #[test]
        fn plan_http_old_sessions_and_other_sessions_do_not_inherit_plan_or_bypass_auth() {
            let fx = fixture("plan-http-permissions");
            let a = fx.create_session();
            let b = fx.create_session();
            let ctl = fx.server.hub().controller(&a).unwrap();
            ctl.emit(obj(json!({"type":"plan_updated","plan_revision":1,"plan_touched":true,"plan":{"plan_id":"plan-0123456789abcdef0123456789abcdef","revision":1,"turn_id":null,"updated_at_ms":1,"steps":[{"id":"private","title":"only-session-a","status":"pending"}],"counts":{"pending":1,"in_progress":0,"completed":0,"total":1}}})));
            for query in ["", "?history=recent"] {
                let (status, body) = fx.get(&format!("/api/sessions/{b}{query}"));
                assert_eq!(status, 200);
                for value in [&body, &body["state"]] {
                    for key in ["plan", "plan_revision", "plan_touched"] {
                        assert!(
                            value.get(key).is_none(),
                            "old session invented {key}: {body}"
                        );
                    }
                }
                assert!(!body.to_string().contains("only-session-a"));
            }
            let mut stream = PlanEventStream::open(&fx, &b, "?after=0", None);
            let hello = stream.next();
            assert!(hello["state"].get("plan_touched").is_none());
            assert!(!hello.to_string().contains("only-session-a"));
            let (_, ticket) = fx.get(&format!("/api/ticket?scope=/api/sessions/{a}/"));
            let ticket = ticket["ticket"].as_str().unwrap();
            for sid in [&a, &b] {
                for suffix in ["", "?history=recent", "/events?after=0", "/export"] {
                    let path = format!("/api/sessions/{sid}{suffix}");
                    for headers in [vec![], vec![("Authorization", "Bearer wrong")]] {
                        let (status, _, body) = fx.request("GET", &path, &headers, None);
                        assert_eq!(status, 403, "{path}");
                        assert!(!String::from_utf8_lossy(&body).contains("only-session-a"));
                    }
                    // Existing session-scoped tickets intentionally authorize
                    // EventSource, but must never authorize another session.
                    if sid == &a && suffix.starts_with("/events") {
                        continue;
                    }
                    let sep = if path.contains('?') { '&' } else { '?' };
                    let (status, _, _) =
                        fx.request("GET", &format!("{path}{sep}ticket={ticket}"), &[], None);
                    assert_eq!(
                        status, 403,
                        "asset ticket must not authorize plan reads: {path}"
                    );
                }
            }
            let mut own_events =
                PlanEventStream::open_with_auth(&fx, &a, &format!("?ticket={ticket}"), None, None);
            let own_hello = own_events.next();
            assert_eq!(
                own_hello["state"]["plan"]["steps"][0]["title"],
                "only-session-a"
            );
        }
    }
}
