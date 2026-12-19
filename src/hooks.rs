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

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::session;

pub const EVENTS: [&str; 4] = ["on_session_start", "pre_bash", "post_bash", "post_turn"];
pub const DEFAULT_TIMEOUT_S: f64 = 15.0;
pub const MAX_TIMEOUT_S: f64 = 120.0;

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
                        let t = match obj.get("timeout_s") {
                            None => DEFAULT_TIMEOUT_S,
                            Some(v) => match py_float(v) {
                                Some(f) => py_max(1.0, py_min(f, MAX_TIMEOUT_S)),
                                None => DEFAULT_TIMEOUT_S,
                            },
                        };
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

/// The refusal reason from a non-zero hook: stderr if it has anything, else stdout (at most
/// 64 KiB each).
fn hook_reason(stderr: &mut std::fs::File, stdout: &mut std::fs::File) -> String {
    for stream in [stderr, stdout] {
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
            Some(String::from_utf8_lossy(&buf).trim().to_string())
        })()
        .unwrap_or_default();
        if !text.is_empty() {
            return text.chars().take(1000).collect();
        }
    }
    String::new()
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
    let body = format!("{}\n", json_dumps_py(&Value::Object(body_map)));
    for spec in specs {
        let command = spec
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let timeout_s = spec
            .get("timeout_s")
            .and_then(Value::as_f64)
            .unwrap_or(DEFAULT_TIMEOUT_S);
        match run_one(command, body.as_bytes(), cwd, timeout_s, blocking) {
            HookOutcome::Ok => {}
            HookOutcome::Refused(reason) => return Some(reason),
            HookOutcome::TimedOut => {
                if blocking {
                    return Some(format!("hook timed out after {}s", py_g(timeout_s)));
                }
            }
            HookOutcome::CouldNotRun(exc) => {
                if blocking {
                    return Some(format!("hook could not run ({exc})"));
                }
            }
        }
    }
    None
}

enum HookOutcome {
    Ok,
    Refused(String),
    TimedOut,
    CouldNotRun(String),
}

fn run_one(
    command: &str,
    body: &[u8],
    cwd: Option<&Path>,
    timeout_s: f64,
    blocking: bool,
) -> HookOutcome {
    // Files, not pipes: waiting on captured pipes waits for EOF, which a background process the
    // hook started keeps open long after the hook itself exited, so the hook would be waited on
    // until its timeout.
    let mut stdin = match tempfile() {
        Ok(f) => f,
        Err(exc) => return HookOutcome::CouldNotRun(py_os_error(&exc)),
    };
    let stdout = match tempfile() {
        Ok(f) => f,
        Err(exc) => return HookOutcome::CouldNotRun(py_os_error(&exc)),
    };
    let stderr = match tempfile() {
        Ok(f) => f,
        Err(exc) => return HookOutcome::CouldNotRun(py_os_error(&exc)),
    };
    let written = stdin
        .write_all(body)
        .and_then(|()| stdin.seek(SeekFrom::Start(0)).map(|_| ()));
    if let Err(exc) = written {
        return HookOutcome::CouldNotRun(py_os_error(&exc));
    }
    let (out_clone, err_clone) = match (stdout.try_clone(), stderr.try_clone()) {
        (Ok(o), Ok(e)) => (o, e),
        _ => return HookOutcome::CouldNotRun("could not clone temporary file".into()),
    };
    let mut cmd = shell_command(command);
    cmd.stdin(Stdio::from(stdin))
        .stdout(Stdio::from(out_clone))
        .stderr(Stdio::from(err_clone));
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(exc) => return HookOutcome::CouldNotRun(py_os_error(&exc)),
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
                    return HookOutcome::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(exc) => return HookOutcome::CouldNotRun(py_os_error(&exc)),
        }
    };
    let returncode = exit_code(&status);
    if blocking && returncode != 0 {
        let mut stderr = stderr;
        let mut stdout = stdout;
        let reason = hook_reason(&mut stderr, &mut stdout);
        return HookOutcome::Refused(if reason.is_empty() {
            format!("hook exited with status {returncode}")
        } else {
            reason
        });
    }
    HookOutcome::Ok
}

/// `subprocess.run(command, shell=True)`: /bin/sh -c on POSIX, %COMSPEC% /c on Windows.
fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let shell = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
        let mut cmd = Command::new(shell);
        {
            use std::os::windows::process::CommandExt;
            // `.arg` writes `\"` for each `"`, which cmd.exe does not read as a quote.
            cmd.args(["/S", "/c"]).raw_arg(format!("\"{command}\""));
        }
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
