//! Transport to the optional, out-of-process official Copilot SDK (parity port of
//! `src/freehand/runtime/copilot.py`).
//!
//! The SDK itself stays out of process: a Python adapter (`freehand.copilot_bridge`, from the
//! installed Python package, or `$FREEHAND_COPILOT_PYTHON`'s environment) speaks newline JSON
//! over stdio — one `{"operation": ..., ...}` request line, then notification lines, then a
//! `{"result": ...}` or `{"error": ..., "status": ...}` line. This module owns that
//! subprocess: starting it with BYOK/proxy environment scrubbed, reusing it across requests,
//! restarting it when the cached sign-in changes, killing it on timeout/cancel/error, and
//! releasing it after [`IDLE_SECONDS`] idle so the native runtime's memory goes back.
//!
//! Deviations from the Python original: availability without `$FREEHAND_COPILOT_PYTHON` is
//! probed by running `python3` (Python checked its own interpreter, which the Rust binary
//! does not have), and there is no `atexit` hook — dropping the last [`Bridge`] handle
//! closes the subprocess instead.

use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::auth;

pub const IDLE_SECONDS: f64 = 60.0;
pub const INSTALL: &str =
    "Install Copilot support with Python 3.11+: uv tool install --python 3.12 \"freehand-ai[copilot]\".";

/// A Copilot failure with the HTTP-like status the agent's retry layer reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotError {
    pub message: String,
    pub status: u16,
}

impl CopilotError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        CopilotError {
            message: message.into(),
            status,
        }
    }
}

impl std::fmt::Display for CopilotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CopilotError {}

/// How a bridge request ended without a result: the adapter reported a failure, or the
/// caller's cancel check aborted it (Python's `Cancelled`/`KeyboardInterrupt` propagating).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeError {
    Copilot(CopilotError),
    Aborted,
}

impl From<CopilotError> for BridgeError {
    fn from(e: CopilotError) -> Self {
        BridgeError::Copilot(e)
    }
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BridgeError::Copilot(e) => write!(f, "{e}"),
            BridgeError::Aborted => f.write_str("aborted"),
        }
    }
}

impl std::error::Error for BridgeError {}

/// How the adapter is started (upstream pylaunch.BOOT, f0e2395): `python -m module`
/// puts the working directory first on sys.path, and the adapter runs in the project
/// folder, whose own modules must never be imported in place of Freehand's. Started
/// with `-c` instead, its first act is to drop that entry before anything else is
/// imported. `import sys` and `import runpy` resolve to the interpreter's own modules:
/// sys is built in, and the working directory is off sys.path before runpy is looked up.
pub const BOOT: &str = "import sys\n\
if sys.path and sys.path[0] in ('', '.'):\n\
    del sys.path[0]\n\
module = sys.argv.pop(1)\n\
import runpy\n\
runpy.run_module(module, run_name='__main__', alter_sys=True)\n";

/// The command that runs *module* like `python -m module`, without importing from the
/// working directory.
pub fn module_command(python: &str, module: &str) -> Vec<String> {
    vec![
        python.to_string(),
        "-c".to_string(),
        BOOT.to_string(),
        module.to_string(),
    ]
}

/// *env* without PYTHONPATH entries that would be read relative to the project folder,
/// and with PYTHONUNBUFFERED set (the `-u` the module command no longer carries).
fn child_env(env: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (key, value) in env {
        if key == "PYTHONUNBUFFERED" {
            continue;
        }
        if key == "PYTHONPATH" {
            let kept: Vec<&str> = value
                .split(if cfg!(windows) { ';' } else { ':' })
                .filter(|part| !part.is_empty() && Path::new(part).is_absolute())
                .collect();
            if kept.is_empty() {
                continue;
            }
            out.push((key, kept.join(if cfg!(windows) { ";" } else { ":" })));
        } else {
            out.push((key, value));
        }
    }
    out.push(("PYTHONUNBUFFERED".to_string(), "1".to_string()));
    out
}

fn copilot_python() -> Option<String> {
    std::env::var("FREEHAND_COPILOT_PYTHON")
        .ok()
        .filter(|v| !v.is_empty())
}

/// Whether the SDK adapter can be started: an explicit interpreter, or a `python3` 3.11+
/// with the `copilot` package importable (probed once).
pub fn available() -> bool {
    if copilot_python().is_some() {
        return true;
    }
    static PROBED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PROBED.get_or_init(|| {
        Command::new("python3")
            .args([
                "-c",
                "import importlib.util, sys\n\
                 try:\n    found = importlib.util.find_spec('copilot') is not None\n\
                 except Exception:\n    found = False\n\
                 sys.exit(0 if sys.version_info >= (3, 11) and found else 1)",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// The last known sign-in, display metadata only (`copilot-status.json`).
pub fn cached_status() -> Map<String, Value> {
    cached_status_at(&auth::home())
}

fn cached_status_at(home: &Path) -> Map<String, Value> {
    std::fs::read_to_string(home.join("copilot-status.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

/// Remember the sign-in's display metadata. Only that lives here; credentials remain in the
/// official runtime's credential store.
pub fn remember(status: &Value) {
    remember_at(&auth::home(), status)
}

fn remember_at(home: &Path, status: &Value) {
    let data = json!({
        "authenticated": status.get("authenticated").and_then(Value::as_bool).unwrap_or(false),
        "login": status.get("login").and_then(Value::as_str).unwrap_or(""),
    });
    let path = home.join("copilot-status.json");
    let _ = std::fs::create_dir_all(home);
    let temp = home.join(format!(
        "copilot-status.{}.{:?}.tmp",
        std::process::id(),
        std::thread::current().id()
    ));
    if std::fs::write(&temp, data.to_string()).is_ok() {
        let _ = std::fs::rename(&temp, &path);
    }
    let _ = std::fs::remove_file(&temp);
}

/// Where the official runtime keeps a device-code sign-in. Freehand starts it with its system
/// keychain turned off, so the sign-in is a file here and the person is asked before one is
/// written.
pub fn storage() -> PathBuf {
    auth::home().join("copilot-sdk")
}

pub fn storage_notice() -> String {
    format!(
        "Freehand runs the official Copilot runtime with its system keychain turned off, so \
         your GitHub sign-in is kept in a file under {} instead of the keychain.",
        storage().display()
    )
}

/// Whether a Copilot call can be made: the SDK is there and a sign-in or token is present.
pub fn ready() -> bool {
    ready_from(
        available(),
        &cached_status(),
        ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"]
            .iter()
            .any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty())),
    )
}

fn ready_from(available: bool, cached: &Map<String, Value>, env_token: bool) -> bool {
    available
        && (cached
            .get("authenticated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || env_token)
}

/// How a [`Bridge`] starts its adapter; the defaults are the production ones, tests point
/// the command at a fake bridge script in a temporary directory.
#[derive(Clone)]
pub struct BridgeConfig {
    pub command: Vec<String>,
    pub home: PathBuf,
    pub idle_seconds: f64,
    /// `None` probes with [`available`]; tests force it.
    pub available: Option<bool>,
    /// Extra environment for the child, applied before the BYOK scrub.
    pub extra_env: Vec<(String, String)>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        let python = copilot_python().unwrap_or_else(|| "python3".to_string());
        BridgeConfig {
            command: module_command(&python, "freehand.copilot_bridge"),
            home: auth::home(),
            idle_seconds: IDLE_SECONDS,
            available: None,
            extra_env: Vec::new(),
        }
    }
}

struct Inner {
    process: Option<Child>,
    stdin: Option<Arc<Mutex<ChildStdin>>>,
    events: Option<mpsc::Receiver<Value>>,
    events_tx: Option<mpsc::Sender<Value>>,
    /// Identity of `copilot-status.json` when the process started; a changed sign-in
    /// restarts the adapter so it cannot keep serving the previous account.
    identity: Option<(u64, u128)>,
    idle_generation: u64,
}

struct BridgeState {
    config: BridgeConfig,
    inner: Mutex<Inner>,
    request_lock: Mutex<()>,
    closed: AtomicBool,
}

/// The SDK adapter subprocess, reused across requests. Cheap to clone; the subprocess is
/// closed when the last handle drops, after an idle spell, or on any request failure.
#[derive(Clone)]
pub struct Bridge {
    state: Arc<BridgeState>,
}

impl Default for Bridge {
    fn default() -> Self {
        Bridge::new()
    }
}

impl Bridge {
    pub fn new() -> Bridge {
        Bridge::with_config(BridgeConfig::default())
    }

    pub fn with_config(config: BridgeConfig) -> Bridge {
        Bridge {
            state: Arc::new(BridgeState {
                config,
                inner: Mutex::new(Inner {
                    process: None,
                    stdin: None,
                    events: None,
                    events_tx: None,
                    identity: None,
                    idle_generation: 0,
                }),
                request_lock: Mutex::new(()),
                closed: AtomicBool::new(false),
            }),
        }
    }

    /// The adapter's pid while it is running (tests watch reuse and restart).
    pub fn process_id(&self) -> Option<u32> {
        let mut inner = self.state.inner.lock().unwrap();
        let child = inner.process.as_mut()?;
        if child.try_wait().ok().flatten().is_none() {
            Some(child.id())
        } else {
            None
        }
    }

    fn status_identity(&self) -> Option<(u64, u128)> {
        let meta = std::fs::metadata(self.state.config.home.join("copilot-status.json")).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Some((meta.ino(), meta.mtime_nsec() as u128))
        }
        #[cfg(not(unix))]
        {
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            Some((meta.len(), modified))
        }
    }

    /// Start the adapter if it is not running for the current sign-in.
    fn start(&self) -> Result<(), CopilotError> {
        let identity = self.status_identity();
        let mut inner = self.state.inner.lock().unwrap();
        if inner.process.is_some() {
            let running = inner
                .process
                .as_mut()
                .is_some_and(|child| child.try_wait().ok().flatten().is_none());
            if running && inner.identity == identity {
                return Ok(());
            }
            close_locked(&mut inner);
        }
        inner.identity = identity;
        if !self.state.config.available.unwrap_or_else(available) {
            return Err(CopilotError::new(INSTALL, 400));
        }
        // A Copilot connection must not silently become BYOK or a private HTTP proxy
        // through ambient settings.
        let mut env: Vec<(String, String)> = std::env::vars()
            .chain(self.state.config.extra_env.iter().cloned())
            .filter(|(key, _)| {
                !key.starts_with("COPILOT_PROVIDER")
                    && key != "GITHUB_COPILOT_API_TOKEN"
                    && key != "COPILOT_API_URL"
            })
            .collect();
        env.sort();
        env.dedup_by(|a, b| a.0 == b.0);
        let env = child_env(env);
        let (program, args) = self
            .state
            .config
            .command
            .split_first()
            .expect("bridge command is not empty");
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // Its own session, so close() can kill the whole group (start_new_session).
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        let mut proc = cmd.spawn().map_err(|_| {
            CopilotError::new(
                format!("Could not start the Copilot SDK adapter. {INSTALL}"),
                400,
            )
        })?;
        let stdin = proc.stdin.take().expect("stdin piped");
        let stdout = proc.stdout.take().expect("stdout piped");
        let (tx, rx) = mpsc::channel::<Value>();
        {
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("freehand-copilot".into())
                .spawn(move || {
                    let reader = std::io::BufReader::new(stdout);
                    for line in reader.lines() {
                        let Ok(line) = line else { break };
                        match serde_json::from_str::<Value>(&line) {
                            Ok(message) => {
                                if tx.send(message).is_err() {
                                    return;
                                }
                            }
                            Err(_) => {
                                let _ = tx.send(json!({
                                    "error": "The Copilot adapter sent an invalid response."
                                }));
                                break;
                            }
                        }
                    }
                    let _ = tx.send(json!({
                        "error": format!(
                            "The Copilot adapter stopped. Check its installation. {INSTALL}"
                        )
                    }));
                })
                .expect("reader thread");
        }
        inner.process = Some(proc);
        inner.stdin = Some(Arc::new(Mutex::new(stdin)));
        inner.events = Some(rx);
        inner.events_tx = Some(tx);
        self.state.closed.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// One adapter operation: write the request line, forward notification lines to
    /// *notify*, and return the `result`. A `call`'s deadline resets on every notification
    /// (a streaming reply is not a stall); other operations have a hard deadline. Any
    /// failure — adapter error, timeout, or the cancel *check* aborting — closes the
    /// subprocess, so the next request starts clean.
    pub fn request(
        &self,
        operation: &str,
        data: Option<&Map<String, Value>>,
        timeout_s: f64,
        notify: &mut dyn FnMut(&Value),
        check: &mut dyn FnMut() -> Result<(), BridgeError>,
    ) -> Result<Value, BridgeError> {
        let _request = self.state.request_lock.lock().unwrap();
        {
            let mut inner = self.state.inner.lock().unwrap();
            inner.idle_generation += 1; // cancel any pending idle close
        }
        self.start()?;
        match self.request_locked(operation, data, timeout_s, notify, check) {
            Ok(result) => {
                self.schedule_idle_close();
                Ok(result)
            }
            Err(err) => {
                self.close();
                Err(err)
            }
        }
    }

    fn request_locked(
        &self,
        operation: &str,
        data: Option<&Map<String, Value>>,
        timeout_s: f64,
        notify: &mut dyn FnMut(&Value),
        check: &mut dyn FnMut() -> Result<(), BridgeError>,
    ) -> Result<Value, BridgeError> {
        let (stdin, events, events_tx) = {
            let mut inner = self.state.inner.lock().unwrap();
            (
                inner.stdin.clone().expect("started"),
                inner.events.take().expect("started"),
                inner.events_tx.clone().expect("started"),
            )
        };
        let mut payload = Map::new();
        payload.insert("operation".into(), json!(operation));
        if let Some(data) = data {
            payload.extend(data.clone());
        }
        let payload = Value::Object(payload).to_string() + "\n";
        // Large editable transcripts must remain cancellable while the SDK is starting or
        // busy, so the write happens on its own thread.
        std::thread::Builder::new()
            .name("freehand-copilot-write".into())
            .spawn(move || {
                let mut stdin = stdin.lock().unwrap();
                if stdin
                    .write_all(payload.as_bytes())
                    .and_then(|_| stdin.flush())
                    .is_err()
                {
                    let _ = events_tx.send(json!({
                        "error": "Could not send the request to the Copilot adapter."
                    }));
                }
            })
            .expect("writer thread");
        let timeout = Duration::from_secs_f64(timeout_s.max(0.0));
        let mut deadline = Instant::now() + timeout;
        let result = loop {
            if let Err(err) = check() {
                break Err(err);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break Err(CopilotError::new(
                    "Copilot timed out; retry or check your connection.",
                    408,
                )
                .into());
            }
            let message = match events.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(CopilotError::new(
                        format!("The Copilot adapter stopped. Check its installation. {INSTALL}"),
                        400,
                    )
                    .into());
                }
            };
            let Some(message_obj) = message.as_object() else {
                break Err(
                    CopilotError::new("The Copilot adapter sent an invalid response.", 400).into(),
                );
            };
            if let Some(error) = message_obj.get("error") {
                let status = message_obj
                    .get("status")
                    .and_then(Value::as_u64)
                    .filter(|s| *s > 0)
                    .unwrap_or(400) as u16;
                break Err(CopilotError::new(py_str(Some(error)), status).into());
            }
            if let Some(result) = message_obj.get("result") {
                break Ok(result.clone());
            }
            if operation == "call" {
                deadline = Instant::now() + timeout;
            }
            notify(&message);
        };
        if result.is_ok() {
            // Hand the event stream back for the next request on this subprocess.
            self.state.inner.lock().unwrap().events = Some(events);
        }
        result
    }

    fn schedule_idle_close(&self) {
        let generation = {
            let mut inner = self.state.inner.lock().unwrap();
            inner.idle_generation += 1;
            inner.idle_generation
        };
        let bridge = self.clone();
        let idle = Duration::from_secs_f64(self.state.config.idle_seconds.max(0.0));
        std::thread::spawn(move || {
            let deadline = Instant::now() + idle;
            while Instant::now() < deadline {
                if bridge.state.inner.lock().unwrap().idle_generation != generation {
                    return; // a newer request (or a close) superseded this timer
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // Only close between requests, never under one.
            if let Ok(_request) = bridge.state.request_lock.try_lock() {
                if bridge.state.inner.lock().unwrap().idle_generation == generation {
                    bridge.close();
                }
            }
        });
    }

    /// Kill the adapter subprocess (its whole process group on Unix) and forget it.
    pub fn close(&self) {
        let mut inner = self.state.inner.lock().unwrap();
        inner.idle_generation += 1;
        close_locked(&mut inner);
        self.state.closed.store(true, Ordering::Relaxed);
    }
}

fn close_locked(inner: &mut Inner) {
    let Some(mut proc) = inner.process.take() else {
        return;
    };
    inner.stdin = None;
    inner.events = None;
    inner.events_tx = None;
    if proc.try_wait().ok().flatten().is_none() {
        #[cfg(unix)]
        unsafe {
            libc::killpg(proc.id() as i32, libc::SIGKILL);
        }
        #[cfg(not(unix))]
        {
            let _ = proc.kill();
        }
        // wait(timeout=5) in Python; then the pipes close with the handle.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if proc.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for BridgeState {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            close_locked(&mut inner);
        }
    }
}

/// `str(value or "")` for adapter error text.
fn py_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// One operation on a fresh bridge (login/status/logout/models from the CLI): the sign-in's
/// display metadata is remembered, and the subprocess never outlives the call.
pub fn invoke(
    operation: &str,
    data: Option<&Map<String, Value>>,
    notify: &mut dyn FnMut(&Value),
    timeout_s: f64,
) -> Result<Value, CopilotError> {
    invoke_with(Bridge::new(), operation, data, notify, timeout_s)
}

fn invoke_with(
    bridge: Bridge,
    operation: &str,
    data: Option<&Map<String, Value>>,
    notify: &mut dyn FnMut(&Value),
    timeout_s: f64,
) -> Result<Value, CopilotError> {
    let result = bridge.request(operation, data, timeout_s, notify, &mut || Ok(()));
    let result = match result {
        Ok(result) => result,
        Err(BridgeError::Copilot(e)) => {
            bridge.close();
            return Err(e);
        }
        Err(BridgeError::Aborted) => unreachable!("no cancel check was given"),
    };
    if matches!(operation, "login" | "status" | "logout") {
        remember_at(&bridge.state.config.home, &result);
    }
    bridge.close();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn temp_home(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "freehand-rs-copilot-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A fake bridge: a small Python script in the temp home, speaking the stdio protocol.
    fn fake_bridge(home: &Path, script: &str) -> Bridge {
        Bridge::with_config(fake_config(home, script))
    }

    fn fake_config(home: &Path, script: &str) -> BridgeConfig {
        let path = home.join("fake_bridge.py");
        std::fs::write(&path, script).unwrap();
        BridgeConfig {
            command: vec![
                "python3".into(),
                "-u".into(),
                path.to_string_lossy().into_owned(),
            ],
            home: home.to_path_buf(),
            idle_seconds: IDLE_SECONDS,
            available: Some(true),
            extra_env: Vec::new(),
        }
    }

    const STATUS_SCRIPT: &str = "\
import sys, json, os
for line in sys.stdin:
    request = json.loads(line)
    print(json.dumps({'result': {'authenticated': True, 'login': 'octocat',
        'operation': request['operation'],
        'scrubbed': 'COPILOT_PROVIDER_API_KEY' not in os.environ
                    and 'GITHUB_COPILOT_API_TOKEN' not in os.environ
                    and 'COPILOT_API_URL' not in os.environ,
        'marker': os.environ.get('FH_MARKER', '')}}), flush=True)
";

    fn request(bridge: &Bridge, operation: &str) -> Result<Value, BridgeError> {
        bridge.request(operation, None, 10.0, &mut |_| {}, &mut || Ok(()))
    }

    #[test]
    fn remember_keeps_only_display_metadata() {
        let home = temp_home("remember");
        remember_at(
            &home,
            &json!({"authenticated": true, "login": "octocat", "token": "must-not-be-saved"}),
        );
        let cached = cached_status_at(&home);
        assert_eq!(cached["authenticated"], true);
        assert_eq!(cached["login"], "octocat");
        assert!(!cached.contains_key("token"));
        assert_eq!(
            std::fs::read_to_string(home.join("copilot-status.json")).unwrap(),
            r#"{"authenticated":true,"login":"octocat"}"#
        );
        assert!(ready_from(true, &cached, false));
        assert!(!ready_from(false, &cached, true));
        assert!(ready_from(true, &Map::new(), true));
        assert!(!ready_from(true, &Map::new(), false));
        let notice = storage_notice();
        assert!(notice.contains("keychain turned off"), "{notice}");
        assert!(notice.contains("copilot-sdk"), "{notice}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn adapter_protocol_reuses_process_and_scrubs_byok_environment() {
        let home = temp_home("reuse");
        let mut config = fake_config(&home, STATUS_SCRIPT);
        config.extra_env = vec![
            ("COPILOT_PROVIDER_API_KEY".into(), "not-for-copilot".into()),
            ("GITHUB_COPILOT_API_TOKEN".into(), "not-for-copilot".into()),
            ("COPILOT_API_URL".into(), "https://example.invalid".into()),
            ("FH_MARKER".into(), "present".into()),
        ];
        let bridge = Bridge::with_config(config);
        let first = request(&bridge, "status").unwrap();
        assert_eq!(first["login"], "octocat");
        assert_eq!(first["scrubbed"], true);
        assert_eq!(first["marker"], "present");
        let pid = bridge.process_id().expect("running");
        let second = request(&bridge, "status").unwrap();
        assert_eq!(second["authenticated"], true);
        assert_eq!(bridge.process_id(), Some(pid), "same subprocess reused");
        bridge.close();
        assert_eq!(bridge.process_id(), None);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn adapter_timeout_kills_child() {
        let home = temp_home("timeout");
        let bridge = fake_bridge(&home, "import time\ntime.sleep(30)\n");
        let err = bridge
            .request("status", None, 0.2, &mut |_| {}, &mut || Ok(()))
            .unwrap_err();
        match err {
            BridgeError::Copilot(e) => {
                assert_eq!(e.status, 408);
                assert!(e.message.contains("timed out"), "{}", e.message);
            }
            other => panic!("expected timeout, got {other:?}"),
        }
        assert_eq!(bridge.process_id(), None);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn adapter_cancellation_kills_child() {
        let home = temp_home("cancel");
        let bridge = fake_bridge(&home, "import time\ntime.sleep(30)\n");
        let mut checks = 0;
        let err = bridge
            .request("status", None, 10.0, &mut |_| {}, &mut || {
                checks += 1;
                if checks > 2 {
                    Err(BridgeError::Aborted)
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert_eq!(err, BridgeError::Aborted);
        assert_eq!(bridge.process_id(), None);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn large_transcript_write_is_cancellable() {
        let home = temp_home("large");
        let bridge = fake_bridge(&home, "import time\ntime.sleep(30)\n");
        let data = Map::from_iter([("items".to_string(), json!(["x".repeat(2_000_000)]))]);
        let err = bridge
            .request("call", Some(&data), 0.2, &mut |_| {}, &mut || Ok(()))
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert_eq!(bridge.process_id(), None);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn adapter_errors_carry_status_and_invalid_replies_are_named() {
        let home = temp_home("errors");
        let bridge = fake_bridge(
            &home,
            "import sys, json\nfor line in sys.stdin:\n    print(json.dumps({'error': 'Not signed in.', 'status': 401}), flush=True)\n",
        );
        let err = request(&bridge, "call").unwrap_err();
        match err {
            BridgeError::Copilot(e) => {
                assert_eq!(e.status, 401);
                assert_eq!(e.message, "Not signed in.");
            }
            other => panic!("expected CopilotError, got {other:?}"),
        }
        assert_eq!(bridge.process_id(), None, "error closes the subprocess");

        for script in [
            "print('not json', flush=True)\n",
            "print('[1, 2]', flush=True)\n",
        ] {
            let bridge = fake_bridge(&home, script);
            let err = request(&bridge, "status").unwrap_err();
            assert!(
                err.to_string().contains("invalid response"),
                "{script}: {err}"
            );
            assert_eq!(bridge.process_id(), None);
        }

        // A bridge that exits at once reports the stopped adapter, with install help.
        let bridge = fake_bridge(&home, "");
        let err = request(&bridge, "status").unwrap_err();
        assert!(err.to_string().contains("adapter stopped"), "{err}");
        assert!(err.to_string().contains("freehand-ai[copilot]"), "{err}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn call_notifications_stream_and_reset_the_deadline() {
        let home = temp_home("stream");
        let bridge = fake_bridge(
            &home,
            "\
import sys, json, time
for line in sys.stdin:
    print(json.dumps({'event': 'response.output_text.delta', 'data': {'delta': 'a'}}), flush=True)
    time.sleep(0.3)
    print(json.dumps({'event': 'response.output_text.delta', 'data': {'delta': 'b'}}), flush=True)
    time.sleep(0.3)
    print(json.dumps({'result': {'output': {'role': 'assistant', 'content': 'ab'}}}), flush=True)
",
        );
        let mut seen = Vec::new();
        // 0.45s would expire mid-stream without the per-notification deadline reset.
        let result = bridge
            .request(
                "call",
                None,
                0.45,
                &mut |message| seen.push(message["data"]["delta"].as_str().unwrap().to_string()),
                &mut || Ok(()),
            )
            .unwrap();
        assert_eq!(seen, ["a", "b"]);
        assert_eq!(result["output"]["content"], "ab");
        bridge.close();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn authentication_change_restarts_existing_sdk_process() {
        let home = temp_home("restart");
        let bridge = fake_bridge(&home, STATUS_SCRIPT);
        request(&bridge, "status").unwrap();
        let previous = bridge.process_id().expect("running");
        remember_at(
            &home,
            &json!({"authenticated": true, "login": "another-user"}),
        );
        request(&bridge, "status").unwrap();
        let current = bridge.process_id().expect("running");
        assert_ne!(current, previous);
        bridge.close();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn idle_adapter_releases_the_subprocess() {
        let home = temp_home("idle");
        let mut config = fake_config(&home, STATUS_SCRIPT);
        config.idle_seconds = 0.05;
        let bridge = Bridge::with_config(config);
        request(&bridge, "status").unwrap();
        assert!(bridge.process_id().is_some());
        let deadline = Instant::now() + Duration::from_secs(2);
        while bridge.process_id().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(bridge.process_id(), None, "idle close stopped the adapter");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn missing_sdk_or_unstartable_adapter_has_actionable_error() {
        let home = temp_home("missing");
        let bridge = Bridge::with_config(BridgeConfig {
            home: home.clone(),
            available: Some(false),
            ..BridgeConfig::default()
        });
        let err = request(&bridge, "status").unwrap_err();
        assert!(err.to_string().contains("Install Copilot"), "{err}");
        assert!(err.to_string().contains("Python 3.11+"), "{err}");

        let bridge = Bridge::with_config(BridgeConfig {
            command: vec!["/nonexistent/freehand-copilot-python".into()],
            home: home.clone(),
            available: Some(true),
            ..BridgeConfig::default()
        });
        let err = request(&bridge, "status").unwrap_err();
        assert!(
            err.to_string()
                .contains("Could not start the Copilot SDK adapter"),
            "{err}"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn invoke_carries_the_storage_decision_and_remembers_login() {
        let home = temp_home("invoke");
        let script = "\
import sys, json
for line in sys.stdin:
    request = json.loads(line)
    print(json.dumps({'result': {'authenticated': True, 'login': json.dumps(request)}}), flush=True)
";
        let bridge = fake_bridge(&home, script);
        let data = Map::from_iter([("allow_plaintext".to_string(), json!(true))]);
        let result = invoke_with(bridge, "login", Some(&data), &mut |_| {}, 10.0).unwrap();
        let received: Value = serde_json::from_str(result["login"].as_str().unwrap()).unwrap();
        assert_eq!(
            received,
            json!({"operation": "login", "allow_plaintext": true})
        );
        // invoke remembered the (display) login and closed the subprocess.
        assert_eq!(cached_status_at(&home)["authenticated"], true);

        let bridge = fake_bridge(&home, script);
        let result = invoke_with(bridge, "login", None, &mut |_| {}, 10.0).unwrap();
        let received: Value = serde_json::from_str(result["login"].as_str().unwrap()).unwrap();
        assert_eq!(received, json!({"operation": "login"}));
        std::fs::remove_dir_all(&home).unwrap();
    }
}
