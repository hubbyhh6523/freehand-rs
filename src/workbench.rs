//! The person's workbench: files, Git, terminals and app management. No agent tools or
//! context changes. Parity port of `workbench.py`.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::control::{ControlError, Controller};
use crate::mcp::truthy;

/// Python `str(value or "")`: a missing or null value is empty, as the original's
/// `str(cfg.get("api_base") or "")` reads it.
fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}
use crate::server::{ApiError, Hub};
use crate::terminals::Terminal;
use crate::workbench_state;
use crate::{
    auth, compaction, connections, gitflow, judge, limits, memory, providers, safepath, session, ui,
};

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// `str(value)` where None stays "None" (f-string interpolation).
fn py_str_always(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn py_float(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", value)`.
fn valid_env_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    match bytes.next() {
        Some(b) if b.is_ascii_alphabetic() || b == b'_' => {}
        _ => return false,
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Python `type(value) is int` (bool is not int here): a JSON integer, not 1.0.
fn py_is_int(value: &Value) -> bool {
    value.as_i64().is_some() || value.as_u64().is_some()
}

fn expand_user(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = text.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    path.to_path_buf()
}

// ---- workbench.py pieces (to be extracted when workbench is ported) ------------------------------ //

/// workbench.WorkbenchError: a ValueError carrying an HTTP status and a code.
#[derive(Debug, Clone)]
pub struct WorkbenchError {
    pub message: String,
    pub status: i64,
    pub code: String,
}

impl WorkbenchError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::with_status(message, 400)
    }

    pub fn with_status(message: impl Into<String>, status: i64) -> Self {
        WorkbenchError {
            message: message.into(),
            status,
            code: "workbench".to_string(),
        }
    }
}

impl std::fmt::Display for WorkbenchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WorkbenchError {}

pub type Result<T> = std::result::Result<T, WorkbenchError>;

/// workbench.require(condition, message, status=400).
pub fn require(condition: bool, message: &str) -> Result<()> {
    require_status(condition, message, 400)
}

pub fn require_status(condition: bool, message: &str, status: i64) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(WorkbenchError::with_status(message, status))
    }
}

/// How an editor is started: an argv, or on Windows a command line for cmd.exe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorCommand {
    Argv(Vec<String>),
    Line(String),
}

/// How to start an editor's command on Windows, where it is a .cmd file (code.cmd)
/// that cmd.exe runs. cmd.exe reads & | < > ^ in an unquoted argument as its own
/// syntax, so the path is always quoted; a quote cannot occur in a Windows file name,
/// and % (which is expanded even inside quotes) is refused.
pub fn windows_editor_command(
    editor: &str,
    path: &Path,
    line: Option<i64>,
) -> Result<EditorCommand> {
    let program = crate::osutil::which(editor).map(|p| p.to_string_lossy().into_owned());
    windows_editor_command_with(editor, program, path, line)
}

fn windows_editor_command_with(
    editor: &str,
    program: Option<String>,
    path: &Path,
    line: Option<i64>,
) -> Result<EditorCommand> {
    let Some(program) = program else {
        return Err(WorkbenchError::with_status(
            format!("The {editor} command was not found. Add it to PATH and restart Freehand."),
            409,
        ));
    };
    let goto = line.is_some() && editor != "zed";
    let target = if goto {
        format!("{}:{}", path.display(), line.unwrap_or(1).max(1))
    } else {
        path.to_string_lossy().into_owned()
    };
    let lower = program.to_lowercase();
    if !lower.ends_with(".cmd") && !lower.ends_with(".bat") {
        return Ok(EditorCommand::Argv(if goto {
            vec![program, "--goto".to_string(), target]
        } else {
            vec![program, target]
        }));
    }
    if path.to_string_lossy().contains('%') || path.to_string_lossy().contains('"') {
        return Err(WorkbenchError::with_status(
            "This name cannot be passed to the editor on Windows. Use Copy path instead.",
            415,
        ));
    }
    let flag = if goto { " --goto" } else { "" };
    Ok(EditorCommand::Line(format!(
        "\"{program}\"{flag} \"{target}\""
    )))
}

/// The process for an [`EditorCommand`]: a command line runs through cmd.exe, whose
/// /S strips the outer quotes we add around the whole line.
pub fn editor_command_process(command: &EditorCommand) -> Command {
    match command {
        EditorCommand::Argv(args) => {
            let mut cmd = Command::new(&args[0]);
            cmd.args(&args[1..]);
            cmd
        }
        EditorCommand::Line(line) => {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                let shell = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
                let mut cmd = Command::new(shell);
                cmd.arg("/S").arg("/C").raw_arg(format!("\"{line}\""));
                cmd
            }
            #[cfg(not(windows))]
            {
                let mut cmd = Command::new("cmd.exe");
                cmd.arg("/S").arg("/C").arg(line);
                cmd
            }
        }
    }
}

/// workbench.run(cwd, args, timeout=20): captured output, GIT_* scrubbed from the environment,
/// literal pathspecs, no terminal prompts. A non-zero exit raises with the last 4000 characters
/// of stderr (or stdout); stdout is capped at 1,000,000 characters.
pub fn run(cwd: &Path, args: &[String], timeout_s: u64) -> Result<String> {
    run_editor(cwd, &EditorCommand::Argv(args.to_vec()), timeout_s)
}

pub fn run_editor(cwd: &Path, command: &EditorCommand, timeout_s: u64) -> Result<String> {
    let name = match command {
        EditorCommand::Argv(args) => args.first().cloned().unwrap_or_default(),
        EditorCommand::Line(_) => "the editor".to_string(),
    };
    let mut cmd = editor_command_process(command);
    crate::osutil::no_window(&mut cmd);
    cmd
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(std::env::vars_os().filter(|(k, _)| !k.to_string_lossy().starts_with("GIT_")))
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    let mut child = cmd.spawn().map_err(|_| {
        WorkbenchError::with_status(
            format!("Could not start {name}. Is it installed?"),
            409,
        )
    })?;
    // Drain both pipes while waiting, as capture_output does; a full pipe must not stall git.
    let mut out_pipe = child.stdout.take().expect("piped stdout");
    let mut err_pipe = child.stderr.take().expect("piped stderr");
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out_pipe.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(WorkbenchError::with_status(
                        "The operation timed out. Check the terminal before trying it again.",
                        409,
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                return Err(WorkbenchError::with_status(
                    format!("Could not start {name}. Is it installed?"),
                    409,
                ))
            }
        }
    };
    let stdout = String::from_utf8_lossy(&out_thread.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_thread.join().unwrap_or_default()).into_owned();
    if !status.success() {
        let text = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "The operation failed.".to_string()
        };
        let tail: String = {
            let chars: Vec<char> = text.chars().collect();
            chars[chars.len().saturating_sub(4000)..].iter().collect()
        };
        return Err(WorkbenchError::with_status(tail, 409));
    }
    Ok(stdout.chars().take(1_000_000).collect())
}

/// session.GIT + workbench's credential guard: a repository's own config must not name a command
/// (core.fsmonitor) or a credential helper prompt that opening the folder would run.
pub const GIT: [&str; 5] = [
    "git",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "credential.interactive=false",
];

/// workbench.git(cwd, *args, timeout=20).
pub fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    git_timeout(cwd, args, 20)
}

pub fn git_timeout(cwd: &Path, args: &[&str], timeout_s: u64) -> Result<String> {
    let argv: Vec<String> = GIT
        .iter()
        .chain(args.iter())
        .map(|s| s.to_string())
        .collect();
    run(cwd, &argv, timeout_s)
}

// What reading a repository never needs, and what its own config could otherwise make a
// read start: hooks (a status that refreshes the index runs post-index-change), a
// signature check (log.showSignature runs gpg.program), an external diff. A refresh only
// reads, so it takes no optional lock and writes no index either.
#[cfg(windows)]
const DEVNULL: &str = "NUL";
#[cfg(not(windows))]
const DEVNULL: &str = "/dev/null";

pub fn read_only_args() -> Vec<String> {
    vec![
        "--no-optional-locks".to_string(),
        "-c".to_string(),
        format!("core.hooksPath={DEVNULL}"),
        "-c".to_string(),
        "log.showSignature=false".to_string(),
    ]
}

/// The content filters Git is configured with here (`filter.<name>.clean/smudge/process`),
/// from any config file.
pub fn filters(cwd: &Path) -> Vec<String> {
    let mut argv: Vec<String> = GIT.iter().map(|s| s.to_string()).collect();
    argv.extend(
        ["config", "-z", "--includes", "--get-regexp", r"^filter\."]
            .iter()
            .map(|s| s.to_string()),
    );
    let out = run(cwd, &argv, 5).unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    for entry in out.split('\0') {
        let key = entry.split('\n').next().unwrap_or_default();
        if key.starts_with("filter.") && key.matches('.').count() >= 2 {
            let name = &key["filter.".len()..key.rfind('.').unwrap()];
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    names
}

pub fn no_filters(names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for name in names {
        for (var, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            out.push("-c".to_string());
            out.push(format!("filter.{name}.{var}={value}"));
        }
    }
    out
}

/// Git that only reads, for what the panels show by themselves (opening, switching,
/// refreshing): no command the repository's config names is run. Content filters are
/// turned off, so a file one of them would have to convert may look changed;
/// git_status() marks such files as not checked rather than guess. *names* None reads
/// the configured filters here; Some(&[]) says none of these commands converts contents.
pub fn read_git(cwd: &Path, args: &[&str], names: Option<&[String]>) -> Result<String> {
    let owned;
    let names = match names {
        Some(names) => names,
        None => {
            owned = filters(cwd);
            &owned
        }
    };
    let mut argv: Vec<String> = GIT.iter().map(|s| s.to_string()).collect();
    argv.extend(read_only_args());
    argv.extend(no_filters(names));
    argv.extend(args.iter().map(|s| s.to_string()));
    run(cwd, &argv, 20)
}

/// workbench.git_root(cwd): the resolved top level, or the git error.
pub fn git_root(cwd: &Path) -> Result<PathBuf> {
    let top = read_git(cwd, &["rev-parse", "--show-toplevel"], Some(&[]))?;
    Ok(resolve(Path::new(top.trim())))
}

/// Python `Path.resolve()` (strict=False) for a path git just reported (it exists).
pub fn resolve(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Python `Path.resolve()` (strict=False): the existing prefix resolved, the rest
/// appended as written.
fn resolve_partial(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&existing) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (existing.parent().map(|p| p.to_path_buf()), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Git tracks the link at the selected path. Its target may be missing or outside the
/// repository; only a link among the folders above it is refused.
pub fn git_entry(root: &Path, raw: &str) -> Result<PathBuf> {
    require(!raw.chars().any(|c| (c as u32) < 32), "Invalid path.")?;
    let path = root.join(raw);
    require_status(
        path.starts_with(root)
            && !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
        "That path is outside this working folder.",
        403,
    )?;
    require_status(
        path == root
            || path
                .parent()
                .is_some_and(|parent| resolve_partial(parent) == parent),
        "Git does not traverse symbolic links.",
        403,
    )?;
    Ok(path)
}

/// workbench.endpoint: an http(s) URL without credentials, query or fragment; plain HTTP only on
/// loopback. Returns the address without trailing slashes.
pub fn endpoint(value: &Value) -> Result<String> {
    let Some(raw) = value.as_str() else {
        return Err(WorkbenchError::new("An endpoint must be a URL."));
    };
    // urlsplit strips ASCII tab/newline anywhere and leading C0 controls/space.
    let cleaned: String = raw
        .trim_start_matches(|c: char| (c as u32) <= 0x20)
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let invalid = || WorkbenchError::new("Invalid endpoint URL.");
    let (scheme, rest) = match cleaned.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => (String::new(), cleaned.as_str()),
    };
    // An unterminated bracketed host is urlsplit's ValueError.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => (Some(userinfo), hostport),
        None => (None, authority),
    };
    let hostname = if let Some(bracketed) = hostport.strip_prefix('[') {
        match bracketed.split_once(']') {
            Some((host, _port)) => host.to_ascii_lowercase(),
            None => return Err(invalid()),
        }
    } else {
        hostport
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let username = userinfo.map(|u| u.split(':').next().unwrap_or_default());
    let password = userinfo.and_then(|u| u.split_once(':').map(|(_, p)| p));
    let (path_and_query, fragment) = match tail.split_once('#') {
        Some((before, fragment)) => (before, Some(fragment)),
        None => (tail, None),
    };
    let query = path_and_query.split_once('?').map(|(_, q)| q);
    require(
        (scheme == "http" || scheme == "https")
            && !hostname.is_empty()
            && username.is_none_or(str::is_empty)
            && password.is_none_or(str::is_empty)
            && query.is_none_or(str::is_empty)
            && fragment.is_none_or(str::is_empty),
        "Use an http(s) endpoint without credentials, query parameters or fragments.",
    )?;
    require(
        scheme == "https" || matches!(hostname.as_str(), "127.0.0.1" | "localhost" | "::1"),
        "Remote endpoints must use HTTPS. HTTP is allowed only on loopback.",
    )?;
    Ok(raw.trim_end_matches('/').to_string())
}

/// workbench.validate_advanced: every advanced setting's shape, recursively for model options.
pub fn validate_advanced(values: &Map<String, Value>) -> Result<()> {
    for (key, value) in values {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "compaction" => {
                compaction::validate(Some(value)).map_err(WorkbenchError::new)?;
            }
            "judge" => {
                judge::validate(Some(value)).map_err(WorkbenchError::new)?;
            }
            "memory" => {
                memory::validate(Some(value)).map_err(WorkbenchError::new)?;
            }
            "api_base" => {
                endpoint(value)?;
            }
            "gateway" => {
                let gateway = value.as_object();
                require(
                    gateway.is_some_and(|gw| {
                        gw.keys().all(|k| {
                            matches!(
                                k.as_str(),
                                "api_base" | "api_key_env" | "accounts" | "anthropic_api_base"
                            )
                        })
                    }),
                    "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.",
                )?;
                let gateway = gateway.expect("checked above");
                endpoint(gateway.get("api_base").unwrap_or(&Value::Null))?;
                if let Some(anthropic_base) = gateway.get("anthropic_api_base") {
                    endpoint(anthropic_base)?;
                }
                let accounts = gateway.get("accounts");
                require(
                    match accounts {
                        None => true,
                        Some(Value::Object(accounts)) => {
                            accounts.len() <= 100 && accounts.values().all(Value::is_string)
                        }
                        Some(_) => false,
                    },
                    "Gateway accounts must map model prefixes to account names.",
                )?;
                let key_env = gateway
                    .get("api_key_env")
                    .map(|v| py_str_always(Some(v)))
                    .unwrap_or_else(|| "OPENAI_API_KEY".to_string());
                require(
                    gateway.get("api_key_env").is_none_or(Value::is_string)
                        && valid_env_name(&key_env),
                    "Choose the environment variable containing the gateway key.",
                )?;
            }
            "provider" => {
                require(
                    matches!(
                        value.as_str(),
                        Some(
                            providers::RESPONSES
                                | providers::CHAT
                                | providers::ANTHROPIC
                                | providers::COPILOT
                        )
                    ),
                    "Unknown provider.",
                )?;
            }
            "auth" => {
                require(
                    matches!(
                        value.as_str(),
                        Some("auto" | "chatgpt" | "api_key" | "google" | "none")
                    ),
                    "Unknown authentication method.",
                )?;
            }
            "api_key_env" => {
                require(
                    value.as_str().is_some_and(valid_env_name),
                    "Choose the environment variable containing the API key.",
                )?;
            }
            "user_agent" => {
                require(
                    value.as_str().is_some_and(|ua| {
                        (1..=512).contains(&ua.chars().count())
                            && !ua.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
                    }),
                    "User-Agent must be a nonempty header value, or null for the default.",
                )?;
            }
            "service_tier" => {
                require(
                    value.as_str().is_some_and(|tier| {
                        (1..=100).contains(&tier.chars().count())
                            && !tier.chars().any(char::is_whitespace)
                    }),
                    "Service tier must be a nonempty name, or null to leave it unspecified.",
                )?;
            }
            "context_window" | "max_output_tokens" => {
                require(
                    py_is_int(value)
                        && value
                            .as_i64()
                            .is_some_and(|n| (1..=100_000_000).contains(&n)),
                    &format!("Invalid {key} token limit."),
                )?;
            }
            "image_max_bytes" => {
                // attachments.OUTPUT_MIN..=OUTPUT_MAX
                require(
                    py_is_int(value)
                        && value
                            .as_i64()
                            .is_some_and(|n| (1024..=4_000_000).contains(&n)),
                    "Invalid image byte limit.",
                )?;
            }
            "model_options" => {
                let options_by_model = value.as_object();
                require(
                    options_by_model.is_some_and(|options| options.len() <= 200),
                    "Model options must be an object of model IDs.",
                )?;
                for (model, options) in options_by_model.expect("checked above") {
                    let options = options.as_object();
                    require(
                        (1..=1000).contains(&model.chars().count())
                            && options.is_some_and(|options| {
                                options.keys().all(|k| {
                                    matches!(
                                        k.as_str(),
                                        "context_window"
                                            | "max_output_tokens"
                                            | "image_max_bytes"
                                            | "reasoning_effort"
                                            | "request_extra"
                                            | "service_tier"
                                    )
                                })
                            }),
                        "Invalid model options.",
                    )?;
                    validate_advanced(options.expect("checked above"))?;
                }
            }
            "request_extra" | "shell_environment_policy" => {
                require(value.is_object(), &format!("{key} must be a JSON object."))?;
            }
            "bash_timeout_s" | "retry_budget_s" => {
                require(
                    matches!(value, Value::Number(_))
                        && value.as_f64().is_some_and(|n| (1.0..=86400.0).contains(&n)),
                    &format!("{key} must be 1–86400 seconds."),
                )?;
            }
            "request_max_retries" | "stream_max_retries" => {
                require(
                    py_is_int(value) && value.as_i64().is_some_and(|n| (0..=100).contains(&n)),
                    &format!("{key} must be 0–100 retries."),
                )?;
            }
            "stream_idle_timeout_ms" => {
                require(
                    py_is_int(value)
                        && value
                            .as_i64()
                            .is_some_and(|n| (1..=86_400_000).contains(&n)),
                    &format!("{key} must be 1–86400000 milliseconds."),
                )?;
            }
            "unbounded_connection_retries" => {
                require(value.is_boolean(), &format!("{key} must be true or false."))?;
            }
            _ => {
                require(
                    value
                        .as_str()
                        .is_some_and(|text| text.chars().count() <= 1000),
                    &format!("Invalid {key}."),
                )?;
            }
        }
    }
    Ok(())
}

/// What a workbench action can fail with: its own error, or the hub's/control's, which
/// the server answers in their own shapes as the original's exception types do.
#[derive(Debug)]
pub enum Failure {
    Workbench(WorkbenchError),
    Api(ApiError),
    Control(ControlError),
}

impl From<WorkbenchError> for Failure {
    fn from(e: WorkbenchError) -> Self {
        Failure::Workbench(e)
    }
}

impl From<ApiError> for Failure {
    fn from(e: ApiError) -> Self {
        Failure::Api(e)
    }
}

impl From<ControlError> for Failure {
    fn from(e: ControlError) -> Self {
        Failure::Control(e)
    }
}

pub type WResult<T> = std::result::Result<T, Failure>;

fn read_json(path: &Path) -> Map<String, Value> {
    crate::osutil::read_text(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn inside(root: &Path, raw: &str, exists: bool) -> Result<PathBuf> {
    require(!raw.chars().any(|c| (c as u32) < 32), "Invalid path.")?;
    let root = resolve(root);
    let path = resolve(&root.join(raw));
    require_status(
        path == root || path.starts_with(&root),
        "That path is outside this working folder.",
        403,
    )?;
    require_status(!exists || path.exists(), "That path no longer exists.", 404)?;
    Ok(path)
}

fn inventory(root: &Path) -> (u64, u64, bool) {
    let (mut size, mut count) = (0u64, 0u64);
    let mut stack = vec![root.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if crate::osutil::is_link(&path) {
                continue;
            }
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                if let Ok(meta) = path.metadata() {
                    size += meta.len();
                    count += 1;
                }
                if count >= 200_000 {
                    return (size, count, true);
                }
            }
        }
    }
    (size, count, false)
}

pub fn all_records(trash: bool) -> Vec<Map<String, Value>> {
    let root = auth::home().join(if trash { "trash" } else { "sessions" });
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && !crate::osutil::is_link(&path) && path.join("session.json").is_file() {
                let mut record = session::info(&path);
                record.insert(
                    "id".into(),
                    json!(path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()),
                );
                record.insert("trash".into(), json!(trash));
                out.push(record);
            }
        }
    }
    out
}

/// Allow a resolved reply file only in another live, registered worktree of cwd's
/// repository.
pub fn in_related_worktree(cwd: &Path, path: &Path) -> bool {
    fn identity(folder: &Path) -> Option<(PathBuf, PathBuf)> {
        let out = git_timeout(
            folder,
            &["rev-parse", "--show-toplevel", "--git-common-dir"],
            2,
        )
        .ok()?;
        let lines: Vec<&str> = out.split('\n').collect();
        // splitlines(): a trailing newline makes no extra line.
        let lines: Vec<&str> = lines
            .into_iter()
            .take_while(|line| !line.is_empty() || false)
            .collect();
        if lines.len() != 2 || lines.iter().any(|l| l.is_empty()) {
            return None;
        }
        Some((
            resolve(&folder.join(lines[0])),
            resolve(&folder.join(lines[1])),
        ))
    }
    let listing = match git_timeout(cwd, &["worktree", "list", "--porcelain", "-z"], 2) {
        Ok(listing) => listing,
        Err(_) => return false,
    };
    // NUL framing preserves spaces, quotes and Unicode; truncated output must not grant
    // access.
    if !listing.ends_with("\0\0") {
        return false;
    }
    for block in listing.split("\0\0") {
        let mut fields: HashMap<String, String> = HashMap::new();
        for field in block.split('\0') {
            if field.is_empty() {
                continue;
            }
            match field.split_once(' ') {
                Some((k, v)) => fields.insert(k.to_string(), v.to_string()),
                None => fields.insert(field.to_string(), String::new()),
            };
        }
        let Some(raw) = fields.get("worktree") else {
            continue;
        };
        if raw.is_empty() || fields.contains_key("bare") || fields.contains_key("prunable") {
            continue;
        }
        let root = resolve(Path::new(raw));
        if !path.starts_with(&root) || path == root {
            continue;
        }
        let Some(source) = identity(cwd) else {
            continue;
        };
        if root == source.0 {
            continue;
        }
        // A stale registration or a replaced/symlinked directory is not an authorization.
        return identity(&root) == Some((root, source.1));
    }
    false
}

/// `git status`, read only. Submodules are compared by the commit they are at, not by
/// running a status in each (their own config is not read). A changed file whose
/// attributes name a filter that was turned off is marked `unchecked`: it may not really
/// have changed.
pub fn status_rows(root: &Path, names: &[String]) -> Result<Vec<Map<String, Value>>> {
    let fields = read_git(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
        Some(names),
    )?;
    let mut fields: Vec<String> = fields.split('\0').map(str::to_string).collect();
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    while !fields.is_empty() {
        let row = fields.remove(0);
        if row.is_empty() {
            continue;
        }
        let chars: Vec<char> = row.chars().collect();
        let old = if chars.first().is_some_and(|c| *c == 'R' || *c == 'C')
            || chars.get(1).is_some_and(|c| *c == 'R' || *c == 'C')
        {
            if fields.is_empty() {
                None
            } else {
                Some(fields.remove(0))
            }
        } else {
            None
        };
        let mut entry = Map::new();
        entry.insert(
            "index".into(),
            json!(chars.first().map(|c| c.to_string()).unwrap_or_default()),
        );
        entry.insert(
            "worktree".into(),
            json!(chars.get(1).map(|c| c.to_string()).unwrap_or_default()),
        );
        entry.insert(
            "path".into(),
            json!(row.chars().skip(3).collect::<String>()),
        );
        entry.insert("from".into(), json!(old));
        rows.push(entry);
    }
    if !names.is_empty() && !rows.is_empty() {
        let paths: Vec<String> = rows
            .iter()
            .map(|r| r["path"].as_str().unwrap_or_default().to_string())
            .collect();
        let mut filtered: Vec<String> = Vec::new();
        let command: Vec<String> = ["check-attr", "-z", "filter", "--"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut prefix: Vec<String> = GIT.iter().map(|s| s.to_string()).collect();
        prefix.extend(read_only_args());
        prefix.extend(no_filters(names));
        prefix.extend(command.iter().cloned());
        let groups = crate::osutil::git_batches(&prefix, &paths)
            .map_err(|exc| WorkbenchError::with_status(exc, 409))?;
        for group in &groups {
            let mut args: Vec<&str> = command.iter().map(String::as_str).collect();
            args.extend(group.iter().map(String::as_str));
            let out = read_git(root, &args, Some(names))?;
            let parts: Vec<&str> = out.split('\0').collect();
            let mut k = 0;
            while k + 2 < parts.len() {
                if names.iter().any(|n| n == parts[k + 2]) {
                    filtered.push(parts[k].to_string());
                }
                k += 3;
            }
        }
        for row in rows.iter_mut() {
            let path = row["path"].as_str().unwrap_or_default().to_string();
            let worktree = row["worktree"].as_str().unwrap_or_default().to_string();
            row.insert(
                "unchecked".into(),
                json!(filtered.contains(&path) && worktree != "?" && worktree != "D"),
            );
        }
    }
    Ok(rows)
}

/// (remote, remote ref) a push of *branch* that has an upstream goes to: the remote Git
/// pushes to (branch.<name>.pushRemote, remote.pushDefault, else its upstream's remote),
/// and there the branch it tracks when that is the upstream's remote, else the same name.
/// Freehand pushes exactly this one refspec, so it is also what the person is shown
/// before confirming. None without an upstream.
pub fn push_target(root: &Path, branch: &str) -> Option<(String, String)> {
    if branch.is_empty() || branch.starts_with('-') {
        return None;
    }
    let config = |key: &str| -> String {
        read_git(root, &["config", "--get", key], Some(&[]))
            .map(|out| out.trim().to_string())
            .unwrap_or_default()
    };
    let upstream_remote = config(&format!("branch.{branch}.remote"));
    if upstream_remote.is_empty() || upstream_remote == "." {
        return None;
    }
    let remote = {
        let push_remote = config(&format!("branch.{branch}.pushRemote"));
        if !push_remote.is_empty() {
            push_remote
        } else {
            let default = config("remote.pushDefault");
            if !default.is_empty() {
                default
            } else {
                upstream_remote.clone()
            }
        }
    };
    let merge = config(&format!("branch.{branch}.merge"));
    let reference = if remote == upstream_remote && merge.starts_with("refs/heads/") {
        merge
    } else {
        format!("refs/heads/{branch}")
    };
    Some((remote, reference))
}

pub fn git_status(cwd: &Path) -> Result<Map<String, Value>> {
    let root = git_root(cwd)?;
    let names = filters(&root);
    let rows = status_rows(&root, &names)?;
    // refs and history only: no file contents are converted
    let read = |args: &[&str]| read_git(&root, args, Some(&[]));
    let branch = read(&["branch", "--show-current"])?.trim().to_string();
    let branches: Vec<String> = read(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])?
        .lines()
        .map(str::to_string)
        .collect();
    let mut worktrees: Vec<Value> = Vec::new();
    for block in read(&["worktree", "list", "--porcelain"])?
        .trim()
        .split("\n\n")
    {
        let mut entry = Map::new();
        for line in block.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            entry.insert(key.to_string(), json!(value));
        }
        if entry.contains_key("worktree") {
            worktrees.push(Value::Object(entry));
        }
    }
    let log = if branches.is_empty() {
        String::new()
    } else {
        read(&["log", "-30", "--format=%h%x09%an%x09%ar%x09%s"])?
    };
    let (mut upstream, mut ahead, mut behind) = (String::new(), 0i64, 0i64);
    if let Ok(found) = read(&["rev-parse", "--abbrev-ref", "@{upstream}"]) {
        upstream = found.trim().to_string();
        if let Ok(counts) = read(&["rev-list", "--left-right", "--count", "HEAD...@{upstream}"]) {
            let parts: Vec<i64> = counts
                .split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect();
            if parts.len() == 2 {
                ahead = parts[0];
                behind = parts[1];
            }
        }
    }
    let target = if upstream.is_empty() {
        None
    } else {
        push_target(&root, &branch)
    };
    let mut out = Map::new();
    out.insert("root".into(), json!(root.to_string_lossy()));
    out.insert("branch".into(), json!(branch));
    out.insert("branches".into(), json!(branches));
    out.insert(
        "files".into(),
        Value::Array(rows.into_iter().map(Value::Object).collect()),
    );
    out.insert("log".into(), json!(log));
    out.insert("upstream".into(), json!(upstream));
    out.insert("ahead".into(), json!(ahead));
    out.insert("behind".into(), json!(behind));
    out.insert("worktrees".into(), Value::Array(worktrees));
    out.insert(
        "push_to".into(),
        json!(match &target {
            Some((remote, reference)) => {
                format!(
                    "{remote}/{}",
                    reference.strip_prefix("refs/heads/").unwrap_or(reference)
                )
            }
            None => String::new(),
        }),
    );
    out.insert(
        "remotes".into(),
        json!(read(&["remote"])?.lines().collect::<Vec<_>>()),
    );
    out.insert(
        "stashes".into(),
        json!(read(&["stash", "list"])?.lines().collect::<Vec<_>>()),
    );
    Ok(out)
}

/// `shlex.split`: POSIX rules, except on Windows where a backslash is literal (a
/// Windows path in an MCP command keeps its separators); an unterminated quote is the
/// ValueError the original reports.
pub fn shlex_split(text: &str) -> std::result::Result<Vec<String>, String> {
    crate::osutil::split_command(text)
}

pub fn parse_mcp(command: &str, pairs: &str) -> Result<(Vec<String>, Map<String, Value>)> {
    let argv = shlex_split(command)
        .map_err(|exc| WorkbenchError::new(format!("Check the quotes: {exc}")))?;
    let entries = shlex_split(pairs)
        .map_err(|exc| WorkbenchError::new(format!("Check the quotes: {exc}")))?;
    require(
        entries.iter().all(|item| {
            item.contains('=') && !item.split('=').next().unwrap_or_default().is_empty()
        }),
        "Use NAME=VALUE for each entry.",
    )?;
    let mut map = Map::new();
    for item in entries {
        let (name, value) = item.split_once('=').unwrap_or((&item, ""));
        map.insert(name.to_string(), json!(value));
    }
    Ok((argv, map))
}

/// The person's own commands for a project (Run in the header), from their config.json,
/// never from the repository: opening a folder runs nothing from it.
pub fn scripts(project: Option<&str>) -> Vec<Map<String, Value>> {
    let saved = session::load_settings();
    let items = project.and_then(|project| {
        saved
            .get("project_scripts")
            .and_then(Value::as_object)
            .and_then(|all| all.get(project))
    });
    match items {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.as_object().cloned())
            .collect(),
        _ => Vec::new(),
    }
}

pub fn save_scripts(project: &str, items: &Value) -> Result<Vec<Map<String, Value>>> {
    let items = items.as_array().filter(|items| items.len() <= 30);
    require(items.is_some(), "Save up to 30 scripts.")?;
    let mut clean: Vec<Map<String, Value>> = Vec::new();
    for item in items.expect("checked above") {
        require(item.is_object(), "Invalid script.")?;
        let name = py_str(item.get("name")).trim().to_string();
        let command = py_str(item.get("command")).trim().to_string();
        require(
            !name.is_empty()
                && !command.is_empty()
                && name.chars().count() <= 60
                && command.chars().count() <= 4000
                && !command.contains('\n'),
            "Each script needs a name (up to 60 characters) and one command line.",
        )?;
        let mut row = Map::new();
        row.insert("name".into(), json!(name));
        row.insert("command".into(), json!(command));
        row.insert("setup".into(), json!(truthy(item.get("setup"))));
        clean.push(row);
    }
    let mut saved = session::load_settings()
        .get("project_scripts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if clean.is_empty() {
        saved.shift_remove(project);
    } else {
        saved.insert(
            project.to_string(),
            Value::Array(clean.iter().cloned().map(Value::Object).collect()),
        );
    }
    session::save_setting("project_scripts", Value::Object(saved)).map_err(WorkbenchError::new)?;
    Ok(clean)
}

pub const ADVANCED: [&str; 24] = [
    "provider",
    "model",
    "api_base",
    "api_key_env",
    "auth",
    "reasoning_effort",
    "gateway",
    "request_extra",
    "bash_timeout_s",
    "retry_budget_s",
    "shell_environment_policy",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "compaction",
    "judge",
    "memory",
    "context_window",
    "max_output_tokens",
    "image_max_bytes",
    "model_options",
    "service_tier",
    "user_agent",
];

fn locked(path: &Path) -> bool {
    if let Ok(file) = std::fs::File::open(session::session_lock_path(path)) {
        if matches!(
            crate::osutil::lock_file(&file, false, false),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock
        ) {
            return true;
        }
        crate::osutil::unlock_file(&file);
    }
    false
}

/// Python's csv.reader over *text*: quoted fields, doubled quotes, embedded newlines.
pub fn csv_rows(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut in_quotes = false;
    let mut field_started = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else if c == '"' && !field_started {
            in_quotes = true;
            field_started = true;
        } else if c == delimiter {
            row.push(std::mem::take(&mut field));
            field_started = false;
        } else if c == '\r' || c == '\n' {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut field));
            field_started = false;
            rows.push(std::mem::take(&mut row));
        } else {
            field.push(c);
            field_started = true;
        }
    }
    if field_started || !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

pub struct Workbench {
    hub: Mutex<Option<Weak<Hub>>>,
    started: f64,
    pub terminals: Mutex<HashMap<String, Arc<Terminal>>>,
    lock: Mutex<()>,
}

impl Workbench {
    pub fn new() -> Self {
        let _ = std::fs::create_dir_all(auth::home());
        Workbench {
            hub: Mutex::new(None),
            started: now_s(),
            terminals: Mutex::new(HashMap::new()),
            lock: Mutex::new(()),
        }
    }

    pub fn attach(&self, hub: Weak<Hub>) {
        *self.hub.lock().unwrap_or_else(|e| e.into_inner()) = Some(hub);
    }

    fn hub(&self) -> Arc<Hub> {
        self.hub
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
            .expect("workbench attached to its hub")
    }

    fn context(&self, data: &Map<String, Value>) -> WResult<(Arc<Controller>, PathBuf)> {
        let sid = data
            .get("session")
            .and_then(Value::as_str)
            .unwrap_or_default();
        require_status(!sid.is_empty(), "Open or create a conversation first.", 409)?;
        let c = self.hub().controller(sid)?;
        let cwd = resolve(Path::new(
            &py_str(c.agent_cfg().get("workdir")).if_empty_path(c.cwd()),
        ));
        require_status(
            cwd.is_dir(),
            "The working folder is missing. Restore it or start a conversation in another folder.",
            409,
        )?;
        Ok((c, cwd))
    }

    /// A conversation's folder and project, or, before there is a conversation, a project
    /// of the sidebar.
    fn place(
        &self,
        data: &Map<String, Value>,
    ) -> WResult<(Option<Arc<Controller>>, PathBuf, Option<String>)> {
        if truthy(data.get("session")) {
            let (c, cwd) = self.context(data)?;
            let project = session::project_path(&session::info(c.dir()))
                .and_then(|v| v.as_str().map(str::to_string));
            return Ok((Some(c), cwd, project));
        }
        let raw = data
            .get("folder")
            .and_then(Value::as_str)
            .unwrap_or_default();
        require_status(!raw.is_empty(), "Choose a project first.", 409)?;
        let folder = resolve(&expand_user(Path::new(raw)));
        let hub = self.hub();
        let listed: Vec<String> = hub
            .projects(Some(&hub.cwd), 1_000_000, &[], None)
            .iter()
            .filter_map(|p| p.get("path").and_then(Value::as_str))
            .map(|p| resolve(Path::new(p)).to_string_lossy().into_owned())
            .collect();
        require_status(
            listed.contains(&folder.to_string_lossy().into_owned()) && folder.is_dir(),
            "That folder is not a project of the sidebar.",
            404,
        )?;
        let project = folder.to_string_lossy().into_owned();
        Ok((None, folder, Some(project)))
    }

    pub fn idle_folder(&self, cwd: &Path, terminals: bool) -> WResult<()> {
        let cwd = resolve(cwd);
        if terminals {
            let running = self
                .terminals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .any(|t| resolve(Path::new(&t.cwd)) == cwd && t.poll().is_none());
            require_status(
                !running,
                "Close terminals in this working folder before moving or removing it.",
                409,
            )?;
        }
        for c in self.hub().controllers() {
            let workdir = py_str(c.agent_cfg().get("workdir"));
            let folder = if workdir.is_empty() {
                c.cwd().to_path_buf()
            } else {
                PathBuf::from(workdir)
            };
            if resolve(&folder) == cwd {
                c.idle()?;
            }
        }
        for record in all_records(false) {
            let record_cwd = py_str(record.get("cwd"));
            let record_cwd = if record_cwd.is_empty() {
                "/".to_string()
            } else {
                record_cwd
            };
            if resolve(Path::new(&record_cwd)) == cwd {
                let path = py_str(record.get("path"));
                require_status(
                    !locked(Path::new(&path)),
                    "A session is working in this folder.",
                    409,
                )?;
            }
        }
        Ok(())
    }

    pub fn terminals_running(&self) -> bool {
        self.terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|t| t.poll().is_none())
    }

    pub fn close(&self) {
        let terminals: Vec<Arc<Terminal>> = self
            .terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for term in terminals {
            term.close();
        }
    }

    pub fn config_problem() -> Option<String> {
        session::read_settings().err().map(|e| e.0)
    }

    pub fn get(&self, action: &str, data: &Map<String, Value>) -> WResult<Map<String, Value>> {
        let hub = self.hub();
        match action {
            "connections" => return Ok(connections::overview()?),
            "state" => {
                return workbench_state::read()
                    .map_err(|e| Failure::Workbench(WorkbenchError::new(e)))
            }
            "health" => {
                let mut out = Map::new();
                out.insert("version".into(), json!(crate::agent::VERSION));
                out.insert("pid".into(), json!(std::process::id()));
                out.insert("started".into(), json!(self.started));
                out.insert("busy".into(), json!(hub.busy()));
                out.insert("build".into(), json!(hub.build()));
                out.insert("home".into(), json!(auth::home().to_string_lossy()));
                out.insert("git".into(), json!(which_git()));
                out.insert("disk_free".into(), json!(disk_free(&auth::home())));
                out.insert("ui_bytes".into(), json!(workbench_state::size()));
                out.insert(
                    "terminals".into(),
                    json!(self
                        .terminals
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .len()),
                );
                out.insert("config_ok".into(), json!(Self::config_problem().is_none()));
                out.insert(
                    "config_error".into(),
                    Self::config_problem()
                        .map(|e| json!(e))
                        .unwrap_or(Value::Null),
                );
                return Ok(out);
            }
            "trash" => {
                let items: Vec<Value> = all_records(true)
                    .iter()
                    .map(|s| {
                        json!({
                            "id": s.get("id").cloned().unwrap_or(Value::Null),
                            "title": s.get("title").cloned().unwrap_or(Value::Null),
                            "cwd": s.get("cwd").cloned().unwrap_or(Value::Null),
                            "updated": s.get("updated").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect();
                return Ok(obj(json!({"items": items})));
            }
            "workspaces" => {
                let mut records = all_records(false);
                records.extend(all_records(true));
                let mut rows: Vec<Value> = Vec::new();
                let root = auth::home().join("workspaces");
                let mut paths: Vec<PathBuf> = std::fs::read_dir(&root)
                    .map(|entries| entries.flatten().map(|e| e.path()).collect())
                    .unwrap_or_default();
                paths.sort();
                for path in paths {
                    if !path.is_dir() || crate::osutil::is_link(&path) {
                        continue;
                    }
                    let (size, count, cut) = inventory(&path);
                    let owners: Vec<Value> = records
                        .iter()
                        .filter(|s| {
                            let cwd = py_str(s.get("cwd"));
                            resolve(Path::new(if cwd.is_empty() { "/" } else { &cwd }))
                                == resolve(&path)
                        })
                        .map(|s| {
                            json!({
                                "id": s.get("id").cloned().unwrap_or(Value::Null),
                                "title": s.get("title").cloned().unwrap_or(Value::Null),
                                "trash": s.get("trash").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect();
                    rows.push(json!({
                        "id": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                        "path": path.to_string_lossy(),
                        "bytes": size, "files": count, "partial": cut, "owners": owners,
                    }));
                }
                return Ok(obj(
                    json!({"items": rows, "free": disk_free(&auth::home())}),
                ));
            }
            "usage" | "tasks" => {
                let seen: Map<String, Value> = workbench_state::read()
                    .ok()
                    .and_then(|state| {
                        state
                            .get("freehand.seen")
                            .and_then(Value::as_str)
                            .and_then(|text| serde_json::from_str::<Value>(text).ok())
                    })
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                let mut rows: Vec<Value> = Vec::new();
                for s in hub.listed_sessions() {
                    let mut row = hub.row(&s);
                    let meta = s
                        .get("meta")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let path = py_str(s.get("path"));
                    let busy = truthy(row.get("busy")) || locked(Path::new(&path));
                    row.insert("busy".into(), json!(busy));
                    let ended = read_json(&Path::new(&path).join(".state").join("workbench.json"));
                    let outcome = ended.get("outcome").cloned().unwrap_or(Value::Null);
                    let mut state = if truthy(Some(&outcome)) {
                        py_str(Some(&outcome))
                    } else {
                        py_str(meta.get("status"))
                    };
                    if !busy && meta.get("status").and_then(Value::as_str) == Some("running") {
                        state = "interrupted".to_string();
                    }
                    let config = read_json(&Path::new(&path).join("config.json"));
                    let service = ui::service_text(&config, &py_str(meta.get("auth")));
                    row.insert(
                        "updated".into(),
                        s.get("updated").cloned().unwrap_or(Value::Null),
                    );
                    row.insert(
                        "cost".into(),
                        meta.get("cost_usd").cloned().unwrap_or(json!(0)),
                    );
                    row.insert(
                        "cost_known".into(),
                        meta.get("cost_known").cloned().unwrap_or(json!(true)),
                    );
                    row.insert(
                        "model".into(),
                        config.get("model").cloned().unwrap_or(json!("")),
                    );
                    // A plan is not billed by the token: its cost is what the same use
                    // would cost by key.
                    row.insert(
                        "plan".into(),
                        json!(ui::PLAN_SERVICES.contains(&service.as_str())),
                    );
                    row.insert("service".into(), json!(service));
                    row.insert(
                        "input".into(),
                        meta.get("input_tokens").cloned().unwrap_or(json!(0)),
                    );
                    row.insert(
                        "output".into(),
                        meta.get("output_tokens").cloned().unwrap_or(json!(0)),
                    );
                    row.insert("status".into(), json!(state));
                    row.insert(
                        "seen".into(),
                        seen.get(&py_str(s.get("id"))).cloned().unwrap_or(json!(0)),
                    );
                    row.insert(
                        "summary".into(),
                        json!(if py_str(Some(&outcome)) == state {
                            py_str(ended.get("summary"))
                        } else {
                            String::new()
                        }),
                    );
                    let c = hub.controller_opt(&py_str(s.get("id")));
                    if busy {
                        // For Activity: since when, and what it is at now.
                        let live = c
                            .as_ref()
                            .map(|c| c.agent_meta())
                            .unwrap_or_else(|| meta.clone());
                        let since = c
                            .as_ref()
                            .and_then(|c| {
                                let asked = c.asked_at();
                                if asked != 0.0 {
                                    Some(asked)
                                } else {
                                    c.elsewhere_since()
                                }
                            })
                            .map(|at| json!(at))
                            .unwrap_or_else(|| {
                                s.get("asked")
                                    .cloned()
                                    .filter(|v| truthy(Some(v)))
                                    .unwrap_or_else(|| {
                                        s.get("updated").cloned().unwrap_or(Value::Null)
                                    })
                            });
                        row.insert("since".into(), since);
                        row.insert(
                            "doing".into(),
                            c.as_ref()
                                .filter(|c| c.busy())
                                .and_then(|c| c.doing())
                                .map(Value::Object)
                                .unwrap_or(Value::Null),
                        );
                        row.insert(
                            "steps".into(),
                            live.get("model_calls").cloned().unwrap_or(json!(0)),
                        );
                        row.insert(
                            "commands".into(),
                            live.get("bash_calls").cloned().unwrap_or(json!(0)),
                        );
                    }
                    rows.push(Value::Object(row));
                }
                return Ok(obj(json!({
                    "items": rows,
                    "note": "Local session estimates, not a provider bill or remaining subscription quota.",
                })));
            }
            "limits" => {
                let mut rows: Vec<Value> = Vec::new();
                for cred in hub.credentials() {
                    // A service nothing can report on has no row: none is made up.
                    let found = if truthy(cred.get("present")) {
                        limits::read(
                            &py_str(cred.get("id")),
                            data.get("fresh").and_then(Value::as_str) == Some("1"),
                        )
                    } else {
                        None
                    };
                    if let Some(Value::Object(found)) = found {
                        let mut row = Map::new();
                        row.insert("id".into(), cred.get("id").cloned().unwrap_or(Value::Null));
                        row.insert(
                            "name".into(),
                            cred.get("name").cloned().unwrap_or(Value::Null),
                        );
                        row.extend(found);
                        rows.push(Value::Object(row));
                    }
                }
                return Ok(obj(json!({"items": rows})));
            }
            "model-metadata" => {
                let model = data.get("model").cloned().unwrap_or(json!(""));
                require(
                    model.as_str().is_some_and(|m| m.chars().count() <= 500),
                    "Invalid model ID.",
                )?;
                let model = model.as_str().unwrap_or_default().to_string();
                return Ok(obj(json!({
                    "model": model,
                    "metadata": session::model_metadata(&model, None),
                })));
            }
            "advanced" => {
                let settings = session::read_settings()
                    .map_err(|e| Failure::Workbench(WorkbenchError::new(e.0)))?;
                // Arbitrary request bodies may contain credentials. Only the
                // routing/knob allowlist is returned.
                let values: Map<String, Value> = settings
                    .into_iter()
                    .filter(|(k, _)| ADVANCED.contains(&k.as_str()))
                    .collect();
                let defaults_models: Map<String, Value> = session::DEFAULT_MODELS
                    .iter()
                    .map(|(provider, model)| {
                        (
                            provider.to_string(),
                            model.map(|m| json!(m)).unwrap_or(Value::Null),
                        )
                    })
                    .collect();
                return Ok(obj(json!({
                    "values": values,
                    "defaults": {
                        "models": defaults_models,
                        "reasoning_effort": crate::agent::default_config()
                            .get("reasoning_effort").cloned().unwrap_or(Value::Null),
                    },
                    "providers": ["openai-responses", "openai-chat", "anthropic", "copilot"],
                })));
            }
            "skills" => {
                let root = auth::home().join("skills");
                let mut paths: Vec<PathBuf> = Vec::new();
                if let Ok(entries) = std::fs::read_dir(&root) {
                    for entry in entries.flatten() {
                        paths.push(entry.path().join("SKILL.md"));
                    }
                }
                paths.sort();
                let mut rows: Vec<Value> = Vec::new();
                for path in paths {
                    if !path.is_file()
                        || crate::osutil::is_link(&path)
                        || path.parent().is_some_and(crate::osutil::is_link)
                        || std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 1_000_000
                    {
                        continue;
                    }
                    let Ok(text) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    rows.push(json!({
                        "name": path.parent()
                            .and_then(|p| p.file_name())
                            .map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                        "text": text,
                        "path": path.to_string_lossy(),
                    }));
                }
                return Ok(obj(json!({"items": rows})));
            }
            "git-summary" | "scripts" => {
                let (_, cwd, project) = self.place(data)?;
                if action == "scripts" {
                    return Ok(obj(json!({
                        "items": scripts(project.as_deref()),
                        "project": project,
                    })));
                }
                return Ok(gitflow::summary(
                    &cwd,
                    data.get("pr").and_then(Value::as_str) != Some("0"),
                )?);
            }
            _ => {}
        }
        let (c, cwd) = self.context(data)?;
        match action {
            "files" => {
                let base = if data.get("root").and_then(Value::as_str) == Some("session") {
                    c.dir().to_path_buf()
                } else {
                    cwd.clone()
                };
                let folder = inside(
                    &base,
                    data.get("path").and_then(Value::as_str).unwrap_or("."),
                    true,
                )?;
                require(folder.is_dir(), "Select a directory.")?;
                let mut entries: Vec<PathBuf> = std::fs::read_dir(&folder)
                    .map(|read| read.flatten().map(|e| e.path()).collect())
                    .unwrap_or_default();
                entries.sort_by(|a, b| {
                    let key = |p: &PathBuf| {
                        (
                            !p.is_dir(),
                            p.file_name()
                                .map(|n| n.to_string_lossy().to_lowercase())
                                .unwrap_or_default(),
                        )
                    };
                    key(a).cmp(&key(b))
                });
                let mut rows: Vec<Value> = Vec::new();
                for path in entries {
                    if rows.len() >= 2000 {
                        break;
                    }
                    if path.file_name().is_some_and(|n| n == ".git") {
                        continue;
                    }
                    let resolved = resolve(&path);
                    let base_resolved = resolve(&base);
                    if resolved != base_resolved && !resolved.starts_with(&base_resolved) {
                        continue;
                    }
                    if let Ok(meta) = path.metadata() {
                        rows.push(json!({
                            "name": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                            "path": path.to_string_lossy(),
                            "directory": path.is_dir(),
                            "bytes": meta.len(),
                            "modified": meta.modified().ok()
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_secs_f64()).unwrap_or(0.0),
                            "symlink": crate::osutil::is_link(&path),
                        }));
                    }
                }
                Ok(obj(json!({
                    "root": base.to_string_lossy(),
                    "folder": folder.to_string_lossy(),
                    "cut": rows.len() == 2000,
                    "items": rows,
                })))
            }
            "git" => Ok(git_status(&cwd)?),
            "git-commit" => {
                let revision = data
                    .get("commit")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                require(
                    (4..=64).contains(&revision.len())
                        && revision.chars().all(|c| c.is_ascii_hexdigit()),
                    "Invalid commit ID.",
                )?;
                let patch = read_git(
                    &git_root(&cwd)?,
                    &[
                        "show",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--no-color",
                        revision,
                        "--",
                    ],
                    None,
                )?;
                Ok(obj(json!({
                    "patch": patch.chars().take(400_000).collect::<String>(),
                    "cut": patch.chars().count() > 400_000,
                })))
            }
            "git-diff" => {
                let root = git_root(&cwd)?;
                let file = git_entry(
                    &root,
                    data.get("path").and_then(Value::as_str).unwrap_or("."),
                )?;
                let path = file
                    .strip_prefix(&root)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let staged = data.get("staged").and_then(Value::as_str) == Some("1");
                let patch = if data.get("untracked").and_then(Value::as_str) == Some("1")
                    && file.is_symlink()
                {
                    // Selecting a symbolic link shows its stored target path.
                    format!(
                        "+{}",
                        std::fs::read_link(&file)
                            .map(|target| target.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    )
                } else if data.get("untracked").and_then(Value::as_str) == Some("1") {
                    require_status(file.exists(), "That path no longer exists.", 404)?;
                    require(
                        file.is_file()
                            && std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0) <= 1_000_000,
                        "This file is too large to show as a diff.",
                    )?;
                    match std::fs::read_to_string(&file) {
                        Ok(text) => text
                            .lines()
                            .map(|line| format!("+{line}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        Err(_) => "Binary file. Open the file preview instead.".to_string(),
                    }
                } else {
                    let mut args = vec![
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--no-color",
                        "--ignore-submodules=dirty",
                    ];
                    if staged {
                        args.push("--cached");
                    }
                    args.push("--");
                    args.push(&path);
                    read_git(&root, &args, None)?
                };
                Ok(obj(json!({
                    "patch": patch.chars().take(400_000).collect::<String>(),
                    "cut": patch.chars().count() > 400_000,
                    "path": path,
                })))
            }
            "terminals" => {
                let after = py_float(data.get("after")) as i64;
                let wanted = data.get("id").and_then(Value::as_str).unwrap_or_default();
                let items: Vec<Value> = self
                    .terminals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .filter(|t| t.owner == c.dir_name() && (wanted.is_empty() || wanted == t.id))
                    .map(|t| Value::Object(t.read(after)))
                    .collect();
                Ok(obj(json!({"items": items})))
            }
            "csv" => {
                let path = inside(
                    &cwd,
                    data.get("path").and_then(Value::as_str).unwrap_or_default(),
                    true,
                )?;
                require(
                    path.is_file()
                        && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) <= 2_000_000,
                    "CSV preview is limited to 2 MB.",
                )?;
                let bytes = std::fs::read(&path).unwrap_or_default();
                let text = String::from_utf8(
                    bytes
                        .strip_prefix(b"\xef\xbb\xbf")
                        .unwrap_or(&bytes)
                        .to_vec(),
                )
                .map_err(|_| WorkbenchError::new("CSV must be UTF-8 encoded."))?;
                let delimiter = if path
                    .extension()
                    .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("tsv"))
                {
                    '\t'
                } else {
                    ','
                };
                let mut rows: Vec<Vec<String>> = Vec::new();
                for row in csv_rows(&text, delimiter) {
                    rows.push(row.into_iter().take(100).collect());
                    if rows.len() > 1000 {
                        break;
                    }
                }
                let cut = rows.len() > 1000;
                rows.truncate(1000);
                Ok(obj(json!({
                    "rows": rows, "cut": cut, "path": path.to_string_lossy(),
                })))
            }
            _ => Err(WorkbenchError::with_status("Not found.", 404).into()),
        }
    }
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

trait IfEmptyPath {
    fn if_empty_path(self, fallback: &Path) -> String;
}

impl IfEmptyPath for String {
    fn if_empty_path(self, fallback: &Path) -> String {
        if self.is_empty() {
            fallback.to_string_lossy().into_owned()
        } else {
            self
        }
    }
}

fn which_git() -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join("git").is_file()))
        .unwrap_or(false)
}

fn disk_free(path: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap_or_default();
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } == 0 {
            return stat.f_bavail as u64 * stat.f_frsize as u64;
        }
    }
    let _ = path;
    0
}

impl Workbench {
    pub fn post(&self, action: &str, data: &Map<String, Value>) -> WResult<Map<String, Value>> {
        if matches!(
            action,
            "state"
                | "endpoint-key"
                | "advanced"
                | "connection"
                | "connection-models"
                | "limits-install"
        ) {
            return self.post_inner(action, data);
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.post_inner(action, data)
    }

    fn post_inner(&self, action: &str, data: &Map<String, Value>) -> WResult<Map<String, Value>> {
        let hub = self.hub();
        match action {
            "connection" | "connection-models" => {
                if action == "connection-models" {
                    // connections.models is async in the port; the handler thread blocks.
                    let data = data.clone();
                    let cwd = hub.cwd.clone();
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| WorkbenchError::new(e.to_string()))?;
                    return Ok(runtime.block_on(connections::models(&data, &cwd))?);
                }
                return Ok(connections::mutate(data)?);
            }
            "limits-install" => {
                // Minutes of npm: not under the lock the other actions share.
                require(
                    data.get("confirm") == Some(&Value::Bool(true)),
                    "Confirm the installation first.",
                )?;
                return Ok(obj(limits::install(&py_str(data.get("service")))));
            }
            "state" => {
                return workbench_state::patch(
                    data.get("changes").unwrap_or(&Value::Null),
                    data.get("client").unwrap_or(&json!("")),
                    data.get("seq").unwrap_or(&json!(0)),
                )
                .map_err(|e| Failure::Workbench(WorkbenchError::new(e)));
            }
            "restore" => {
                let name = data.get("id").and_then(Value::as_str).unwrap_or_default();
                require(valid_entry_name(name), "Invalid trash entry.")?;
                let source = inside(&auth::home().join("trash"), name, true)?;
                require(
                    source.is_dir() && source.join("session.json").is_file(),
                    "Not a session.",
                )?;
                let target = session::sessions_dir().join(name);
                require_status(
                    !target.exists(),
                    "A session already has this name; nothing was overwritten.",
                    409,
                )?;
                move_path(&source, &target)?;
                return Ok(obj(json!({"id": name})));
            }
            "cleanup" => {
                let root = auth::home().join("workspaces");
                let path = inside(
                    &root,
                    data.get("id").and_then(Value::as_str).unwrap_or_default(),
                    true,
                )?;
                require(
                    path.parent() == Some(resolve(&root).as_path()) && path.is_dir(),
                    "Select a workspace.",
                )?;
                require(
                    data.get("confirm").and_then(Value::as_str)
                        == path.file_name().map(|n| n.to_str()).unwrap_or_default(),
                    "Type the workspace ID to confirm removal.",
                )?;
                let mut records = all_records(false);
                records.extend(all_records(true));
                let refs = records.iter().any(|s| {
                    let cwd = py_str(s.get("cwd"));
                    resolve(Path::new(if cwd.is_empty() { "/" } else { &cwd })) == resolve(&path)
                });
                require_status(
                    !refs,
                    "This workspace is still owned by sessions (including Trash). Restore or remove them first.",
                    409,
                )?;
                self.idle_folder(&path, true)?;
                // By its own name under the folder, not the resolved path: a link there
                // is removed, never followed.
                let name = path
                    .file_name()
                    .map(|n| n.to_os_string())
                    .unwrap_or_default();
                safepath::remove(&root, &root.join(name))
                    .map_err(|e| WorkbenchError::new(e.to_string()))?;
                return Ok(obj(json!({"ok": true})));
            }
            "purge" => {
                let name = data.get("id").and_then(Value::as_str).unwrap_or_default();
                require(valid_entry_name(name), "Invalid trash entry.")?;
                require(
                    data.get("confirm").and_then(Value::as_str) == Some(name),
                    "Type the session ID to permanently delete it.",
                )?;
                let path = inside(&auth::home().join("trash"), name, true)?;
                require(path.join("session.json").is_file(), "Not a session.")?;
                let trash = auth::home().join("trash");
                require(!crate::osutil::is_link(&trash.join(name)), "Not a session.")?;
                safepath::remove(&trash, &trash.join(name))
                    .map_err(|e| WorkbenchError::new(e.to_string()))?;
                return Ok(obj(json!({"ok": true})));
            }
            "endpoint-key" => {
                let name = data.get("name").and_then(Value::as_str).unwrap_or_default();
                require(
                    valid_endpoint_key_name(name),
                    "Use an uppercase environment-variable name, such as CUSTOM_API_KEY.",
                )?;
                let key = data.get("key");
                require(
                    key.is_none_or(|k| {
                        k.is_null()
                            || k.as_str().is_some_and(|s| {
                                let trimmed = s.trim();
                                !trimmed.is_empty() && trimmed.chars().count() <= 20000
                            })
                    }),
                    "Invalid API key.",
                )?;
                let key = key.and_then(Value::as_str).map(str::trim);
                auth::Store::new(None)
                    .set_api_key(name, key.filter(|k| !k.is_empty()))
                    .map_err(|e| WorkbenchError::new(e.to_string()))?;
                return Ok(obj(json!({"ok": true})));
            }
            "advanced" => {
                let values = data.get("values").and_then(Value::as_object);
                require(
                    values.is_some_and(|values| {
                        values.keys().all(|k| ADVANCED.contains(&k.as_str()))
                    }),
                    "Unknown advanced setting.",
                )?;
                let values = values.expect("checked above");
                require(
                    py_json_len(&Value::Object(values.clone())) <= 100_000,
                    "Settings are too large.",
                )?;
                validate_advanced(values)?;
                session::update_settings(|settings| {
                    for (key, value) in values {
                        if value.is_null() {
                            settings.shift_remove(key);
                        } else {
                            settings.insert(key.clone(), value.clone());
                        }
                    }
                    session::sync_connection(settings);
                })
                .map_err(WorkbenchError::new)?;
                return Ok(obj(json!({"ok": true})));
            }
            "skill" => {
                let name = data.get("name").and_then(Value::as_str).unwrap_or_default();
                require(
                    valid_skill_name(name),
                    "Use letters, numbers, dots, underscores or dashes for the skill name.",
                )?;
                let root = auth::home().join("skills");
                let path = inside(&root, name, false)?;
                require(
                    path.parent() == Some(resolve(&root).as_path()) && !crate::osutil::is_link(&path),
                    "Invalid skill folder.",
                )?;
                let target = path.join("SKILL.md");
                require(
                    !crate::osutil::is_link(&target),
                    "A linked skill cannot be edited here.",
                )?;
                if truthy(data.get("remove")) {
                    require(
                        data.get("confirm") == Some(&Value::Bool(true)),
                        "Confirm removal.",
                    )?;
                    std::fs::remove_file(&target)
                        .map_err(|e| WorkbenchError::new(e.to_string()))?;
                } else {
                    let text = data.get("text").and_then(Value::as_str).unwrap_or_default();
                    require(
                        !text.is_empty() && text.len() <= 1_000_000,
                        "Skill text is empty or too large.",
                    )?;
                    require_status(
                        !target.exists() || data.get("replace") == Some(&Value::Bool(true)),
                        "This skill exists. Confirm replacement.",
                        409,
                    )?;
                    std::fs::create_dir_all(&path)
                        .map_err(|e| WorkbenchError::new(e.to_string()))?;
                    let temp = path.join(".SKILL.md.tmp");
                    std::fs::write(&temp, text).map_err(|e| WorkbenchError::new(e.to_string()))?;
                    std::fs::rename(&temp, &target)
                        .map_err(|e| WorkbenchError::new(e.to_string()))?;
                }
                return Ok(obj(json!({"ok": true})));
            }
            "repair-config" => {
                require(
                    data.get("confirm") == Some(&Value::Bool(true))
                        && Self::config_problem().is_some(),
                    "Only an invalid config can be reset here.",
                )?;
                let path = session::settings_path();
                let backup = path.with_file_name(format!(
                    "config.recovery-{}.json",
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ));
                std::fs::rename(&path, &backup).map_err(|e| WorkbenchError::new(e.to_string()))?;
                session::write_settings(&Map::new())
                    .map_err(|e| WorkbenchError::new(e.to_string()))?;
                return Ok(obj(json!({"backup": backup.to_string_lossy()})));
            }
            "scripts" => {
                let (_, _, project) = self.place(data)?;
                require_status(
                    project.is_some(),
                    "Project scripts belong to a project; this conversation has none.",
                    409,
                )?;
                return Ok(obj(json!({
                    "items": save_scripts(&project.expect("checked above"), data.get("items").unwrap_or(&Value::Null))?,
                })));
            }
            _ => {}
        }
        let (c, cwd) = self.context(data)?;
        match action {
            "terminal" => {
                let operation = data
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if operation == "start" {
                    require_status(
                        self.terminals
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .len()
                            < 12,
                        "Close a terminal before opening another (maximum 12).",
                        409,
                    )?;
                    let command = data.get("command");
                    require(
                        command.is_none_or(|command| {
                            command.is_null()
                                || command.as_str().is_some_and(|s| s.chars().count() <= 4000)
                        }),
                        "A script is one command line of up to 4000 characters.",
                    )?;
                    let term =
                        Arc::new(Terminal::new(&cwd, &c.dir_name()).map_err(WorkbenchError::new)?);
                    if let Some(name) = data.get("name").and_then(Value::as_str) {
                        *term.name.lock().unwrap_or_else(|e| e.into_inner()) =
                            name.chars().take(60).collect();
                    }
                    self.terminals
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(term.id.clone(), Arc::clone(&term));
                    if let Some(command) = command.and_then(Value::as_str).filter(|s| !s.is_empty())
                    {
                        term.write(&format!("{}\r", command.trim()))
                            .map_err(WorkbenchError::new)?;
                    }
                    return Ok(term.read(0));
                }
                let id = data.get("id").and_then(Value::as_str).unwrap_or_default();
                let term = self
                    .terminals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(id)
                    .cloned();
                let Some(term) = term.filter(|t| t.owner == c.dir_name()) else {
                    return Err(WorkbenchError::with_status(
                        "No such terminal in this session.",
                        404,
                    )
                    .into());
                };
                match operation {
                    "input" => {
                        require(
                            data.get("text").is_some_and(Value::is_string),
                            "Terminal input must be text.",
                        )?;
                        term.write(data["text"].as_str().unwrap_or_default())
                            .map_err(WorkbenchError::new)?;
                    }
                    "resize" => term.resize(
                        py_float(data.get("rows").or(Some(&json!(30)))) as i64,
                        py_float(data.get("cols").or(Some(&json!(100)))) as i64,
                    ),
                    "close" => {
                        term.close();
                        self.terminals
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&term.id);
                    }
                    _ => return Err(WorkbenchError::new("Unknown terminal operation.").into()),
                }
                Ok(obj(json!({"ok": true})))
            }
            "open-folder" => {
                if crate::osutil::WINDOWS {
                    // os.startfile in the original: Explorer opens the folder and
                    // the call returns at once (its exit code says nothing).
                    let mut command = Command::new("explorer.exe");
                    command.arg(&cwd);
                    if command.spawn().is_err() {
                        return Err(WorkbenchError::with_status(
                            "Windows could not open this folder. Use Copy path instead.",
                            409,
                        )
                        .into());
                    }
                } else {
                    run(
                        &cwd,
                        &[
                            if cfg!(target_os = "macos") {
                                "/usr/bin/open".to_string()
                            } else {
                                "xdg-open".to_string()
                            },
                            cwd.to_string_lossy().into_owned(),
                        ],
                        20,
                    )?;
                }
                Ok(obj(json!({"ok": true})))
            }
            "editor" => {
                let editor = data
                    .get("editor")
                    .and_then(Value::as_str)
                    .filter(|e| !e.is_empty())
                    .unwrap_or("code");
                require(
                    matches!(editor, "code" | "cursor" | "windsurf" | "zed"),
                    "Choose a supported editor.",
                )?;
                let target = inside(
                    &cwd,
                    data.get("path").and_then(Value::as_str).unwrap_or("."),
                    true,
                )?;
                let line = py_float(data.get("line")).max(1.0) as i64;
                if crate::osutil::WINDOWS {
                    let command = windows_editor_command(
                        editor,
                        &target,
                        target.is_file().then_some(line),
                    )?;
                    run_editor(&cwd, &command, 20)?;
                } else {
                    let args = if target.is_file() && editor != "zed" {
                        vec![
                            editor.to_string(),
                            "--goto".to_string(),
                            format!("{}:{line}", target.to_string_lossy()),
                        ]
                    } else {
                        vec![editor.to_string(), target.to_string_lossy().into_owned()]
                    };
                    run(&cwd, &args, 20)?;
                }
                Ok(obj(json!({"ok": true})))
            }
            "save-as" | "promote" => {
                self.idle_folder(&cwd, false)?;
                let source = inside(
                    &cwd,
                    data.get("path").and_then(Value::as_str).unwrap_or("."),
                    true,
                )?;
                let raw = data
                    .get("destination")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                require(
                    raw.starts_with('~') || Path::new(raw).is_absolute(),
                    "Choose an absolute destination path.",
                )?;
                let target = resolve(&expand_user(Path::new(raw)));
                require_status(
                    !target.exists(),
                    "The destination already exists. Choose a new name; nothing was overwritten.",
                    409,
                )?;
                require(
                    target.parent().is_some_and(|p| p.is_dir()),
                    "The destination's parent folder does not exist.",
                )?;
                require(
                    target != source && !target.starts_with(&source),
                    "Choose a destination outside the source.",
                )?;
                if action == "promote" {
                    require(
                        session::project_path(&session::info(c.dir())).is_none_or(|v| v.is_null()),
                        "Only No project workspaces can be moved here.",
                    )?;
                    require(
                        source == cwd,
                        "Move the whole workspace, not a subdirectory.",
                    )?;
                }
                if action == "promote" && truthy(data.get("move")) {
                    self.idle_folder(&cwd, true)?;
                    require(
                        data.get("confirm") == Some(&Value::Bool(true)),
                        "Confirm moving the files; the old conversation stays in place.",
                    )?;
                    let mut records = all_records(false);
                    records.extend(all_records(true));
                    let refs = records
                        .iter()
                        .filter(|s| {
                            let record_cwd = py_str(s.get("cwd"));
                            resolve(Path::new(if record_cwd.is_empty() {
                                "/"
                            } else {
                                &record_cwd
                            })) == resolve(&cwd)
                        })
                        .count();
                    require_status(
                        refs == 1,
                        "This workspace is shared with another conversation or Trash entry. Copy it instead, so the other conversation keeps its files.",
                        409,
                    )?;
                    require(
                        !cwd.join(".git").is_file(),
                        "This is a linked worktree. Manage its location in Git instead.",
                    )?;
                    move_path(&cwd, &target)?;
                    let _ = std::fs::create_dir_all(&cwd);
                    hub.list_project(&json!(target.to_string_lossy()), true)?;
                    return Ok(obj(json!({
                        "path": target.to_string_lossy(),
                        "needs_trust": true, "original_kept": false,
                    })));
                }
                // Never follow links out of the selected tree while exporting an artifact.
                if source.is_dir() {
                    copy_tree(&source, &target)?;
                } else {
                    std::fs::copy(&source, &target)
                        .map_err(|e| WorkbenchError::new(e.to_string()))?;
                }
                if action == "promote" {
                    // Preserve the old working directory/context. The new project gets a
                    // fresh conversation.
                    hub.list_project(&json!(target.to_string_lossy()), true)?;
                    return Ok(obj(json!({
                        "path": target.to_string_lossy(),
                        "needs_trust": true, "original_kept": true,
                    })));
                }
                Ok(obj(json!({"path": target.to_string_lossy()})))
            }
            "git" => self.post_git(&cwd, data),
            _ => Err(WorkbenchError::with_status("Not found.", 404).into()),
        }
    }

    fn post_git(&self, cwd: &Path, data: &Map<String, Value>) -> WResult<Map<String, Value>> {
        self.idle_folder(cwd, false)?;
        let root = git_root(cwd)?;
        let operation = data
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let paths_value = data.get("paths").cloned().unwrap_or(json!([]));
        let paths = match &paths_value {
            Value::Array(items) if items.iter().all(Value::is_string) => items
                .iter()
                .filter_map(|p| p.as_str().map(str::to_string))
                .collect::<Vec<_>>(),
            _ if !truthy(Some(&paths_value)) => Vec::new(),
            _ => return Err(WorkbenchError::new("Invalid paths.").into()),
        };
        let raw_paths = paths;
        let mut paths: Vec<String> = Vec::new();
        for path in &raw_paths {
            paths.push(
                git_entry(&root, path)?
                    .strip_prefix(&root)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
        }
        let reference = py_str(data.get("branch"));
        let out: String;
        match operation {
            "stage" | "unstage" | "discard" => {
                require(!paths.is_empty(), "Select at least one file.")?;
                let mut args: Vec<&str> = Vec::new();
                match operation {
                    "stage" => args.extend(["add", "--"]),
                    "unstage" => {
                        if git(&root, &["rev-parse", "--verify", "HEAD"]).is_ok() {
                            args.extend(["restore", "--staged", "--"]);
                        } else {
                            args.extend(["rm", "--cached", "--"]);
                        }
                    }
                    _ => {
                        require(
                            data.get("confirm") == Some(&Value::Bool(true)),
                            "Confirm discarding these unstaged changes.",
                        )?;
                        args.extend(["restore", "--worktree", "--"]);
                    }
                }
                args.extend(paths.iter().map(String::as_str));
                out = git(&root, &args)?;
            }
            "commit-all" | "commit-push" | "push-auto" | "create-pr" | "merge-back" => {
                require(
                    operation == "commit-all" || data.get("confirm") == Some(&Value::Bool(true)),
                    "Confirm the push.",
                )?;
                let mut output = String::new();
                if matches!(operation, "commit-all" | "commit-push") {
                    output =
                        gitflow::commit_all(&root, data.get("message").unwrap_or(&Value::Null))?;
                }
                if matches!(operation, "commit-push" | "push-auto") {
                    output.push_str(&gitflow::push(&root, None, expect_of(data))?);
                }
                if operation == "create-pr" {
                    if data
                        .get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|m| !m.trim().is_empty())
                    {
                        output = gitflow::commit_all(
                            &root,
                            data.get("message").unwrap_or(&Value::Null),
                        )?;
                    }
                    let mut made = gitflow::create_pr(
                        &root,
                        data.get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                        data.get("body").and_then(Value::as_str).unwrap_or_default(),
                        expect_of(data),
                    )?;
                    made.insert("commit".into(), json!(output));
                    return Ok(made);
                }
                if operation == "merge-back" {
                    return Ok(gitflow::merge_back(&root)?);
                }
                return Ok(obj(json!({"output": output})));
            }
            "commit" => {
                let message = data
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                require(!message.trim().is_empty(), "Write a commit message.")?;
                let message: String = message.chars().take(10000).collect();
                out = git_timeout(&root, &["commit", "-m", &message], 120)?;
            }
            "remote-add" | "remote-remove" => {
                let name = data.get("name").and_then(Value::as_str).unwrap_or_default();
                require(valid_remote_name(name), "Choose a valid remote name.")?;
                require(
                    data.get("confirm") == Some(&Value::Bool(true)),
                    "Confirm the remote configuration change.",
                )?;
                if operation == "remote-add" {
                    let url = data.get("url").and_then(Value::as_str).unwrap_or_default();
                    require(
                        url.starts_with("https://") || valid_scp_url(url),
                        "Use an HTTPS or user@host:repository Git URL.",
                    )?;
                    if url.starts_with("https://") {
                        endpoint(&json!(url))?;
                    }
                    out = git(&root, &["remote", "add", name, url])?;
                } else {
                    out = git(&root, &["remote", "remove", name])?;
                }
            }
            "branch-delete" => {
                git(&root, &["check-ref-format", "--branch", &reference])?;
                require(
                    data.get("confirm") == Some(&Value::Bool(true)) && !reference.starts_with('-'),
                    "Confirm deleting the merged branch.",
                )?;
                out = git(&root, &["branch", "--delete", "--", &reference])?;
            }
            "fetch" | "pull" | "push" => {
                require(
                    data.get("confirm") == Some(&Value::Bool(true)),
                    "Confirm the remote operation.",
                )?;
                if operation == "push" {
                    let upstream = if truthy(data.get("upstream")) {
                        data.get("upstream")
                    } else {
                        None
                    };
                    out = gitflow::push(&root, upstream, expect_of(data))?;
                } else {
                    let extra: Vec<String> = if operation == "pull" {
                        vec!["--ff-only".to_string()]
                    } else {
                        Vec::new()
                    };
                    let mut args: Vec<&str> = vec![operation];
                    args.extend(extra.iter().map(String::as_str));
                    out = git_timeout(&root, &args, 120)?;
                }
            }
            "switch" | "branch" | "merge" | "worktree-add" => {
                git(&root, &["check-ref-format", "--branch", &reference])?;
                require(!reference.starts_with('-'), "Invalid branch.")?;
                if operation == "worktree-add" {
                    let parent = auth::home().join("worktrees");
                    let _ = std::fs::create_dir_all(&parent);
                    let stem: String = reference
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                                c
                            } else {
                                '-'
                            }
                        })
                        .take(60)
                        .collect();
                    let target = parent.join(format!(
                        "{stem}-{}",
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or(0)
                    ));
                    let output = git(
                        &root,
                        &[
                            "worktree",
                            "add",
                            "-b",
                            &reference,
                            &target.to_string_lossy(),
                        ],
                    )?;
                    self.hub()
                        .list_project(&json!(target.to_string_lossy()), true)?;
                    return Ok(obj(json!({
                        "output": output, "path": target.to_string_lossy(),
                    })));
                }
                let args: Vec<&str> = match operation {
                    "switch" => vec!["switch", &reference],
                    "branch" => vec!["switch", "-c", &reference],
                    _ => vec!["merge", "--no-edit", &reference],
                };
                out = git_timeout(&root, &args, 120)?;
            }
            "worktree-remove" => {
                let raw = data.get("path").and_then(Value::as_str);
                require(raw.is_some(), "Select a worktree.")?;
                let target = resolve(Path::new(raw.unwrap_or_default()));
                let status = git_status(&root)?;
                let known = status
                    .get("worktrees")
                    .and_then(Value::as_array)
                    .is_some_and(|worktrees| {
                        worktrees.iter().any(|w| {
                            w.get("worktree")
                                .and_then(Value::as_str)
                                .is_some_and(|p| resolve(Path::new(p)) == target)
                        })
                    });
                require(known, "Unknown worktree.")?;
                require(target != root, "Cannot remove the current worktree.")?;
                require(
                    data.get("confirm") == Some(&Value::Bool(true)),
                    "Confirm removing the clean worktree.",
                )?;
                self.idle_folder(&target, true)?;
                require_status(
                    !all_records(false).iter().any(|s| {
                        let cwd = py_str(s.get("cwd"));
                        resolve(Path::new(if cwd.is_empty() { "/" } else { &cwd })) == target
                    }),
                    "Move active conversations to Trash before removing their worktree.",
                    409,
                )?;
                out = git(
                    &root,
                    &["worktree", "remove", "--", &target.to_string_lossy()],
                )?;
            }
            "stash" | "stash-pop" => {
                out = if operation == "stash" {
                    git(&root, &["stash", "push", "-u"])?
                } else {
                    git(&root, &["stash", "pop"])?
                };
            }
            _ => return Err(WorkbenchError::new("Unknown Git operation.").into()),
        }
        Ok(obj(json!({"output": out})))
    }
}

/// `data.get("expect")`: a JSON null is Python's None, no expectation to check.
fn expect_of(data: &Map<String, Value>) -> Option<&Value> {
    data.get("expect").filter(|v| !v.is_null())
}

fn valid_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn valid_endpoint_key_name(name: &str) -> bool {
    // [A-Z_][A-Z0-9_]{0,100}
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_uppercase() || c == '_' => {}
        _ => return false,
    }
    name.chars().count() <= 101
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn valid_skill_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    name.chars().count() <= 81
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn valid_remote_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn valid_scp_url(url: &str) -> bool {
    // [A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+:[A-Za-z0-9_./-]+
    let Some((user, rest)) = url.split_once('@') else {
        return false;
    };
    let Some((host, path)) = rest.split_once(':') else {
        return false;
    };
    let name_ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    name_ok(user)
        && name_ok(host)
        && !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
}

/// `len(json.dumps(value))` with ensure_ascii, as Python spells it.
fn py_json_len(value: &Value) -> usize {
    fn dumps(value: &Value) -> String {
        match value {
            Value::Null => "null".to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            Value::String(s) => ascii_json_string(s),
            Value::Array(items) => format!(
                "[{}]",
                items.iter().map(dumps).collect::<Vec<_>>().join(", ")
            ),
            Value::Object(map) => format!(
                "{{{}}}",
                map.iter()
                    .map(|(k, v)| format!("{}: {}", ascii_json_string(k), dumps(v)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
    fn ascii_json_string(text: &str) -> String {
        let mut out = String::from("\"");
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                    let code = c as u32;
                    if code > 0xffff {
                        let v = code - 0x10000;
                        out.push_str(&format!(
                            "\\u{:04x}\\u{:04x}",
                            0xd800 + (v >> 10),
                            0xdc00 + (v & 0x3ff)
                        ));
                    } else {
                        out.push_str(&format!("\\u{code:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
    dumps(value).chars().count()
}

/// shutil.move: rename, falling back to copy+remove across filesystems.
fn move_path(source: &Path, target: &Path) -> Result<()> {
    if std::fs::rename(source, target).is_ok() {
        return Ok(());
    }
    if source.is_dir() {
        copy_tree(source, target)?;
        std::fs::remove_dir_all(source).map_err(|e| WorkbenchError::new(e.to_string()))?;
    } else {
        std::fs::copy(source, target).map_err(|e| WorkbenchError::new(e.to_string()))?;
        std::fs::remove_file(source).map_err(|e| WorkbenchError::new(e.to_string()))?;
    }
    Ok(())
}

/// shutil.copytree(symlinks=True, ignore=ignore_patterns(".git")).
fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target).map_err(|e| WorkbenchError::new(e.to_string()))?;
    let entries = std::fs::read_dir(source).map_err(|e| WorkbenchError::new(e.to_string()))?;
    for entry in entries.flatten() {
        if entry.file_name() == ".git" {
            continue;
        }
        let from = entry.path();
        let to = target.join(entry.file_name());
        let kind = entry
            .file_type()
            .map_err(|e| WorkbenchError::new(e.to_string()))?;
        if crate::osutil::is_link(&from) {
            #[cfg(unix)]
            {
                let link =
                    std::fs::read_link(&from).map_err(|e| WorkbenchError::new(e.to_string()))?;
                std::os::unix::fs::symlink(&link, &to)
                    .map_err(|e| WorkbenchError::new(e.to_string()))?;
            }
            #[cfg(not(unix))]
            {
                std::fs::copy(&from, &to).map_err(|e| WorkbenchError::new(e.to_string()))?;
            }
        } else if kind.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|e| WorkbenchError::new(e.to_string()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod git_entry_tests {
    #[allow(unused_imports)]
    use super::*;

    #[cfg(unix)]
    #[test]
    fn git_entry_keeps_the_link_itself_and_refuses_linked_ancestors() {
        let base = std::env::temp_dir().join(format!(
            "freehand-git-entry-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let root = resolve(&root);
        std::fs::write(root.join("target.md"), "original\n").unwrap();
        std::os::unix::fs::symlink("missing.md", root.join("link.md")).unwrap();
        // The final name may be a link to a missing target.
        assert_eq!(
            git_entry(&root, "link.md").unwrap(),
            root.join("link.md")
        );
        std::os::unix::fs::symlink(&base, root.join("directory-link")).unwrap();
        let err = git_entry(&root, "directory-link/file").unwrap_err();
        assert_eq!(err.status, 403);
        assert_eq!(err.message, "Git does not traverse symbolic links.");
        assert_eq!(git_entry(&root, "../outside").unwrap_err().status, 403);
        assert_eq!(git_entry(&root, "a/../../outside").unwrap_err().status, 403);
        assert!(git_entry(&root, "bad\npath").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod windows_editor_tests {
    use super::*;

    #[test]
    fn windows_editor_command_quotes_cmd_paths() {
        let path = Path::new(r"C:\work\some & notes.py");
        assert_eq!(
            windows_editor_command_with(
                "code",
                Some(r"C:\Tools\code.cmd".to_string()),
                path,
                Some(4)
            )
            .unwrap(),
            EditorCommand::Line(
                r#""C:\Tools\code.cmd" --goto "C:\work\some & notes.py:4""#.to_string()
            )
        );
        assert_eq!(
            windows_editor_command_with(
                "zed",
                Some(r"C:\Tools\zed.exe".to_string()),
                path,
                Some(4)
            )
            .unwrap(),
            EditorCommand::Argv(vec![
                r"C:\Tools\zed.exe".to_string(),
                r"C:\work\some & notes.py".to_string()
            ])
        );
        let err = windows_editor_command_with(
            "code",
            Some(r"C:\Tools\code.cmd".to_string()),
            Path::new(r"C:\work\100%.py"),
            None,
        )
        .unwrap_err();
        assert_eq!(err.status, 415);
        let err = windows_editor_command_with("code", None, path, None).unwrap_err();
        assert_eq!(err.status, 409);
    }
}
