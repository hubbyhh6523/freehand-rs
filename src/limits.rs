//! How much of a plan is left, for the services that can say.
//!
//! Parity port of `src/freehand/limits.py` (microsoft/FreeHand main a5e3ebe). One reader per
//! service, keyed by the row ID of `Hub.credentials()`; a reader returns the same shape whatever
//! is behind it, so the page draws every service the same way and a new one is added here only:
//!
//! ```json
//! {"state": "ok", "plan": "plus", "source": "Codex CLI",
//!  "windows": [{"id": "primary", "minutes": 300, "used_percent": 4.0, "resets_at": 1796487151}]}
//! ```
//!
//! or a state that says why there is nothing: "missing" (the program that knows is not
//! installed), "signed_out" or "error", each with a `detail` the page can show. Nothing is
//! estimated: a service without a reader has no row.
//!
//! ChatGPT: the sign-in's own token cannot read the plan's limits (api.openai.com reports none,
//! checked 2026-12-05), but the Codex CLI can, through its app server
//! (`account/rateLimits/read`). So that is asked, when it is installed and signed in; its numbers
//! are those of the account Codex is signed in to.
//!
//! Results stay `serde_json::Value` objects in Python's key order. Where Python raised
//! `OSError`/`ValueError` into the `detail` string, the message is reproduced in Python's
//! `[Errno n] ...` shape as closely as the OS error allows.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::agent;
use crate::auth;

pub const CODEX_TIMEOUT_S: f64 = 15.0;
pub const INSTALL_TIMEOUT_S: f64 = 300.0;
pub const CACHE_S: f64 = 60.0; // the page may be opened often; the service is asked at most this often
pub const CODEX_INSTALL: &str = "npm install -g @openai/codex";
pub const CODEX_LOGIN: &str = "codex login";

fn cache() -> &'static Mutex<HashMap<String, (f64, Value)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (f64, Value)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_cache() -> std::sync::MutexGuard<'static, HashMap<String, (f64, Value)>> {
    cache().lock().unwrap_or_else(|e| e.into_inner())
}

/// Python `str(exc)` for an `OSError`, e.g. `[Errno 2] No such file or directory: 'codex'`.
fn py_os_error(exc: &std::io::Error, filename: Option<&str>) -> String {
    let message = exc.to_string();
    let message = message
        .rsplit_once(" (os error ")
        .map(|(head, _)| head)
        .unwrap_or(&message);
    match (exc.raw_os_error(), filename) {
        (Some(errno), Some(name)) => format!("[Errno {errno}] {message}: '{name}'"),
        (Some(errno), None) => format!("[Errno {errno}] {message}"),
        (None, _) => message.to_string(),
    }
}

/// Python truthiness for a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `str(value or "")`.
fn py_str(v: Option<&Value>) -> String {
    if !truthy(v) {
        return String::new();
    }
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(Value::Number(n)) => py_number_str(n),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Python `str()` of an int/float: floats keep a trailing `.0` when whole.
fn py_number_str(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    let f = n.as_f64().unwrap_or(0.0);
    if f == f.trunc() && f.abs() < 1e16 {
        format!("{f:.1}")
    } else {
        // Python repr uses the shortest round-trip form, as does Rust's Display.
        format!("{f}")
    }
}

/// A JSON number as Python sees it: `bool` is an `int` subclass, so True counts as 1.
fn py_number(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

// Test seam: PATH/HOME overrides for this thread only, so tests never mutate the
// process env other modules' parallel tests spawn git and friends through.
#[cfg(test)]
thread_local! {
    static TEST_ENV: std::cell::RefCell<Option<(std::ffi::OsString, PathBuf)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_env() -> Option<(std::ffi::OsString, PathBuf)> {
    TEST_ENV.with(|env| env.borrow().clone())
}

fn home_dir() -> PathBuf {
    #[cfg(test)]
    if let Some((_, home)) = test_env() {
        return home;
    }
    // Path.home(): $HOME on Unix, %USERPROFILE% on Windows.
    for var in ["HOME", "USERPROFILE"] {
        if let Some(dir) = std::env::var_os(var) {
            if !dir.is_empty() {
                return PathBuf::from(dir);
            }
        }
    }
    PathBuf::new()
}

fn executable(path: &Path) -> bool {
    // shutil.which's _access_check: exists, executable, not a directory.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        if path.is_dir() {
            return false;
        }
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: c_path is a valid NUL-terminated string for the call.
        unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Python `shutil.which(name)` for a bare program name.
fn which(name: &str) -> Option<String> {
    #[cfg(test)]
    let path_var = match test_env() {
        Some((path, _)) => Some(path),
        None => std::env::var_os("PATH"),
    }?;
    #[cfg(not(test))]
    let path_var = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let extensions: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
        .split(';')
        .map(|e| e.to_lowercase())
        .collect();
    #[cfg(not(windows))]
    let extensions: Vec<String> = vec![String::new()];
    for dir in std::env::split_paths(&path_var) {
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        for ext in &extensions {
            let candidate = dir.join(format!("{name}{ext}"));
            if executable(&candidate) {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

pub fn find_codex() -> Option<String> {
    // The Codex CLI: on PATH, or where npm puts global programs, which a server started from the
    // desktop (with the short PATH of a graphical session) would not find by PATH alone.
    if let Some(found) = which("codex") {
        return Some(found);
    }
    let mut places = vec![
        home_dir().join(".local").join("bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(node) = which("node") {
        let real = std::fs::canonicalize(&node).unwrap_or_else(|_| PathBuf::from(&node));
        if let Some(parent) = real.parent() {
            places.insert(0, parent.to_path_buf());
        }
    }
    for place in places {
        let candidate = place.join("codex");
        if executable(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn find_npm() -> Option<String> {
    if let Some(found) = which("npm") {
        return Some(found);
    }
    let node = which("node")?;
    let real = std::fs::canonicalize(&node).unwrap_or_else(|_| PathBuf::from(&node));
    let beside = real.parent()?.join("npm");
    if executable(&beside) {
        Some(beside.to_string_lossy().into_owned())
    } else {
        None
    }
}

/// Run a command capturing both streams, killing it after *timeout* seconds (Python
/// `subprocess.run(..., timeout=...)`): Ok((returncode, stdout, stderr)), or Err(detail) with
/// Python's timeout / OSError wording.
fn run_capture(
    program: &str,
    args: &[&str],
    timeout: f64,
) -> Result<(i32, String, String), RunError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| RunError::Os(py_os_error(&e, Some(program))))?;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(RunError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(RunError::Os(py_os_error(&e, None))),
        }
    };
    let stdout = String::from_utf8_lossy(&out_thread.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_thread.join().unwrap_or_default()).into_owned();
    Ok((status.code().unwrap_or(-1), stdout, stderr))
}

enum RunError {
    Timeout,
    Os(String),
}

pub fn install_codex() -> Value {
    // Install the Codex CLI with npm, as the person asked with the page's button. The command is
    // fixed: nothing the page sends becomes part of it.
    let mut result = Map::new();
    let Some(npm) = find_npm() else {
        result.insert("ok".into(), Value::Bool(false));
        result.insert(
            "detail".into(),
            Value::String("npm was not found. Install Node.js first, then try again.".into()),
        );
        return Value::Object(result);
    };
    let args: Vec<&str> = CODEX_INSTALL.split(' ').skip(1).collect();
    match run_capture(&npm, &args, INSTALL_TIMEOUT_S) {
        Err(RunError::Timeout) => {
            result.insert("ok".into(), Value::Bool(false));
            result.insert(
                "detail".into(),
                Value::String("The installation did not finish in time.".into()),
            );
        }
        Err(RunError::Os(detail)) => {
            result.insert("ok".into(), Value::Bool(false));
            result.insert(
                "detail".into(),
                Value::String(detail.chars().take(300).collect()),
            );
        }
        Ok((returncode, stdout, stderr)) => {
            let text = if !stderr.is_empty() { &stderr } else { &stdout };
            let lines: Vec<&str> = text.trim().lines().collect();
            let tail: String = lines[lines.len().saturating_sub(6)..]
                .join("\n")
                .chars()
                .take(600)
                .collect();
            result.insert(
                "ok".into(),
                Value::Bool(returncode == 0 && find_codex().is_some()),
            );
            result.insert("detail".into(), Value::String(tail));
        }
    }
    Value::Object(result)
}

/// Run an app server over standard input and output (a JSON object a line) and return the reply
/// to each call. Err is the detail Python's `OSError`/`ValueError` would carry.
fn rpc(
    command: &[String],
    calls: &[(&str, Option<Value>)],
    timeout: f64,
) -> Result<Vec<Value>, String> {
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| py_os_error(&e, Some(&command[0])))?;
    let mut stdin = child.stdin.take().expect("stdin piped");
    let stdout = child.stdout.take().expect("stdout piped");
    let child = Arc::new(Mutex::new(child));
    let cancelled = Arc::new(AtomicBool::new(false));
    // a server that never answers must not hold the request
    let timer = {
        let child = Arc::clone(&child);
        let cancelled = Arc::clone(&cancelled);
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs_f64(timeout);
            while Instant::now() < deadline {
                if cancelled.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if !cancelled.load(Ordering::SeqCst) {
                if let Ok(mut child) = child.lock() {
                    let _ = child.kill();
                }
            }
        })
    };
    let outcome = rpc_calls(&mut stdin, stdout, calls);
    cancelled.store(true, Ordering::SeqCst);
    {
        let mut child: std::sync::MutexGuard<'_, Child> =
            child.lock().unwrap_or_else(|e| e.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = timer.join();
    outcome
}

fn rpc_calls(
    stdin: &mut std::process::ChildStdin,
    stdout: std::process::ChildStdout,
    calls: &[(&str, Option<Value>)],
) -> Result<Vec<Value>, String> {
    let mut reader = BufReader::new(stdout);
    let mut send = |obj: &Value| -> Result<(), String> {
        let line = format!("{}\n", serde_json::to_string(obj).unwrap_or_default());
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|e| py_os_error(&e, None))
    };
    let mut reply = |want: i64| -> Result<Value, String> {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => return Err("the app server closed before it answered".to_string()),
                Ok(_) => {}
                Err(e) => return Err(py_os_error(&e, None)),
            }
            let Ok(data) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if data.is_object() && py_number(data.get("id")) == Some(want as f64) {
                return Ok(data);
            }
        }
    };
    let mut initialize = Map::new();
    initialize.insert("id".into(), Value::from(0));
    initialize.insert("method".into(), Value::String("initialize".into()));
    let mut client_info = Map::new();
    client_info.insert("name".into(), Value::String("freehand".into()));
    client_info.insert("title".into(), Value::String("Freehand".into()));
    client_info.insert("version".into(), Value::String(agent::VERSION.into()));
    let mut params = Map::new();
    params.insert("clientInfo".into(), Value::Object(client_info));
    initialize.insert("params".into(), Value::Object(params));
    send(&Value::Object(initialize))?;
    reply(0)?;
    let mut initialized = Map::new();
    initialized.insert("method".into(), Value::String("initialized".into()));
    send(&Value::Object(initialized))?;
    let mut out = Vec::new();
    for (n, (method, params)) in calls.iter().enumerate() {
        let mut call = Map::new();
        call.insert("id".into(), Value::from(n + 1));
        call.insert("method".into(), Value::String(method.to_string()));
        if let Some(params) = params {
            call.insert("params".into(), params.clone());
        }
        send(&Value::Object(call))?;
        out.push(reply(n as i64 + 1)?);
    }
    Ok(out)
}

fn codex_windows(snapshot: &Value) -> Vec<Value> {
    let mut windows = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(w) = snapshot.get(key).filter(|w| w.is_object()) else {
            continue;
        };
        let Some(used) = py_number(w.get("usedPercent")) else {
            continue;
        };
        let resets = py_number(w.get("resetsAt"));
        let minutes = py_number(w.get("windowDurationMins"));
        let mut window = Map::new();
        window.insert("id".into(), Value::String(key.into()));
        window.insert(
            "used_percent".into(),
            serde_json::json!(used.clamp(0.0, 100.0)),
        );
        window.insert(
            "minutes".into(),
            match minutes {
                Some(m) if m > 0.0 => Value::from(m as i64),
                _ => Value::Null,
            },
        );
        window.insert(
            "resets_at".into(),
            match resets {
                Some(r) if r > 0.0 => serde_json::json!(r),
                _ => Value::Null,
            },
        );
        windows.push(Value::Object(window));
    }
    windows
}

pub fn chatgpt() -> Value {
    // The ChatGPT plan's limits as the Codex CLI reports them.
    // "service" is the name ui.service_text gives a session on this plan: how the page pairs the two
    let mut base = Map::new();
    base.insert("source".into(), Value::String("Codex CLI".into()));
    base.insert("manage".into(), Value::String(auth::USAGE_URL.into()));
    base.insert("service".into(), Value::String("ChatGPT plan".into()));
    let Some(codex) = find_codex() else {
        base.insert("state".into(), Value::String("missing".into()));
        base.insert("install".into(), Value::String(CODEX_INSTALL.into()));
        base.insert("login".into(), Value::String(CODEX_LOGIN.into()));
        base.insert("can_install".into(), Value::Bool(find_npm().is_some()));
        return Value::Object(base);
    };
    let mut refresh = Map::new();
    refresh.insert("refreshToken".into(), Value::Bool(true));
    // account/read first: it refreshes a token that has expired since Codex was last used
    let replies = rpc(
        &[codex, "app-server".to_string()],
        &[
            ("account/read", Some(Value::Object(refresh))),
            ("account/rateLimits/read", None),
        ],
        CODEX_TIMEOUT_S,
    );
    let limits = match replies {
        Ok(replies) => replies.into_iter().nth(1).unwrap_or(Value::Null),
        Err(detail) => {
            base.insert("state".into(), Value::String("error".into()));
            base.insert(
                "detail".into(),
                Value::String(detail.chars().take(200).collect()),
            );
            return Value::Object(base);
        }
    };
    if let Some(error) = limits.get("error") {
        let message = if truthy(Some(error)) {
            py_str(error.get("message"))
        } else {
            String::new()
        };
        let lower = message.to_lowercase();
        let signed_out = ["401", "unauthorized", "not logged in", "auth"]
            .iter()
            .any(|word| lower.contains(word));
        base.insert(
            "state".into(),
            Value::String(if signed_out { "signed_out" } else { "error" }.into()),
        );
        base.insert("login".into(), Value::String(CODEX_LOGIN.into()));
        base.insert(
            "detail".into(),
            Value::String(
                message
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect(),
            ),
        );
        return Value::Object(base);
    }
    let result = limits.get("result").cloned().unwrap_or(Value::Null);
    let by_id = result.get("rateLimitsByLimitId");
    let snapshot = by_id
        .and_then(|by_id| by_id.get("codex"))
        .filter(|v| truthy(Some(v)))
        .or_else(|| result.get("rateLimits").filter(|v| truthy(Some(v))))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let windows = codex_windows(&snapshot);
    if windows.is_empty() {
        base.insert("state".into(), Value::String("error".into()));
        base.insert(
            "detail".into(),
            Value::String("Codex returned no limits for this account.".into()),
        );
        return Value::Object(base);
    }
    base.insert("state".into(), Value::String("ok".into()));
    base.insert(
        "plan".into(),
        Value::String(py_str(snapshot.get("planType"))),
    );
    base.insert("windows".into(), Value::Array(windows));
    Value::Object(base)
}

/// Python `READERS`: the services that can report, by row ID.
fn reader(service: &str) -> Option<fn() -> Value> {
    match service {
        "chatgpt" => Some(chatgpt),
        _ => None,
    }
}

/// Python `INSTALLERS`.
fn installer(service: &str) -> Option<fn() -> Value> {
    match service {
        "chatgpt" => Some(install_codex),
        _ => None,
    }
}

pub fn install(service: &str) -> Value {
    // Install the program that reports *service*'s limits, then forget what was read before it
    // was there.
    let Some(installer) = installer(service) else {
        let mut result = Map::new();
        result.insert("ok".into(), Value::Bool(false));
        result.insert(
            "detail".into(),
            Value::String("Nothing to install for this service.".into()),
        );
        return Value::Object(result);
    };
    let result = installer();
    lock_cache().remove(service);
    result
}

pub fn read(service: &str, fresh: bool) -> Option<Value> {
    // The limits of one service, or None when nothing can report them. Cached for a minute
    // unless *fresh*.
    let reader = reader(service)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    {
        let cache = lock_cache();
        if let Some(hit) = cache.get(service) {
            if !fresh && now - hit.0 < CACHE_S {
                return Some(hit.1.clone());
            }
        }
    }
    let mut value = reader();
    if let Value::Object(map) = &mut value {
        map.insert("checked".into(), serde_json::json!(now));
    }
    lock_cache().insert(service.to_string(), (now, value.clone()));
    Some(value)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    // The tests below rewrite PATH/HOME and the module cache: run them one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "freehand-limits-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct EnvGuard;

    impl EnvGuard {
        fn set(path: &Path, home: &Path) -> Self {
            super::TEST_ENV.with(|env| {
                *env.borrow_mut() = Some((path.as_os_str().to_os_string(), home.to_path_buf()))
            });
            EnvGuard
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            super::TEST_ENV.with(|env| *env.borrow_mut() = None);
        }
    }

    /// A scripted Codex stand-in (test_limits.py's FAKE, in shell): notifications arrive between
    /// replies, the rate-limits call gets *reply*.
    fn install_fake_codex(bin: &Path, reply: &Value) {
        std::fs::create_dir_all(bin).unwrap();
        let reply = serde_json::to_string(reply).unwrap();
        let inner = &reply[1..reply.len() - 1]; // the reply object without its braces
        let script = format!(
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
             case \"$line\" in\n\
             *'\"id\"'*)\n\
             id=$(printf %s \"$line\" | sed -n 's/.*\"id\": *\\([0-9]*\\).*/\\1/p')\n\
             case \"$line\" in\n\
             *'account/rateLimits/read'*)\n\
             printf '{{\"id\": %s, {inner}}}\\n' \"$id\" ;;\n\
             *)\n\
             printf '{{\"method\": \"noise\"}}\\n'\n\
             printf '{{\"id\": %s, \"result\": {{}}}}\\n' \"$id\" ;;\n\
             esac ;;\n\
             esac\n\
             done\n"
        );
        let path = bin.join("codex");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn snapshot() -> Value {
        serde_json::json!({
            "limitId": "codex", "planType": "plus",
            "primary": {"usedPercent": 4, "windowDurationMins": 300, "resetsAt": 1796487151},
            "secondary": {"usedPercent": 41.5, "windowDurationMins": 10080, "resetsAt": 1797074431}
        })
    }

    #[test]
    fn chatgpt_limits_come_from_the_codex_app_server() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = temp_dir("codex");
        let bin = tmp.join("bin");
        install_fake_codex(
            &bin,
            &serde_json::json!({"result": {"rateLimits": {}, "rateLimitsByLimitId": {"codex": snapshot()}}}),
        );
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = EnvGuard::set(Path::new(&path), &tmp);
        lock_cache().clear();
        let found = read("chatgpt", false).unwrap();
        assert_eq!(found["state"], "ok");
        assert_eq!(found["plan"], "plus");
        assert_eq!(found["source"], "Codex CLI");
        assert_eq!(found["service"], "ChatGPT plan"); // how the page pairs them
        assert_eq!(
            found["windows"],
            serde_json::json!([
                {"id": "primary", "used_percent": 4.0, "minutes": 300, "resets_at": 1796487151.0},
                {"id": "secondary", "used_percent": 41.5, "minutes": 10080, "resets_at": 1797074431.0}
            ])
        );
        install_fake_codex(
            &bin,
            &serde_json::json!({"error": {"code": -32603, "message": "should not be asked again within the cache time"}}),
        );
        assert_eq!(read("chatgpt", false).unwrap(), found); // cached, not asked again
        assert_eq!(read("chatgpt", true).unwrap()["state"], "error");
        lock_cache().clear();
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn an_expired_codex_sign_in_asks_for_a_login() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = temp_dir("signed-out");
        let bin = tmp.join("bin");
        install_fake_codex(
            &bin,
            &serde_json::json!({"error": {"code": -32603, "message": "failed to fetch codex rate limits: 401 Unauthorized; body=..."}}),
        );
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = EnvGuard::set(Path::new(&path), &tmp);
        lock_cache().clear();
        let found = read("chatgpt", false).unwrap();
        assert_eq!(found["state"], "signed_out");
        assert_eq!(found["login"], "codex login");
        assert!(found.get("windows").is_none());
        lock_cache().clear();
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn without_codex_the_row_says_how_to_get_it() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = temp_dir("missing");
        // an empty PATH and HOME: no codex on PATH, none beside node, none in ~/.local/bin
        let _env = EnvGuard::set(&tmp, &tmp);
        lock_cache().clear();
        let found = read("chatgpt", true).unwrap();
        assert_eq!(found["state"], "missing");
        assert_eq!(found["install"], "npm install -g @openai/codex");
        assert_eq!(found["manage"], "https://chatgpt.com/settings/usage");
        assert_eq!(found["can_install"], false);
        assert!(read("anthropic", false).is_none()); // nothing reports it, so nothing is shown
        lock_cache().clear();
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn install_runs_the_fixed_npm_command_and_forgets_the_cache() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = temp_dir("install");
        let bin = tmp.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = tmp.join("npm.log");
        // "installs" by writing a codex next to itself, and records its arguments
        let npm = format!(
            "#!/bin/sh\nprintf '%s' \"$*\" > '{}'\nprintf '#!/bin/sh\\n' > '{}'\n/bin/chmod 755 '{}'\n",
            log.display(),
            bin.join("codex").display(),
            bin.join("codex").display()
        );
        std::fs::write(bin.join("npm"), npm).unwrap();
        std::fs::set_permissions(bin.join("npm"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let _env = EnvGuard::set(&bin, &tmp);
        lock_cache().clear();
        assert_eq!(read("chatgpt", false).unwrap()["can_install"], true);
        assert_eq!(install("chatgpt; rm -rf ~")["ok"], false);
        assert!(!log.exists());
        assert_eq!(install("chatgpt")["ok"], true);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "install -g @openai/codex"
        );
        assert_eq!(
            find_codex().as_deref(),
            Some(bin.join("codex").to_str().unwrap())
        );
        assert!(!lock_cache().contains_key("chatgpt"));
        lock_cache().clear();
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn codex_windows_clamp_and_skip() {
        let snapshot = serde_json::json!({
            "primary": {"usedPercent": 140, "windowDurationMins": 0, "resetsAt": -5},
            "secondary": {"usedPercent": "lots"}
        });
        assert_eq!(
            codex_windows(&snapshot),
            vec![
                serde_json::json!({"id": "primary", "used_percent": 100.0, "minutes": null, "resets_at": null})
            ]
        );
        assert!(codex_windows(&serde_json::json!({})).is_empty());
        assert_eq!(install("anthropic")["ok"], false);
        assert_eq!(
            install("anthropic")["detail"],
            "Nothing to install for this service."
        );
    }
}
