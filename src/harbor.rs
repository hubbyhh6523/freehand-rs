//! Harbor adapter: the whole Freehand runtime runs inside the task container.
//!
//! ```text
//! harbor run -p tasks/<task> -a freehand.integrations.harbor:FreehandAgent -m gpt-6-astra \
//!     --ak reasoning_effort=high --ak api_base=http://<proxy>/v1
//! ```
//!
//! api_base includes the API version (".../v1"); a tagged proxy path keeps its tag, e.g.
//! `http://<host>:<port>/t/<job>/v1`. The host side only uploads the session dir (src/, prompt.md, config.json,
//! task.md), starts src/run.sh in the container, polls .state/meta.json for Harbor's token/cost fields, and
//! downloads the session dir into the trial's agent dir afterwards.
//!
//! Port of `integrations/harbor.py`. The external `harbor` SDK (`BaseAgent`/`BaseEnvironment`/`AgentContext`)
//! has no Rust counterpart here, so the agent is a plain struct and the environment is the
//! [`HarborEnvironment`] trait. TODO(SDK wiring): whoever drives benchmark runs implements that trait over the
//! real Harbor environment (exec/upload/download) and calls [`FreehandAgent::setup`]/[`FreehandAgent::run`];
//! in Python, importing the module without the package raises [`HARBOR_MISSING`].

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::agent;

/// The `ImportError` Python raises when the `harbor` package is absent, kept verbatim for whoever wires the SDK.
pub const HARBOR_MISSING: &str =
    "the Harbor adapter needs the harbor package, which Freehand does not install: \
    `pip install harbor` (Python 3.12 or later) in the environment that runs `harbor run`";

pub const ENV_NOTE: &str =
    "<environment>\ncwd: /app (the task's container; you are {user})\n</environment>\n\n";

/// `PKG`: the package directory holding `runtime/` and `prompt.md`. Python derives it from `__file__`; the Rust
/// binary has no package tree, so `$FREEHAND_PKG` names it, defaulting to the executable's directory.
pub fn pkg_dir() -> PathBuf {
    match std::env::var_os("FREEHAND_PKG") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_default(),
    }
}

pub fn runtime_dir() -> PathBuf {
    pkg_dir().join("runtime")
}

pub fn prompt_path() -> PathBuf {
    pkg_dir().join("prompt.md")
}

/// `_coerce`: an `--ak key=value` string read as the type of the config default it replaces.
///
/// `raw` is the override as given: a string from the command line, or a dict/list passed programmatically (only
/// meaningful when the default is one too). A JSON decode failure for a dict/list default propagates, as in
/// Python.
pub fn coerce(raw: &Value, like: &Value) -> Result<Value, serde_json::Error> {
    let bool_words = ["1", "0", "true", "false", "yes", "no", "on", "off"];
    let text = match raw {
        Value::String(s) => s.clone(),
        Value::Object(_) | Value::Array(_) => {
            if matches!(like, Value::Object(_) | Value::Array(_)) {
                return Ok(raw.clone());
            }
            py_str(raw)
        }
        other => py_str(other),
    };
    if like.is_boolean()
        || (like.as_str() == Some("auto")
            && bool_words.contains(&text.to_ascii_lowercase().as_str()))
    {
        return Ok(Value::Bool(matches!(
            text.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )));
    }
    if like.is_null() || like.is_number() {
        let parsed = if !text.contains('.') {
            parse_py_int(&text).map(Value::from)
        } else {
            parse_py_float(&text).and_then(|f| serde_json::Number::from_f64(f).map(Value::Number))
        };
        return Ok(match parsed {
            Some(value) => value,
            None if matches!(text.to_ascii_lowercase().as_str(), "null" | "none") => Value::Null,
            None => Value::String(text),
        });
    }
    if matches!(like, Value::Object(_) | Value::Array(_)) {
        // e.g. --ak 'pricing_per_token={"input": 5e-6, ...}'
        return serde_json::from_str(&text);
    }
    Ok(Value::String(text))
}

/// Python `str(value)` for the scalar overrides `_config` stringifies before coercing.
fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn parse_py_int(text: &str) -> Option<i64> {
    // int() trims whitespace and allows underscores between digits.
    text.trim().replace('_', "").parse().ok()
}

fn parse_py_float(text: &str) -> Option<f64> {
    text.trim().replace('_', "").parse().ok()
}

/// `shlex.quote`.
pub fn shlex_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%_+=:,./-".contains(c))
    {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

/// Harbor's `AgentContext` fields this adapter fills.
#[derive(Debug, Clone, Default)]
pub struct AgentContext {
    pub n_input_tokens: i64,
    pub n_cache_tokens: i64,
    pub n_output_tokens: i64,
    /// None when the model is unpriced (upstream 2ea0c03): unknown, not zero.
    pub cost_usd: Option<f64>,
    pub metadata: Map<String, Value>,
}

/// What `environment.exec` answers.
#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub return_code: i32,
}

/// Harbor's `BaseEnvironment` surface this adapter uses. TODO(SDK wiring): implement over the real Harbor
/// environment; `exec_in` is `exec(command, cwd=..., env=...)`.
pub trait HarborEnvironment: Clone + Send + Sync + 'static {
    fn exec(&self, command: &str) -> impl Future<Output = std::io::Result<ExecResult>> + Send;
    fn exec_in(
        &self,
        command: &str,
        cwd: &str,
        env: &BTreeMap<String, String>,
    ) -> impl Future<Output = std::io::Result<ExecResult>> + Send;
    fn upload_dir(
        &self,
        source: &Path,
        target: &str,
    ) -> impl Future<Output = std::io::Result<()>> + Send;
    fn upload_file(
        &self,
        source: &Path,
        target: &str,
    ) -> impl Future<Output = std::io::Result<()>> + Send;
    fn download_dir(
        &self,
        source: &str,
        target: &Path,
    ) -> impl Future<Output = std::io::Result<()>> + Send;
}

pub struct FreehandAgent {
    pub logs_dir: PathBuf,
    pub model_name: Option<String>,
    pub overrides: Map<String, Value>,
    pub root: String,
    /// The harness tree uploaded as `src/` (`RUNTIME`); injectable for tests and packaging layouts.
    pub harness_dir: PathBuf,
    /// The `prompt.md` uploaded beside it (`PROMPT`).
    pub prompt_file: PathBuf,
    /// `logger.warning` lines, in order (also sent to `tracing`): unknown `--ak` keys land here.
    pub warnings: Vec<String>,
    user: String,
    context: Option<AgentContext>,
    t0: f64,
}

impl FreehandAgent {
    pub const SUPPORTS_ATIF: bool = false;

    /// The in-container harness is pure stdlib, so an image without python3 only needs the distro package: the
    /// harness bootstraps its own runtime, never the task's.
    pub const PY_BOOTSTRAP: &'static str = concat!(
        "command -v python3 >/dev/null 2>&1 || { ",
        "if command -v apt-get >/dev/null 2>&1; then export DEBIAN_FRONTEND=noninteractive; ",
        "apt-get update -qq && apt-get install -y -qq --no-install-recommends python3; ",
        "elif command -v apk >/dev/null 2>&1; then apk add --no-cache python3; ",
        "elif command -v microdnf >/dev/null 2>&1; then microdnf install -y python3; ",
        "elif command -v dnf >/dev/null 2>&1; then dnf install -y python3; ",
        "elif command -v yum >/dev/null 2>&1; then yum install -y python3; ",
        "elif command -v zypper >/dev/null 2>&1; then zypper -n install python3; ",
        "fi; }"
    );

    // The agent user is whatever the task image declares (USER in its Dockerfile); it is not always root,
    // and a non-root user cannot create a directory at / . Probe candidates and keep the first writable one.
    pub const ROOT_CANDIDATES: [&'static str; 3] = [
        "$HOME/.freehand/session",
        "/tmp/.freehand/session",
        "/var/tmp/.freehand/session",
    ];

    /// `kwargs` are the `--ak` overrides; `session_root` is popped out of them, as in Python. The SDK's
    /// `logger`/`mcp_servers`/`skills_dir`/`extra_env`/`load_trajectory`/`environment_logs_dir` parameters have
    /// no counterpart here and are not accepted.
    pub fn new(
        logs_dir: PathBuf,
        model_name: Option<String>,
        mut overrides: Map<String, Value>,
    ) -> Self {
        let root = overrides
            .shift_remove("session_root")
            .map(|v| py_str(&v))
            .unwrap_or_else(|| "/freehand".to_string());
        FreehandAgent {
            logs_dir,
            model_name,
            overrides,
            root,
            harness_dir: runtime_dir(),
            prompt_file: prompt_path(),
            warnings: Vec::new(),
            user: "root".into(),
            context: None,
            t0: 0.0,
        }
    }

    pub fn name() -> &'static str {
        "freehand"
    }

    pub fn version(&self) -> Option<&'static str> {
        Some(agent::VERSION)
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn context(&self) -> Option<&AgentContext> {
        self.context.as_ref()
    }

    /// `_config`: `DEFAULT_CONFIG` with the benchmark transport pinned, the model, and `--ak` overrides
    /// coerced to each default's type. Pricing is the model's own rates unless `pricing_per_token`
    /// overrides them (upstream 2ea0c03). Unknown keys warn and are ignored.
    pub fn config(&mut self) -> Result<Map<String, Value>, String> {
        // Python execs runtime/agent.py afresh to read DEFAULT_CONFIG without importing the package; the Rust
        // default_config() is the same table.
        let mut cfg = agent::default_config();
        // Benchmark runs keep a fixed transport: one JSON response, no prompt_cache_key, and the key from the
        // environment (or none behind a proxy).
        cfg.insert("stream".into(), Value::Bool(false));
        cfg.insert("prompt_cache_key".into(), Value::Bool(false));
        cfg.insert("auth".into(), Value::String("api_key".into()));
        if let Some(model) = &self.model_name {
            if !model.is_empty() {
                cfg.insert(
                    "model".into(),
                    Value::String(
                        model
                            .split_once('/')
                            .map_or(model.as_str(), |(_, rest)| rest)
                            .into(),
                    ),
                );
            }
        }
        for (key, raw) in self.overrides.clone() {
            if key == "pricing_per_token" {
                // The runtime default is None, so coerce cannot infer a JSON object for this override.
                let prices = match &raw {
                    Value::String(text) => {
                        serde_json::from_str::<Value>(text).map_err(|e| e.to_string())?
                    }
                    other => other.clone(),
                };
                if !prices.is_null() && !prices.is_object() {
                    return Err("pricing_per_token must be a JSON object or null".to_string());
                }
                cfg.insert(key, prices);
            } else if key != "_doc" && cfg.contains_key(&key) {
                let like = cfg[&key].clone();
                cfg.insert(key, coerce(&raw, &like).map_err(|e| e.to_string())?);
            } else {
                let warning = format!("freehand: ignoring unknown agent kwarg {key}");
                tracing::warn!("{warning}");
                self.warnings.push(warning);
            }
        }
        Ok(cfg)
    }

    /// The `_pick_root` probe script for `candidates`, before `shlex.quote` wraps it for `sh -c`.
    pub fn root_probe(candidates: &[String]) -> String {
        candidates
            .iter()
            .map(|c| {
                format!(
                    "r=\"{c}\"; mkdir -p \"$r/src\" \"$r/log\" \"$r/.state\" 2>/dev/null && \
                     touch \"$r/.state/.w\" 2>/dev/null && {{ rm -f \"$r/.state/.w\"; echo \"$r\"; exit 0; }}"
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    async fn pick_root<E: HarborEnvironment>(&mut self, environment: &E) -> std::io::Result<()> {
        let mut candidates = vec![self.root.clone()];
        candidates.extend(
            Self::ROOT_CANDIDATES
                .iter()
                .filter(|c| **c != self.root)
                .map(|c| c.to_string()),
        );
        let probe = Self::root_probe(&candidates);
        let r = environment
            .exec(&format!("sh -c {}", shlex_quote(&probe)))
            .await?;
        let stdout = r.stdout.clone().unwrap_or_default();
        let picked = stdout
            .trim()
            .lines()
            .last()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if picked.is_empty() {
            return Err(std::io::Error::other(format!(
                "freehand setup failed: no writable harness root among {candidates:?} \
                 (agent user {}): {}",
                if self.user.is_empty() {
                    "?"
                } else {
                    &self.user
                },
                tail(r.stderr.as_deref().unwrap_or_default(), 400)
            )));
        }
        if picked != self.root {
            tracing::info!(
                "freehand: {} is not writable for this image's agent user, using {} instead",
                self.root,
                picked
            );
        }
        self.root = picked;
        Ok(())
    }

    pub async fn setup<E: HarborEnvironment>(&mut self, environment: &E) -> std::io::Result<()> {
        let u = environment.exec("id -un 2>/dev/null || id -u").await?;
        let user = u.stdout.clone().unwrap_or_default().trim().to_string();
        self.user = if user.is_empty() {
            "an unknown user".into()
        } else {
            user
        };
        self.pick_root(environment).await?;
        let q = shlex_quote(&self.root);
        let mut r = environment
            .exec(&format!(
                "mkdir -p {q}/src {q}/log {q}/.state && python3 --version"
            ))
            .await?;
        if r.return_code != 0 {
            tracing::info!(
                "freehand: no python3 in the image, installing it with the distro package manager"
            );
            let b = environment.exec(Self::PY_BOOTSTRAP).await?;
            r = environment.exec("python3 --version").await?;
            if r.return_code != 0 {
                return Err(std::io::Error::other(format!(
                    "freehand setup failed (python3 missing and could not be installed): {} {}",
                    tail(b.stdout.as_deref().unwrap_or_default(), 800),
                    tail(b.stderr.as_deref().unwrap_or_default(), 800)
                )));
            }
            tracing::info!(
                "freehand: installed {} (bootstrap exit {})",
                r.stdout.as_deref().unwrap_or_default().trim(),
                b.return_code
            );
        }
        tracing::info!(
            "freehand {}: container {}",
            agent::VERSION,
            r.stdout.as_deref().unwrap_or_default().trim()
        );
        Ok(())
    }

    /// The in-container install script `run` executes after uploading to the staging dir.
    pub fn install_command(root: &str) -> String {
        let q = shlex_quote(root);
        let st = shlex_quote(&format!("{root}.stage"));
        format!(
            "set -ex; cd {q}; mkdir -p src log .state; \
             cp -r {st}/src/. src/; cp {st}/prompt.md {st}/config.json {st}/task.md .; \
             rm -rf {st} 2>/dev/null || true; \
             rm -rf src/__pycache__; chmod +x src/run.sh src/agent.py; chmod -R u+rwX ."
        )
    }

    pub async fn run<E: HarborEnvironment>(
        &mut self,
        instruction: &str,
        environment: &E,
        context: AgentContext,
    ) -> std::io::Result<()> {
        self.context = Some(context);
        self.t0 = now_s();
        let cfg = self
            .config()
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let stage = format!("{}.stage", self.root);
        {
            let tmp = TempDir::new()?;
            std::fs::write(
                tmp.path().join("config.json"),
                format!("{}\n", json_indent1(&cfg)),
            )?;
            std::fs::write(
                tmp.path().join("task.md"),
                format!(
                    "{}{}\n",
                    ENV_NOTE.replace("{user}", &self.user),
                    instruction.trim()
                ),
            )?;
            // `docker cp` keeps the host mode; a 0600 tempfile would be unreadable for a non-root agent user.
            for f in ["config.json", "task.md"] {
                chmod(&tmp.path().join(f), 0o644);
            }
            // Harbor uploads with `docker cp`, which preserves the host uid/gid and mode. When the task image
            // runs the agent as a non-root user (USER in its Dockerfile) those files are unreadable and
            // unwritable for it. Stage the upload and copy it into place as the agent user so it can read
            // the harness and write its transcript, state and logs.
            // Sibling of the harness root: `docker cp` creates it root-owned, so a non-root agent user
            // cannot delete it afterwards and it must not sit inside the tree we download later.
            environment
                .exec(&format!(
                    "rm -rf {} && mkdir -p {}",
                    shlex_quote(&stage),
                    shlex_quote(&stage)
                ))
                .await?;
            // Copy the harness into the tempdir first: that drops __pycache__ and gives every uploaded file a
            // predictable mode, instead of inheriting whatever the checkout's umask left behind.
            let src = tmp.path().join("harness");
            copy_tree(&self.harness_dir, &src)?;
            chmod(&src, 0o755); // copytree preserves a checkout's private root mode; non-root task users must read it.
            std::fs::copy(&self.prompt_file, tmp.path().join("prompt.md"))?;
            for f in walk(&src) {
                let executable = f.is_dir()
                    || f.extension().is_some_and(|e| e == "sh")
                    || f.file_name().is_some_and(|n| n == "agent.py");
                chmod(&f, if executable { 0o755 } else { 0o644 });
            }
            chmod(&tmp.path().join("prompt.md"), 0o644);
            environment
                .upload_dir(&src, &format!("{stage}/src"))
                .await?;
            environment
                .upload_file(&tmp.path().join("prompt.md"), &format!("{stage}/prompt.md"))
                .await?;
            environment
                .upload_file(
                    &tmp.path().join("config.json"),
                    &format!("{stage}/config.json"),
                )
                .await?;
            environment
                .upload_file(&tmp.path().join("task.md"), &format!("{stage}/task.md"))
                .await?;
        }
        let install = Self::install_command(&self.root);
        let r = environment
            .exec(&format!("sh -c {} 2>&1", shlex_quote(&install)))
            .await?;
        if r.return_code != 0 {
            return Err(std::io::Error::other(format!(
                "freehand: could not install the harness into {} (agent user {}, exit {}): {}",
                self.root,
                self.user,
                r.return_code,
                tail(
                    &format!(
                        "{}{}",
                        r.stdout.as_deref().unwrap_or_default(),
                        r.stderr.as_deref().unwrap_or_default()
                    ),
                    900
                )
            )));
        }
        tracing::info!(
            "freehand: model={} effort={} api={}",
            py_str(&cfg["model"]),
            py_str(&cfg["reasoning_effort"]),
            py_str(&cfg["api_base"])
        );

        // Poll .state/meta.json every minute so Harbor's token/cost fields stay current during the run.
        let poller = {
            let environment = environment.clone();
            let root = self.root.clone();
            let logs_dir = self.logs_dir.clone();
            let t0 = self.t0;
            tokio::spawn(async move {
                let mut shadow = PollShadow {
                    root,
                    logs_dir,
                    t0,
                    context: Some(AgentContext::default()),
                };
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    if let Err(e) = shadow.refresh(&environment).await {
                        tracing::debug!("freehand: meta poll failed: {e}");
                    }
                }
            })
        };
        let env: BTreeMap<String, String> =
            [("FREEHAND_SESSION".to_string(), self.root.clone())].into();
        let run_result = environment
            .exec_in(&format!("bash {}/src/run.sh", self.root), &self.root, &env)
            .await;
        if let Ok(r) = &run_result {
            tracing::info!("freehand: run.sh exited {}", r.return_code);
        }
        poller.abort();
        let _ = poller.await;
        // Python's finally: refresh and download whatever there is, warning instead of failing the trial.
        match self.refresh(environment).await {
            Ok(()) => {
                if let Err(e) = environment
                    .download_dir(&self.root, &self.logs_dir.join("harness"))
                    .await
                {
                    tracing::warn!("freehand: could not download the harness dir: {e}");
                }
            }
            Err(e) => tracing::warn!("freehand: could not download the harness dir: {e}"),
        }
        run_result.map(|_| ())
    }

    /// `_refresh`: fold `.state/meta.json` into the Harbor context's token/cost/metadata fields.
    pub async fn refresh<E: HarborEnvironment>(&mut self, environment: &E) -> std::io::Result<()> {
        let mut shadow = PollShadow {
            root: self.root.clone(),
            logs_dir: self.logs_dir.clone(),
            t0: self.t0,
            context: self.context.take(),
        };
        let result = shadow.refresh(environment).await;
        self.context = shadow.context;
        result
    }
}

/// The slice of the agent `_refresh` touches, so the minute poller can run on its own task. Python's poller
/// mutates the shared context in place; here the poll only proves meta.json readable — the authoritative
/// refresh is the one `run` does after `run.sh` exits, into the caller's context. (Harbor reads the context
/// after `run` returns either way.)
struct PollShadow {
    root: String,
    logs_dir: PathBuf,
    t0: f64,
    context: Option<AgentContext>,
}

impl PollShadow {
    async fn refresh<E: HarborEnvironment>(&mut self, environment: &E) -> std::io::Result<()> {
        let r = environment
            .exec(&format!("cat {}/.state/meta.json 2>/dev/null", self.root))
            .await?;
        if r.return_code != 0 || r.stdout.as_deref().unwrap_or_default().trim().is_empty() {
            return Ok(());
        }
        let meta: Value = serde_json::from_str(r.stdout.as_deref().unwrap_or_default())
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let Some(ctx) = self.context.as_mut() else {
            return Ok(());
        };
        let get = |key: &str| meta.get(key).cloned().unwrap_or(Value::Null);
        ctx.n_input_tokens = py_int(&get("input_tokens"));
        ctx.n_cache_tokens = py_int(&get("cached_tokens"));
        ctx.n_output_tokens = py_int(&get("output_tokens"));
        // An unpriced call leaves the runtime's running total at zero or a partial sum.
        let mut meta = meta;
        let cost_known = match meta.get("cost_known") {
            None => true,
            Some(v) => crate::mcp::truthy(Some(v)),
        };
        if !cost_known || meta.get("cost_usd").is_none() {
            if let Value::Object(map) = &mut meta {
                map.insert("cost_usd".into(), Value::Null);
            }
        }
        ctx.cost_usd = meta.get("cost_usd").and_then(Value::as_f64);
        let mut metadata = Map::new();
        metadata.insert("harness".into(), Value::String("freehand".into()));
        metadata.insert("version".into(), Value::String(agent::VERSION.to_string()));
        if let Value::Object(meta) = &meta {
            for (key, value) in meta {
                if key != "t0" {
                    metadata.insert(key.clone(), value.clone());
                }
            }
        }
        metadata.insert(
            "run_elapsed_s".into(),
            serde_json::json!(((now_s() - self.t0) * 10.0).round() / 10.0),
        );
        metadata.insert(
            "logs".into(),
            Value::String(self.logs_dir.join("harness").to_string_lossy().into_owned()),
        );
        ctx.metadata = metadata;
        Ok(())
    }
}

/// Python `int(meta.get(k) or 0)`.
fn py_int(value: &Value) -> i64 {
    match value {
        Value::Number(n) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Value::Bool(b) => i64::from(*b),
        Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// `json.dumps(cfg, indent=1)`.
fn json_indent1(cfg: &Map<String, Value>) -> String {
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    serde::Serialize::serialize(cfg, &mut serializer).unwrap_or_default();
    String::from_utf8_lossy(&out).into_owned()
}

fn tail(text: &str, chars: usize) -> String {
    let count = text.chars().count();
    if count <= chars {
        text.to_string()
    } else {
        text.chars().skip(count - chars).collect()
    }
}

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn chmod(_path: &Path, _mode: u32) {}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path.clone());
                }
                out.push(path);
            }
        }
    }
    out
}

/// `shutil.copytree(..., ignore=ignore_patterns("__pycache__", "*.pyc"))`.
fn copy_tree(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "__pycache__" || name.ends_with(".pyc") {
            continue;
        }
        let to = target.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "freehand-harbor-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(TempDir(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn s(text: &str) -> Value {
        Value::String(text.into())
    }

    #[test]
    fn coerce_reads_the_default_type() {
        // bool default, and "auto" with a bool word
        assert_eq!(coerce(&s("yes"), &Value::Bool(false)).unwrap(), true);
        assert_eq!(coerce(&s("OFF"), &Value::Bool(true)).unwrap(), false);
        assert_eq!(coerce(&s("1"), &s("auto")).unwrap(), true);
        assert_eq!(coerce(&s("auto"), &s("auto")).unwrap(), "auto");
        // numeric / null defaults: int without a dot, float with one
        assert_eq!(coerce(&s("120"), &Value::from(1)).unwrap(), 120);
        assert_eq!(coerce(&s("1.5"), &Value::Null).unwrap(), 1.5);
        assert_eq!(coerce(&s("null"), &Value::Null).unwrap(), Value::Null);
        assert_eq!(coerce(&s("None"), &Value::from(1)).unwrap(), Value::Null);
        assert_eq!(coerce(&s("high"), &Value::Null).unwrap(), "high");
        // "1e5" has no dot, so int() fails and the string survives (Python parity)
        assert_eq!(coerce(&s("1e5"), &Value::Null).unwrap(), "1e5");
        // dict/list defaults decode JSON; a programmatic dict passes through
        let like = serde_json::json!({"input": 1e-5});
        assert_eq!(
            coerce(&s(r#"{"input": 5e-6}"#), &like).unwrap(),
            serde_json::json!({"input": 5e-6})
        );
        assert_eq!(coerce(&like, &like).unwrap(), like);
        assert!(coerce(&s("not json"), &like).is_err());
        // string default: untouched
        assert_eq!(
            coerce(&s("gpt-6-astra"), &s("gpt-6-astra")).unwrap(),
            "gpt-6-astra"
        );
        // non-string overrides are str()-ified first, as _config does
        assert_eq!(
            coerce(&Value::Bool(true), &Value::Bool(false)).unwrap(),
            true
        );
    }

    #[test]
    fn config_pins_transport_and_applies_overrides() {
        let mut overrides = Map::new();
        overrides.insert("session_root".into(), s("/work/session"));
        overrides.insert("reasoning_effort".into(), s("low"));
        overrides.insert("bash_timeout_s".into(), s("30"));
        overrides.insert("stream".into(), s("true"));
        overrides.insert(
            "pricing_per_token".into(),
            s(r#"{"input": 5e-6, "cached_input": 5e-7, "output": 2e-5}"#),
        );
        overrides.insert("nonsense".into(), s("x"));
        overrides.insert("_doc".into(), s("x"));
        let mut agent = FreehandAgent::new(
            PathBuf::from("/logs"),
            Some("openai/gpt-6-astra".into()),
            overrides,
        );
        assert_eq!(agent.root, "/work/session");
        assert!(!agent.overrides.contains_key("session_root"));
        let cfg = agent.config().unwrap();
        assert_eq!(cfg["model"], "gpt-6-astra");
        assert_eq!(cfg["stream"], true); // override beats the pinned False
        assert_eq!(cfg["prompt_cache_key"], false);
        assert_eq!(cfg["auth"], "api_key");
        assert_eq!(cfg["reasoning_effort"], "low");
        assert_eq!(cfg["bash_timeout_s"], 30);
        assert_eq!(cfg["pricing_per_token"]["input"], 5e-6);
        assert_eq!(
            agent.warnings,
            [
                "freehand: ignoring unknown agent kwarg nonsense",
                "freehand: ignoring unknown agent kwarg _doc",
            ]
        );
        assert_eq!(FreehandAgent::name(), "freehand");
        assert_eq!(agent.version(), Some(agent::VERSION));
        #[allow(clippy::assertions_on_constants)]
        {
            assert!(!FreehandAgent::SUPPORTS_ATIF);
        }
        assert!(HARBOR_MISSING.contains("pip install harbor"));
    }

    #[test]
    fn config_defaults_without_model_or_overrides() {
        let mut agent = FreehandAgent::new(PathBuf::from("/logs"), None, Map::new());
        assert_eq!(agent.root, "/freehand");
        let cfg = agent.config().unwrap();
        assert_eq!(cfg["model"], "gpt-6-astra");
        assert_eq!(cfg["stream"], false);
        assert_eq!(cfg["pricing_per_token"], Value::Null); // the model's own rates
        assert!(agent.warnings.is_empty());
    }

    #[test]
    fn command_builders_match_python() {
        assert_eq!(shlex_quote("/freehand"), "/freehand");
        assert_eq!(
            shlex_quote("$HOME/.freehand/session"),
            "'$HOME/.freehand/session'"
        );
        assert_eq!(shlex_quote("a'b"), "'a'\"'\"'b'");
        assert_eq!(shlex_quote(""), "''");
        let probe =
            FreehandAgent::root_probe(&["/freehand".into(), "$HOME/.freehand/session".into()]);
        assert!(probe.starts_with("r=\"/freehand\"; mkdir -p \"$r/src\""));
        assert!(probe.contains("echo \"$r\"; exit 0; }"));
        let install = FreehandAgent::install_command("/freehand");
        assert!(install.starts_with("set -ex; cd /freehand; mkdir -p src log .state; "));
        assert!(install.contains("cp -r /freehand.stage/src/. src/;"));
        assert!(install.ends_with("chmod +x src/run.sh src/agent.py; chmod -R u+rwX ."));
        assert!(FreehandAgent::PY_BOOTSTRAP
            .contains("apt-get install -y -qq --no-install-recommends python3"));
        assert!(ENV_NOTE.contains("cwd: /app"));
    }

    #[derive(Clone, Default)]
    struct FakeEnv {
        calls: Arc<Mutex<Vec<String>>>,
        uploads: Arc<Mutex<Vec<String>>>,
        meta: Arc<Mutex<Option<String>>>,
        python: Arc<Mutex<bool>>,
        writable: Arc<Mutex<Vec<String>>>,
    }

    impl FakeEnv {
        fn new() -> Self {
            let env = FakeEnv::default();
            *env.python.lock().unwrap() = true;
            *env.writable.lock().unwrap() = vec!["/freehand".into()];
            env
        }
    }

    impl HarborEnvironment for FakeEnv {
        async fn exec(&self, command: &str) -> std::io::Result<ExecResult> {
            self.calls.lock().unwrap().push(command.to_string());
            let ok = |stdout: &str| ExecResult {
                stdout: Some(stdout.into()),
                stderr: Some(String::new()),
                return_code: 0,
            };
            if command.starts_with("id -un") {
                return Ok(ok("agent\n"));
            }
            if command.starts_with("sh -c 'r=") {
                // The probe: answer with the first writable candidate it names.
                for candidate in self.writable.lock().unwrap().iter() {
                    if command.contains(&format!("r=\"{candidate}\"")) {
                        return Ok(ok(&format!("{candidate}\n")));
                    }
                }
                return Ok(ExecResult {
                    stdout: Some(String::new()),
                    stderr: Some("denied".into()),
                    return_code: 1,
                });
            }
            if command.contains("python3 --version") {
                if *self.python.lock().unwrap() {
                    return Ok(ok("Python 3.12.1\n"));
                }
                return Ok(ExecResult {
                    return_code: 127,
                    ..Default::default()
                });
            }
            if command == FreehandAgent::PY_BOOTSTRAP {
                *self.python.lock().unwrap() = true;
                return Ok(ok(""));
            }
            if command.starts_with("cat ") && command.contains("meta.json") {
                return Ok(match self.meta.lock().unwrap().clone() {
                    Some(meta) => ok(&meta),
                    None => ExecResult {
                        return_code: 1,
                        ..Default::default()
                    },
                });
            }
            Ok(ok(""))
        }

        async fn exec_in(
            &self,
            command: &str,
            cwd: &str,
            env: &BTreeMap<String, String>,
        ) -> std::io::Result<ExecResult> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{command} (cwd={cwd}, env={env:?})"));
            Ok(ExecResult {
                return_code: 0,
                ..Default::default()
            })
        }

        async fn upload_dir(&self, source: &Path, target: &str) -> std::io::Result<()> {
            // The staged harness drops __pycache__ and *.pyc, and carries run.sh/agent.py.
            assert!(source.join("run.sh").is_file());
            assert!(source.join("agent.py").is_file());
            assert!(!source.join("__pycache__").exists());
            assert!(!source.join("stale.pyc").exists());
            self.uploads
                .lock()
                .unwrap()
                .push(format!("dir {} -> {target}", source.display()));
            Ok(())
        }

        async fn upload_file(&self, source: &Path, target: &str) -> std::io::Result<()> {
            let body = std::fs::read_to_string(source).unwrap();
            self.uploads
                .lock()
                .unwrap()
                .push(format!("file {target}: {body}"));
            Ok(())
        }

        async fn download_dir(&self, source: &str, target: &Path) -> std::io::Result<()> {
            self.uploads
                .lock()
                .unwrap()
                .push(format!("download {source} -> {}", target.display()));
            Ok(())
        }
    }

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "freehand-harbor-test-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn setup_picks_a_writable_root_and_bootstraps_python() {
        let env = FakeEnv::new();
        *env.python.lock().unwrap() = false;
        *env.writable.lock().unwrap() = vec!["$HOME/.freehand/session".into()];
        let mut agent = FreehandAgent::new(PathBuf::from("/logs"), None, Map::new());
        agent.setup(&env).await.unwrap();
        assert_eq!(agent.user(), "agent");
        assert_eq!(agent.root, "$HOME/.freehand/session");
        assert!(env
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == FreehandAgent::PY_BOOTSTRAP));
    }

    #[tokio::test]
    async fn setup_fails_without_a_writable_root() {
        let env = FakeEnv::new();
        *env.writable.lock().unwrap() = Vec::new();
        let mut agent = FreehandAgent::new(PathBuf::from("/logs"), None, Map::new());
        let err = agent.setup(&env).await.unwrap_err();
        assert!(err
            .to_string()
            .starts_with("freehand setup failed: no writable harness root among"));
        assert!(err.to_string().contains("(agent user agent): denied"));
    }

    #[tokio::test]
    async fn run_stages_uploads_installs_and_refreshes() {
        let dir = tempdir("run");
        let harness = dir.join("runtime");
        std::fs::create_dir_all(harness.join("__pycache__")).unwrap();
        std::fs::write(harness.join("run.sh"), "#!/bin/bash\n").unwrap();
        std::fs::write(harness.join("agent.py"), "# agent\n").unwrap();
        std::fs::write(harness.join("stale.pyc"), "x").unwrap();
        std::fs::write(harness.join("__pycache__").join("agent.pyc"), "x").unwrap();
        std::fs::write(dir.join("prompt.md"), "prompt\n").unwrap();

        let env = FakeEnv::new();
        *env.meta.lock().unwrap() = Some(
            r#"{"input_tokens": 10, "cached_tokens": 4, "output_tokens": 2, "cost_usd": 0.25, "t0": 1, "model": "m"}"#
                .into(),
        );
        let mut agent =
            FreehandAgent::new(dir.join("logs"), Some("gpt-6-astra".into()), Map::new());
        agent.harness_dir = harness;
        agent.prompt_file = dir.join("prompt.md");
        agent.user = "agent".into();
        agent
            .run("  do the task  ", &env, AgentContext::default())
            .await
            .unwrap();

        let uploads = env.uploads.lock().unwrap().clone();
        assert!(uploads.iter().any(|u| u.contains("-> /freehand.stage/src")));
        assert!(uploads
            .iter()
            .any(|u| u.starts_with("file /freehand.stage/task.md: <environment>")));
        assert!(uploads
            .iter()
            .any(|u| u.contains("you are agent") && u.contains("do the task\n")));
        assert!(uploads
            .iter()
            .any(|u| u.starts_with("file /freehand.stage/config.json:")
                && u.contains("\"stream\": false")));
        assert!(uploads
            .iter()
            .any(|u| u.starts_with("download /freehand ->")));
        let calls = env.calls.lock().unwrap().clone();
        assert!(calls
            .iter()
            .any(|c| c.contains("cp -r /freehand.stage/src/. src/")));
        assert!(calls
            .iter()
            .any(|c| c.starts_with("bash /freehand/src/run.sh (cwd=/freehand")));
        let ctx = agent.context().unwrap();
        assert_eq!(ctx.n_input_tokens, 10);
        assert_eq!(ctx.n_cache_tokens, 4);
        assert_eq!(ctx.n_output_tokens, 2);
        assert_eq!(ctx.cost_usd, Some(0.25));
        assert_eq!(ctx.metadata["cost_usd"], 0.25);
        assert_eq!(ctx.metadata["harness"], "freehand");
        assert_eq!(ctx.metadata["model"], "m");
        assert!(!ctx.metadata.contains_key("t0"));
        assert!(ctx.metadata.contains_key("run_elapsed_s"));
    }

    #[test]
    fn pricing_override_must_be_a_json_object_or_null() {
        for (raw, ok) in [
            (s(r#"{"input": 1e-5}"#), true),
            (s("null"), true),
            (serde_json::json!({"input": 1e-5}), true),
            (Value::Null, true),
            (s("[1]"), false),
            (s("5"), false),
            (serde_json::json!([1]), false),
        ] {
            let mut overrides = Map::new();
            overrides.insert("pricing_per_token".into(), raw);
            let mut agent = FreehandAgent::new(PathBuf::from("/logs"), None, overrides);
            match agent.config() {
                Ok(cfg) => {
                    assert!(ok);
                    assert!(
                        cfg["pricing_per_token"].is_object() || cfg["pricing_per_token"].is_null()
                    );
                }
                Err(e) => {
                    assert!(!ok);
                    assert_eq!(e, "pricing_per_token must be a JSON object or null");
                }
            }
        }
    }

    #[tokio::test]
    async fn refresh_reports_unknown_cost_as_none_not_zero() {
        for (meta, expected) in [
            (
                r#"{"input_tokens": 1000, "cost_usd": 0.42, "cost_known": false}"#,
                None,
            ),
            (
                r#"{"input_tokens": 1000, "cost_usd": 0.0, "cost_known": true}"#,
                Some(0.0),
            ),
            (r#"{"input_tokens": 1000}"#, None),
        ] {
            let env = FakeEnv::new();
            *env.meta.lock().unwrap() = Some(meta.into());
            let mut agent = FreehandAgent::new(PathBuf::from("/logs"), None, Map::new());
            agent.context = Some(AgentContext::default());
            agent.refresh(&env).await.unwrap();
            let ctx = agent.context().unwrap();
            assert_eq!(ctx.cost_usd, expected, "{meta}");
            assert_eq!(
                ctx.metadata["cost_usd"],
                expected.map_or(Value::Null, |c| serde_json::json!(c)),
                "{meta}"
            );
            assert_eq!(ctx.n_input_tokens, 1000);
        }
    }

    #[tokio::test]
    async fn refresh_without_meta_leaves_the_context() {
        let env = FakeEnv::new();
        let mut agent = FreehandAgent::new(PathBuf::from("/logs"), None, Map::new());
        agent.context = Some(AgentContext {
            n_input_tokens: 7,
            ..Default::default()
        });
        agent.refresh(&env).await.unwrap();
        assert_eq!(agent.context().unwrap().n_input_tokens, 7);
    }
}
