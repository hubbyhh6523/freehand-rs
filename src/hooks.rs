//! hooks.py port (Phase 2 data layer slice): human-side lifecycle hooks, configured only in
//! ~/.freehand/config.json (never from a repository).
//!
//! Hooks let the person wire notifications, audit logs or policy checks without changing the
//! model's tools or prompt:
//!
//!     {"hooks": {
//!         "pre_bash":  [{"command": "~/.freehand/hooks/check.sh", "timeout_s": 10}],
//!         "post_bash": ["~/.freehand/hooks/log.sh"],
//!         "post_turn": ["~/.freehand/hooks/notify.sh"]
//!     }}
//!
//! Each hook receives a JSON event object on stdin. A non-zero exit from `pre_bash` blocks the
//! command and returns its stderr (or stdout) to the model as the refusal reason; other hooks are
//! observational and never fail a turn. Freehand waits for the hook command itself; processes it
//! starts in the background keep running after it exits.
//!
//! The status-line command (`status_line` or `footer_command` in the same file) prints one line
//! shown above the terminal footer; the model never sees it.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::session;

pub const EVENTS: [&str; 4] = ["on_session_start", "pre_bash", "post_bash", "post_turn"];
pub const DEFAULT_TIMEOUT_S: f64 = 15.0;
pub const DEFAULT_FOOTER_TIMEOUT_S: f64 = 5.0;
pub const MAX_TIMEOUT_S: f64 = 120.0;

/// `max(minimum, min(float(raw), MAX_TIMEOUT_S))`, or *default* where `float()` would raise.
fn clamp_timeout(raw: Option<&Value>, default: f64, minimum: f64) -> f64 {
    match raw.and_then(py_float) {
        Some(value) => py_max(minimum, py_min(value, MAX_TIMEOUT_S)),
        None => default,
    }
}

/// Hook specs for *event* from user config.json: [{"command": str, "timeout_s": float}, ...].
pub fn configured(event: &str) -> Vec<Map<String, Value>> {
    configured_from(&session::load_settings(), event)
}

fn configured_from(settings: &Map<String, Value>, event: &str) -> Vec<Map<String, Value>> {
    let Some(Value::Object(raw)) = settings.get("hooks") else {
        return Vec::new();
    };
    let entries: Vec<&Value> = match raw.get(event) {
        Some(v @ (Value::String(_) | Value::Object(_))) => vec![v],
        Some(Value::Array(items)) => items.iter().collect(),
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in entries {
        match item {
            Value::String(s) if !s.trim().is_empty() => {
                out.push(spec(s.trim(), DEFAULT_TIMEOUT_S));
            }
            Value::Object(obj) => {
                if let Some(Value::String(command)) = obj.get("command") {
                    if !command.trim().is_empty() {
                        let t = clamp_timeout(obj.get("timeout_s"), DEFAULT_TIMEOUT_S, 1.0);
                        out.push(spec(command.trim(), t));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn spec(command: &str, timeout_s: f64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("command".into(), Value::String(command.to_string()));
    m.insert(
        "timeout_s".into(),
        serde_json::Number::from_f64(timeout_s).map_or(Value::Null, Value::Number),
    );
    m
}

/// One user status-line command.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusLineSpec {
    pub command: String,
    pub timeout_s: f64,
    pub refresh_s: Option<f64>,
}

/// A status-line setting: a command string, or `{"command": ..., "timeout_s": ...,
/// "refresh_s": ...}`. Anything else — the boolean `status_line` of a session's own
/// config.json among it — names no command.
fn command_spec(raw: Option<&Value>) -> Option<StatusLineSpec> {
    match raw {
        Some(Value::String(command)) if !command.trim().is_empty() => Some(StatusLineSpec {
            command: command.trim().to_string(),
            timeout_s: DEFAULT_FOOTER_TIMEOUT_S,
            refresh_s: None,
        }),
        Some(Value::Object(obj)) => {
            let command = obj.get("command").and_then(Value::as_str)?;
            if command.trim().is_empty() {
                return None;
            }
            let timeout_s = clamp_timeout(obj.get("timeout_s"), DEFAULT_FOOTER_TIMEOUT_S, 0.1);
            // A positive refresh_s refreshes while idle, at least once a second; zero,
            // negative or unreadable means events only.
            let refresh_s = obj
                .get("refresh_s")
                .filter(|v| !v.is_null())
                .and_then(py_float)
                .filter(|v| *v > 0.0)
                .map(|v| py_max(1.0, v));
            Some(StatusLineSpec {
                command: command.trim().to_string(),
                timeout_s,
                refresh_s,
            })
        }
        _ => None,
    }
}

/// The user status-line command from config.json: the `status_line` string or object, or
/// `footer_command` as its alias. `status_line` also has an older boolean meaning (the
/// model-visible status note in a session's own config.json), which this ignores.
pub fn status_line_command() -> Option<StatusLineSpec> {
    status_line_command_from(&session::load_settings())
}

fn status_line_command_from(settings: &Map<String, Value>) -> Option<StatusLineSpec> {
    command_spec(settings.get("status_line"))
        .or_else(|| command_spec(settings.get("footer_command")))
}

/// Python `float(value)`, or None where it raises TypeError/ValueError.
fn py_float(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(*b)),
        Value::String(s) => {
            // float() accepts surrounding whitespace, signs, inf/infinity/nan (any case) and
            // underscores between digits.
            let t = s.trim().replace('_', "");
            match t.to_ascii_lowercase().as_str() {
                "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
                "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
                "nan" | "+nan" | "-nan" => Some(f64::NAN),
                _ => t.parse::<f64>().ok(),
            }
        }
        _ => None,
    }
}

/// Python `min(a, b)` (the first argument wins ties and NaN comparisons).
fn py_min(a: f64, b: f64) -> f64 {
    if b < a {
        b
    } else {
        a
    }
}

/// Python `max(a, b)`.
fn py_max(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// Read up to 64 KiB from a temporary file stream.
fn read_stream(stream: &mut std::fs::File, strip: bool) -> String {
    let text = (|| {
        stream.seek(SeekFrom::Start(0)).ok()?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut filled = 0;
        while filled < buf.len() {
            match stream.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return None,
            }
        }
        buf.truncate(filled);
        Some(String::from_utf8_lossy(&buf).into_owned())
    })()
    .unwrap_or_default();
    if strip {
        text.trim().to_string()
    } else {
        text
    }
}

/// Run all configured hooks for *event*. When *blocking* is True, the first non-zero exit
/// returns its reason.
pub fn run_event(
    event: &str,
    payload: &Map<String, Value>,
    cwd: Option<&Path>,
    blocking: bool,
) -> Option<String> {
    run_specs(&configured(event), event, payload, cwd, blocking)
}

fn run_specs(
    specs: &[Map<String, Value>],
    event: &str,
    payload: &Map<String, Value>,
    cwd: Option<&Path>,
    blocking: bool,
) -> Option<String> {
    if specs.is_empty() {
        return None;
    }
    // {"event": event, **payload}: a payload "event" replaces the value, keeping its place.
    let mut body_map = Map::new();
    body_map.insert("event".into(), Value::String(event.to_string()));
    for (k, v) in payload {
        body_map.insert(k.clone(), v.clone());
    }
    for spec in specs {
        let command = spec
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let timeout_s = spec
            .get("timeout_s")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_TIMEOUT_S);
        match run_shell_json(command, &body_map, cwd, timeout_s) {
            Ok((returncode, out, err)) => {
                if blocking && returncode != 0 {
                    // The refusal reason: stderr if it has anything, else stdout.
                    let reason = if err.is_empty() {
                        out.trim().to_string()
                    } else {
                        err
                    };
                    let reason: String = reason.chars().take(1000).collect();
                    return Some(if reason.is_empty() {
                        format!("hook exited with status {returncode}")
                    } else {
                        reason
                    });
                }
            }
            Err(RunFail::TimedOut) => {
                if blocking {
                    return Some(format!("hook timed out after {}s", py_g(timeout_s)));
                }
            }
            Err(RunFail::CouldNotRun(exc)) => {
                if blocking {
                    return Some(format!("hook could not run ({exc})"));
                }
            }
        }
    }
    None
}

enum RunFail {
    TimedOut,
    CouldNotRun(String),
}

/// Run *command* in a shell with *payload* as JSON on stdin, through temporary files so
/// background children never stall EOF: the exit code, stdout as written (64 KiB at most)
/// and stderr stripped.
fn run_shell_json(
    command: &str,
    payload: &Map<String, Value>,
    cwd: Option<&Path>,
    timeout_s: f64,
) -> Result<(i32, String, String), RunFail> {
    let body = format!("{}\n", json_dumps_py(&Value::Object(payload.clone())));
    // Files, not pipes: waiting on captured pipes waits for EOF, which a background process the
    // hook started keeps open long after the hook itself exited, so the hook would be waited on
    // until its timeout.
    let mut stdin = match tempfile() {
        Ok(f) => f,
        Err(exc) => return Err(RunFail::CouldNotRun(py_os_error(&exc))),
    };
    let stdout = match tempfile() {
        Ok(f) => f,
        Err(exc) => return Err(RunFail::CouldNotRun(py_os_error(&exc))),
    };
    let stderr = match tempfile() {
        Ok(f) => f,
        Err(exc) => return Err(RunFail::CouldNotRun(py_os_error(&exc))),
    };
    let written = stdin
        .write_all(body.as_bytes())
        .and_then(|()| stdin.seek(SeekFrom::Start(0)).map(|_| ()));
    if let Err(exc) = written {
        return Err(RunFail::CouldNotRun(py_os_error(&exc)));
    }
    let (out_clone, err_clone) = match (stdout.try_clone(), stderr.try_clone()) {
        (Ok(o), Ok(e)) => (o, e),
        _ => {
            return Err(RunFail::CouldNotRun(
                "could not clone temporary file".into(),
            ))
        }
    };
    let mut cmd = shell_command(command);
    crate::osutil::no_window(&mut cmd);
    cmd.stdin(Stdio::from(stdin))
        .stdout(Stdio::from(out_clone))
        .stderr(Stdio::from(err_clone));
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(exc) => return Err(RunFail::CouldNotRun(py_os_error(&exc))),
    };
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.0));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    // subprocess.run(timeout=...) kills the hook itself and waits for it;
                    // anything it started in the background keeps running.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RunFail::TimedOut);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(exc) => return Err(RunFail::CouldNotRun(py_os_error(&exc))),
        }
    };
    let mut stdout = stdout;
    let mut stderr = stderr;
    Ok((
        exit_code(&status),
        read_stream(&mut stdout, false),
        read_stream(&mut stderr, true),
    ))
}

/// `subprocess.run(command, shell=True)`: /bin/sh -c on POSIX, %COMSPEC% /c on Windows.
fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let shell = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
        let mut cmd = Command::new(shell);
        cmd.arg("/c").arg(command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

/// Python's returncode: the exit status, or -signal when killed by one.
fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -signal;
        }
    }
    -1
}

/// An anonymous temporary file, as `tempfile.TemporaryFile()` (unlinked where the OS allows).
fn tempfile() -> std::io::Result<std::fs::File> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir();
    for _ in 0..100 {
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!(".freehand-hook-{}-{n}", std::process::id()));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                // Unlink at once on POSIX so nothing is left behind. On Windows the named file
                // stays in the temp directory (unique name; left to the OS temp cleanup).
                #[cfg(unix)]
                let _ = std::fs::remove_file(&path);
                return Ok(file);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no unique temporary file name",
    ))
}

/// `str(OSError)` as Python prints it: "[Errno N] message".
fn py_os_error(exc: &std::io::Error) -> String {
    match exc.raw_os_error() {
        Some(errno) => {
            let text = exc.to_string();
            let message = text.split(" (os error").next().unwrap_or(&text);
            format!("[Errno {errno}] {message}")
        }
        None => exc.to_string(),
    }
}

/// Run the status-line command once and return its first stdout line on exit 0, else None.
/// A non-zero exit, a timeout or empty output shows nothing and never fails a turn.
pub fn run_status_line_command(
    spec: &StatusLineSpec,
    payload: &Map<String, Value>,
    cwd: Option<&Path>,
) -> Option<String> {
    let (returncode, out, _) = run_shell_json(&spec.command, payload, cwd, spec.timeout_s).ok()?;
    if returncode != 0 {
        return None;
    }
    // The first line only, as Claude Code and Copilot CLI status-line commands show it.
    let first = out.replace('\r', "");
    let first = first.split('\n').next().unwrap_or_default();
    if first.trim().is_empty() {
        None
    } else {
        Some(first.to_string())
    }
}

/// Run the user's status-line command asynchronously: never blocks typing, clears on
/// failure, refreshes while idle. Clones share the one worker.
#[derive(Clone)]
pub struct StatusLineCommand {
    inner: Arc<StatusLineInner>,
}

struct StatusLineInner {
    payload_fn: Box<dyn Fn() -> Map<String, Value> + Send + Sync>,
    spec_fn: Box<dyn Fn() -> Option<StatusLineSpec> + Send + Sync>,
    cwd: Option<PathBuf>,
    on_update: Box<dyn Fn() + Send + Sync>,
    idle: Box<dyn Fn() -> bool + Send + Sync>,
    line: Mutex<Option<String>>,
    state: Mutex<StatusLineState>,
    cond: Condvar,
}

#[derive(Default)]
struct StatusLineState {
    pending: bool,
    closed: bool,
    running: bool,
}

impl StatusLineCommand {
    pub fn new(
        payload_fn: impl Fn() -> Map<String, Value> + Send + Sync + 'static,
        cwd: Option<PathBuf>,
        on_update: impl Fn() + Send + Sync + 'static,
        idle: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self::with_spec_fn(payload_fn, status_line_command, cwd, on_update, idle)
    }

    fn with_spec_fn(
        payload_fn: impl Fn() -> Map<String, Value> + Send + Sync + 'static,
        spec_fn: impl Fn() -> Option<StatusLineSpec> + Send + Sync + 'static,
        cwd: Option<PathBuf>,
        on_update: impl Fn() + Send + Sync + 'static,
        idle: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        StatusLineCommand {
            inner: Arc::new(StatusLineInner {
                payload_fn: Box::new(payload_fn),
                spec_fn: Box::new(spec_fn),
                cwd,
                on_update: Box::new(on_update),
                idle: Box::new(idle),
                line: Mutex::new(None),
                state: Mutex::new(StatusLineState::default()),
                cond: Condvar::new(),
            }),
        }
    }

    /// The latest line the command produced (safe to call while drawing).
    pub fn line(&self) -> Option<String> {
        self.inner.line.lock().unwrap().clone()
    }

    /// Schedule a background run (or wake the refresh worker) if a status-line command is
    /// configured; the configuration is re-read on every trigger and every run. Triggers
    /// while a run is going or waiting merge into one more run.
    pub fn trigger(&self) {
        if (self.inner.spec_fn)().is_none() {
            self.set_line(None);
            return;
        }
        let spawn = {
            let mut state = self.inner.state.lock().unwrap();
            if state.closed {
                return;
            }
            state.pending = true;
            if state.running {
                false
            } else {
                state.running = true;
                true
            }
        };
        if spawn {
            let inner = self.inner.clone();
            let spawned = std::thread::Builder::new()
                .name("freehand-status-line".to_string())
                .spawn(move || run_status_worker(&inner));
            if spawned.is_err() {
                let mut state = self.inner.state.lock().unwrap();
                state.running = false;
                state.pending = false;
            }
        } else {
            self.inner.cond.notify_all();
        }
    }

    /// Stop any background refresh loop.
    pub fn close(&self) {
        self.inner.state.lock().unwrap().closed = true;
        self.inner.cond.notify_all();
    }

    fn set_line(&self, line: Option<String>) {
        set_status_line(&self.inner, line);
    }
}

fn set_status_line(inner: &StatusLineInner, line: Option<String>) {
    let changed = {
        let mut held = inner.line.lock().unwrap();
        let changed = *held != line;
        *held = line;
        changed
    };
    if changed {
        (inner.on_update)();
    }
}

fn run_status_worker(inner: &Arc<StatusLineInner>) {
    loop {
        {
            let mut state = inner.state.lock().unwrap();
            if state.closed {
                state.running = false;
                return;
            }
            state.pending = false;
        }
        let Some(spec) = (inner.spec_fn)() else {
            set_status_line(inner, None);
            let mut state = inner.state.lock().unwrap();
            if state.pending && !state.closed {
                continue;
            }
            state.running = false;
            return;
        };
        // A broken payload never fails a turn.
        let payload =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (inner.payload_fn)()))
                .unwrap_or_default();
        set_status_line(
            inner,
            run_status_line_command(&spec, &payload, inner.cwd.as_deref()),
        );
        if !wait_next_status(inner, &spec) {
            return;
        }
    }
}

/// Wait for the next trigger or refresh tick; true when a run should follow, false to stop
/// the worker. A refresh tick that falls due during a turn waits for the session to be idle.
fn wait_next_status(inner: &StatusLineInner, spec: &StatusLineSpec) -> bool {
    let mut deadline: Option<Instant> = None;
    let mut state = inner.state.lock().unwrap();
    loop {
        if state.closed {
            state.running = false;
            return false;
        }
        if state.pending {
            return true;
        }
        let Some(refresh_s) = spec.refresh_s else {
            state = inner.cond.wait(state).unwrap();
            continue;
        };
        let now = Instant::now();
        let deadline = *deadline.get_or_insert_with(|| {
            // A refresh_s past a year (or infinite) is, in practice, never.
            now + Duration::from_secs_f64(refresh_s.min(365.0 * 86400.0))
        });
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            if (inner.idle)() {
                return true;
            }
            state = inner
                .cond
                .wait_timeout(state, Duration::from_millis(500))
                .unwrap()
                .0;
        } else {
            state = inner
                .cond
                .wait_timeout(state, remaining.min(Duration::from_millis(500)))
                .unwrap()
                .0;
        }
    }
}

/// Wire user hooks onto *agent* without making runtime/ depend on hooks.py.
pub fn attach(agent: &mut crate::agent::Agent, session_dir: &Path, cwd: &Path) {
    let sid = session_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cwd_buf: PathBuf = cwd.to_path_buf();
    {
        let sid = sid.clone();
        let cwd = cwd_buf.clone();
        agent.pre_bash_hook = Some(Box::new(move |command: &str| {
            let mut payload = Map::new();
            payload.insert("session".into(), Value::String(sid.clone()));
            payload.insert(
                "cwd".into(),
                Value::String(cwd.to_string_lossy().into_owned()),
            );
            payload.insert("command".into(), Value::String(command.to_string()));
            run_event("pre_bash", &payload, Some(&cwd), true)
        }));
    }
    {
        let sid = sid.clone();
        let cwd = cwd_buf.clone();
        agent.post_bash_hook = Some(Box::new(
            move |command: &str, exit_code: i32, duration_s: f64| {
                let mut payload = Map::new();
                payload.insert("session".into(), Value::String(sid.clone()));
                payload.insert(
                    "cwd".into(),
                    Value::String(cwd.to_string_lossy().into_owned()),
                );
                payload.insert("command".into(), Value::String(command.to_string()));
                payload.insert("exit_code".into(), Value::from(exit_code));
                // round(duration_s, 3): half-even, as Python.
                let rounded = (duration_s * 1000.0).round_ties_even() / 1000.0;
                payload.insert(
                    "duration_s".into(),
                    serde_json::Number::from_f64(rounded).map_or(Value::Null, Value::Number),
                );
                run_event("post_bash", &payload, Some(&cwd), false);
            },
        ));
    }
    let mut payload = Map::new();
    payload.insert("session".into(), Value::String(sid));
    payload.insert(
        "cwd".into(),
        Value::String(cwd_buf.to_string_lossy().into_owned()),
    );
    run_event("on_session_start", &payload, Some(&cwd_buf), false);
}

/// `json.dumps(value, ensure_ascii=False)` with default separators (", ", ": ").
fn json_dumps_py(v: &Value) -> String {
    let mut out = String::new();
    write_json_py(v, &mut out);
    out
}

fn write_json_py(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&py_number(n)),
        Value::String(s) => write_json_string_py(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_json_py(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_json_string_py(k, out);
                out.push_str(": ");
                write_json_py(item, out);
            }
            out.push('}');
        }
    }
}

fn write_json_string_py(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A JSON number as Python's json encoder writes it (floats via repr).
fn py_number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    match n.as_f64() {
        Some(f) => py_float_repr(f),
        None => n.to_string(),
    }
}

/// Python `repr(float)` (shortest round-trip; scientific outside [1e-4, 1e16)).
fn py_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    let exp = value.abs().log10().floor() as i32;
    if (-4..16).contains(&exp) {
        let text = format!("{value}");
        if text.contains('.') || text.contains('e') {
            text
        } else {
            format!("{text}.0")
        }
    } else {
        // Rust {:e} is shortest too: "1e20", "1.5e-7"; Python pads the exponent: "1e+20".
        let text = format!("{value:e}");
        match text.split_once('e') {
            Some((mantissa, exponent)) => {
                let exponent: i32 = exponent.parse().unwrap_or(0);
                format!("{mantissa}e{exponent:+03}")
            }
            None => text,
        }
    }
}

/// Python `f"{value:g}"` (6 significant digits).
fn py_g(value: f64) -> String {
    if value == value.trunc() && value.abs() < 1e16 {
        return format!("{}", value as i64);
    }
    let text = format!("{value:.6}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(v: Value) -> Map<String, Value> {
        match v {
            Value::Object(m) => m,
            _ => Map::new(),
        }
    }

    fn specs(command: &str, timeout_s: f64) -> Vec<Map<String, Value>> {
        vec![spec(command, timeout_s)]
    }

    fn payload(command: &str) -> Map<String, Value> {
        settings(json!({"command": command}))
    }

    #[test]
    fn configured_reads_strings_dicts_and_clamps_timeouts() {
        let s = settings(json!({"hooks": {
            "pre_bash": ["  check.sh  ", {"command": "slow.sh", "timeout_s": 999},
                         {"command": "bad.sh", "timeout_s": "soon"}, {"command": "  "},
                         {"timeout_s": 5}, 42, ""],
            "post_bash": "log.sh",
            "post_turn": {"command": "notify.sh", "timeout_s": 0},
        }}));
        let pre = configured_from(&s, "pre_bash");
        assert_eq!(pre.len(), 3);
        assert_eq!(pre[0]["command"], json!("check.sh"));
        assert_eq!(pre[0]["timeout_s"], json!(15.0));
        assert_eq!(pre[1]["timeout_s"], json!(120.0));
        assert_eq!(pre[2]["timeout_s"], json!(15.0));
        assert_eq!(configured_from(&s, "post_bash").len(), 1);
        assert_eq!(configured_from(&s, "post_turn")[0]["timeout_s"], json!(1.0));
        assert!(configured_from(&s, "on_session_start").is_empty());
        assert!(configured_from(&settings(json!({})), "pre_bash").is_empty());
        assert!(configured_from(&settings(json!({"hooks": []})), "pre_bash").is_empty());
        assert!(
            configured_from(&settings(json!({"hooks": {"pre_bash": 3}})), "pre_bash").is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_blocking_hook_reason_comes_from_stderr_then_stdout() {
        // test_hardening.py: refused on stdout when stderr is silent.
        let dir = std::env::temp_dir().join(format!("fh-hooks-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("refuse.py");
        std::fs::write(
            &script,
            "import sys\nprint('refused on stdout')\nsys.exit(1)\n",
        )
        .unwrap();
        let cmd = format!("python3 {}", script.display());
        assert_eq!(
            run_specs(
                &specs(&cmd, 5.0),
                "pre_bash",
                &payload("echo hi"),
                None,
                true
            )
            .as_deref(),
            Some("refused on stdout")
        );
        std::fs::write(
            &script,
            "import sys\nprint('out')\nprint('blocked by policy', file=sys.stderr)\nsys.exit(2)\n",
        )
        .unwrap();
        assert_eq!(
            run_specs(
                &specs(&cmd, 5.0),
                "pre_bash",
                &payload("echo hi"),
                None,
                true
            )
            .as_deref(),
            Some("blocked by policy")
        );
        // Silent refusal: the status is the reason; observational hooks never refuse.
        assert_eq!(
            run_specs(&specs("exit 3", 5.0), "pre_bash", &payload("x"), None, true).as_deref(),
            Some("hook exited with status 3")
        );
        assert_eq!(
            run_specs(
                &specs("exit 3", 5.0),
                "post_turn",
                &payload("x"),
                None,
                false
            ),
            None
        );
        assert_eq!(
            run_specs(&specs("exit 0", 5.0), "pre_bash", &payload("x"), None, true),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_that_starts_a_background_process_returns_at_once() {
        // test_hardening.py (blocking and observational variants).
        let pid_file = std::env::temp_dir().join(format!("fh-hook-pid-{}", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);
        let cmd = format!("sleep 30 & echo $! > {}", pid_file.display());
        for (event, blocking) in [("pre_bash", true), ("post_turn", false)] {
            let started = Instant::now();
            assert_eq!(
                run_specs(
                    &specs(&cmd, 6.0),
                    event,
                    &payload("echo hi"),
                    None,
                    blocking
                ),
                None
            );
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "the hook itself exited at once"
            );
        }
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let _ = std::fs::remove_file(&pid_file);
    }

    #[cfg(unix)]
    #[test]
    fn a_blocking_hook_that_never_reads_stdin_returns_promptly_with_a_large_event() {
        let started = Instant::now();
        let big = payload(&"x".repeat(1_000_000));
        assert_eq!(
            run_specs(&specs("exit 0", 5.0), "pre_bash", &big, None, true),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_blocking_hook_refuses_with_its_timeout() {
        assert_eq!(
            run_specs(
                &specs("sleep 30", 0.2),
                "pre_bash",
                &payload("x"),
                None,
                true
            )
            .as_deref(),
            Some("hook timed out after 0.2s")
        );
        assert_eq!(
            run_specs(
                &specs("sleep 30", 0.2),
                "post_turn",
                &payload("x"),
                None,
                false
            ),
            None
        );
    }

    #[test]
    fn status_line_config_parsing() {
        let spec = |v: Value| status_line_command_from(&settings(v));
        assert_eq!(spec(json!({})), None);
        assert_eq!(
            spec(json!({"status_line": "  echo hi  "})),
            Some(StatusLineSpec {
                command: "echo hi".into(),
                timeout_s: DEFAULT_FOOTER_TIMEOUT_S,
                refresh_s: None,
            })
        );
        assert_eq!(
            spec(
                json!({"status_line": {"command": "python3 line.py", "timeout_s": 2.5,
                                         "refresh_s": 30}})
            ),
            Some(StatusLineSpec {
                command: "python3 line.py".into(),
                timeout_s: 2.5,
                refresh_s: Some(30.0),
            })
        );
        assert_eq!(spec(json!({"status_line": {"command": "   "}})), None);
        assert_eq!(
            spec(
                json!({"status_line": {"command": "echo ok", "timeout_s": "bad",
                                         "refresh_s": -5}})
            ),
            Some(StatusLineSpec {
                command: "echo ok".into(),
                timeout_s: DEFAULT_FOOTER_TIMEOUT_S,
                refresh_s: None,
            })
        );
        // The boolean status_line of a session's own config is not a command.
        assert_eq!(spec(json!({"status_line": true})), None);
        // footer_command stays accepted as the alias, and timeout clamps to [0.1, 120].
        assert_eq!(
            spec(json!({"status_line": null,
                        "footer_command": {"command": "echo legacy", "timeout_s": 1.0}}))
            .unwrap()
            .command,
            "echo legacy"
        );
        for (raw, expected) in [(0.0, 0.1), (0.05, 0.1), (999.0, 120.0)] {
            assert_eq!(
                spec(json!({"status_line": {"command": "echo ok", "timeout_s": raw}}))
                    .unwrap()
                    .timeout_s,
                expected
            );
        }
        // A periodic refresh has a one-second floor, under either name.
        for key in ["footer_command", "status_line"] {
            for (raw, expected) in [
                (json!(0.001), Some(1.0)),
                (json!(0), None),
                (json!(-1), None),
                (json!(2.5), Some(2.5)),
                (json!("soon"), None),
            ] {
                let mut settings = Map::new();
                settings.insert(key.into(), json!({"command": "echo ok", "refresh_s": raw}));
                assert_eq!(
                    status_line_command_from(&settings).unwrap().refresh_s,
                    expected,
                    "{key} {raw}"
                );
            }
        }
    }

    #[test]
    fn status_line_settings_do_not_change_existing_hook_timeouts() {
        let s = settings(json!({"hooks": {"post_turn": [
            {"command": "echo ok", "timeout_s": 0},
            {"command": "echo ok", "timeout_s": -5},
            {"command": "echo ok", "timeout_s": 0.2},
            {"command": "echo ok", "timeout_s": 10},
            {"command": "echo ok", "timeout_s": 300},
            {"command": "echo ok", "timeout_s": "invalid"},
        ]}}));
        let timeouts: Vec<Value> = configured_from(&s, "post_turn")
            .iter()
            .map(|spec| spec["timeout_s"].clone())
            .collect();
        assert_eq!(
            timeouts,
            [
                json!(1.0),
                json!(1.0),
                json!(1.0),
                json!(10.0),
                json!(120.0),
                json!(15.0)
            ]
        );
    }

    #[cfg(unix)]
    fn wait_until(mut ready: impl FnMut() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn status_line_takes_the_first_line_and_clears_on_error_or_timeout() {
        let dir = std::env::temp_dir().join(format!("fh-status-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mode_file = dir.join("mode.txt");
        let script = dir.join("line.py");
        std::fs::write(
            &script,
            format!(
                "import json, sys, time\n\
                 from pathlib import Path\n\
                 payload = json.load(sys.stdin)\n\
                 mode = Path({mode:?}).read_text().strip()\n\
                 if mode == 'ok':\n\
                 \x20   print(f\"m={{payload['model']}} tok={{payload['last_context_tokens']}}\")\n\
                 \x20   print('ignored-second-line')\n\
                 elif mode == 'fail':\n\
                 \x20   print('ignored error output')\n\
                 \x20   sys.exit(2)\n\
                 elif mode == 'empty':\n\
                 \x20   print()\n\
                 elif mode == 'slow':\n\
                 \x20   time.sleep(2.0)\n\
                 \x20   print('too late')\n",
                mode = mode_file.to_string_lossy()
            ),
        )
        .unwrap();
        let spec = StatusLineSpec {
            command: format!("python3 {}", script.display()),
            timeout_s: 0.2,
            refresh_s: None,
        };
        let updates = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = updates.clone();
        let runner = StatusLineCommand::with_spec_fn(
            || settings(json!({"model": "gpt-6.1-sol", "last_context_tokens": 1234})),
            move || Some(spec.clone()),
            Some(dir.clone()),
            move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            },
            || true,
        );
        std::fs::write(&mode_file, "ok").unwrap();
        runner.trigger();
        wait_until(
            || runner.line().as_deref() == Some("m=gpt-6.1-sol tok=1234"),
            "initial status line",
        );
        assert_eq!(updates.load(std::sync::atomic::Ordering::Relaxed), 1);

        std::fs::write(&mode_file, "fail").unwrap();
        runner.trigger();
        wait_until(|| runner.line().is_none(), "cleared on non-zero exit");

        std::fs::write(&mode_file, "ok").unwrap();
        runner.trigger();
        wait_until(
            || runner.line().as_deref() == Some("m=gpt-6.1-sol tok=1234"),
            "restored status line",
        );

        std::fs::write(&mode_file, "slow").unwrap();
        let started = Instant::now();
        runner.trigger();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "trigger never blocks on a slow command"
        );
        wait_until(|| runner.line().is_none(), "cleared on timeout");

        std::fs::write(&mode_file, "empty").unwrap();
        runner.trigger();
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(runner.line(), None);
        runner.close();
        // \r goes, the second line never shows, whitespace-only shows nothing.
        let direct = |command: &str| {
            run_status_line_command(
                &StatusLineSpec {
                    command: command.into(),
                    timeout_s: 5.0,
                    refresh_s: None,
                },
                &Map::new(),
                None,
            )
        };
        assert_eq!(direct("printf 'a\\rb\\nsecond\\n'").as_deref(), Some("ab"));
        assert_eq!(direct("printf '  \\n'"), None);
        assert_eq!(direct("exit 3"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn status_line_refreshes_while_idle_and_not_during_a_turn() {
        let dir = std::env::temp_dir().join(format!("fh-status-idle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let counter_file = dir.join("count.txt");
        std::fs::write(&counter_file, "0").unwrap();
        let script = dir.join("tick.py");
        std::fs::write(
            &script,
            format!(
                "from pathlib import Path\n\
                 p = Path({counter:?})\n\
                 n = int(p.read_text()) + 1\n\
                 p.write_text(str(n))\n\
                 print(f'tick-{{n}}')\n",
                counter = counter_file.to_string_lossy()
            ),
        )
        .unwrap();
        let spec = StatusLineSpec {
            command: format!("python3 {}", script.display()),
            timeout_s: 2.0,
            refresh_s: Some(1.0),
        };
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let busy_flag = busy.clone();
        let runner = StatusLineCommand::with_spec_fn(
            || settings(json!({"session": "s"})),
            move || Some(spec.clone()),
            Some(dir.clone()),
            || {},
            move || !busy_flag.load(std::sync::atomic::Ordering::Relaxed),
        );
        runner.trigger();
        wait_until(
            || runner.line().is_some_and(|line| line.starts_with("tick-")),
            "first status line",
        );
        busy.store(true, std::sync::atomic::Ordering::Relaxed);
        let seen = std::fs::read_to_string(&counter_file).unwrap();
        std::thread::sleep(Duration::from_millis(1300));
        assert_eq!(
            std::fs::read_to_string(&counter_file).unwrap(),
            seen,
            "refresh ticks wait while a turn is running"
        );
        busy.store(false, std::sync::atomic::Ordering::Relaxed);
        wait_until(
            || std::fs::read_to_string(&counter_file).unwrap() != seen,
            "refresh after the turn ends",
        );
        runner.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_event_json_reaches_the_hook_on_stdin_in_its_cwd() {
        let dir = std::env::temp_dir().join(format!("fh-hooks-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("events.jsonl");
        let _ = std::fs::remove_file(&log);
        let cmd = format!("cat >> {}", log.display());
        let mut p = Map::new();
        p.insert("session".into(), json!("s1"));
        p.insert("command".into(), json!("echo 中文"));
        assert_eq!(
            run_specs(&specs(&cmd, 5.0), "post_bash", &p, Some(&dir), false),
            None
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "{\"event\": \"post_bash\", \"session\": \"s1\", \"command\": \"echo 中文\"}\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
