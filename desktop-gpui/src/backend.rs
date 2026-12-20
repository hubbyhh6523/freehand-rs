use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub busy: bool,
    pub pinned: bool,
    /// Seconds since the epoch of the last activity; 0 when unknown.
    pub updated: f64,
    pub branch: String,
    /// The project's name, for rows shown outside their project (the pinned list).
    pub project: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    pub name: String,
    pub path: Option<String>,
    pub count: usize,
    pub archived: usize,
    pub missing: bool,
    pub sessions: Vec<Session>,
}

#[derive(Debug, Clone)]
pub struct Backend {
    base: String,
    token: String,
}

fn home() -> PathBuf {
    if let Some(dir) = std::env::var_os("FREEHAND_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    // HOME first, as the server's auth::home does, so a shell that sets HOME and the app
    // (which would read USERPROFILE) name the same folder.
    let user = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_default();
    PathBuf::from(user).join(".freehand")
}

fn token_in_url(url: &str) -> Option<&str> {
    let query = url.split_once('?')?.1;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
        .filter(|t| !t.is_empty())
}

fn backend_from_state(state: &Value) -> Option<Backend> {
    let url = state.get("url")?.as_str().filter(|s| !s.is_empty())?;
    // web.json has a `token` field; the line `web --background` prints for a server that
    // is already running carries the token only inside the address.
    let token = state
        .get("token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| token_in_url(url))?;
    let base = url.split("/?").next().unwrap_or(url).trim_end_matches('/');
    Some(Backend {
        base: base.to_string(),
        token: token.to_string(),
    })
}

fn freehand_exe() -> PathBuf {
    if let Some(path) = std::env::var_os("FREEHAND_BIN").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    if let Ok(me) = std::env::current_exe() {
        let sibling = me.with_file_name("freehand.exe");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("freehand")
}

fn start_server() -> Result<Backend, String> {
    use std::io::{BufRead, BufReader};
    // The background server inherits this process's pipes and outlives it, so a pipe
    // never reaches its end: read the one JSON line it prints, and never wait for EOF.
    // Errors go to a file for the same reason.
    let log_path = std::env::temp_dir().join("freehand-desktop-start.log");
    let log = std::fs::File::create(&log_path).map_err(|e| format!("temp file: {e}"))?;
    let mut command = Command::new(freehand_exe());
    command
        .args(["web", "--background"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("could not run freehand web --background: {e}"))?;
    let stdout = child.stdout.take().ok_or("no output from freehand")?;
    let mut line = String::new();
    let read = BufReader::new(stdout).read_line(&mut line);
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() || read.is_err() || line.trim().is_empty() {
        let why = std::fs::read_to_string(&log_path).unwrap_or_default();
        return Err(format!(
            "freehand web --background failed: {}",
            why.trim().lines().last().unwrap_or("no output")
        ));
    }
    let state: Value = serde_json::from_str(line.trim())
        .map_err(|_| "freehand web --background printed no state".to_string())?;
    backend_from_state(&state).ok_or_else(|| "server state has no url or token".to_string())
}

impl Backend {
    pub fn connect() -> Result<Backend, String> {
        let saved = Self::saved();
        if let Some(backend) = saved {
            if backend.get("/api/ping").is_ok() {
                return Ok(backend);
            }
        }
        start_server()
    }

    /// The server recorded in `web.json`, if any (not checked to be alive).
    fn saved() -> Option<Backend> {
        std::fs::read_to_string(home().join("web.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|state| backend_from_state(&state))
    }

    /// For a dropped connection: the server may have ended and come back on another port
    /// with another token. Returns the one that answers now, if it is not this one.
    pub fn rediscover(&self) -> Option<Backend> {
        if self.get("/api/ping").is_ok() {
            return None;
        }
        let found = Self::saved().filter(|b| b.base != self.base || b.token != self.token);
        match found {
            Some(b) if b.get("/api/ping").is_ok() => Some(b),
            _ => start_server()
                .ok()
                .filter(|b| b.base != self.base || b.token != self.token),
        }
    }

    /// Asks the background server to end. Used by the uninstaller so its file can be removed.
    pub fn shutdown_saved() -> bool {
        let saved = std::fs::read_to_string(home().join("web.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|state| backend_from_state(&state));
        match saved {
            Some(backend) => backend
                .post("/api/shutdown", &serde_json::json!({}))
                .is_ok(),
            None => true,
        }
    }

    pub fn get(&self, path: &str) -> Result<Value, String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .into();
        let mut response = agent
            .get(format!("{}{}", self.base, path))
            .header("Authorization", format!("Bearer {}", self.token))
            .call()
            .map_err(|e| format!("GET {path}: {e}"))?;
        let text = response
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("GET {path}: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("GET {path}: bad JSON ({e})"))
    }

    /// The projects, and the sessions pinned in any of them.
    pub fn sidebar(&self) -> Result<(Vec<Project>, Vec<Session>), String> {
        let state = self.get("/api/state")?;
        Ok((parse_projects(&state), parse_pinned(&state)))
    }

    pub fn history(&self, id: &str) -> Result<Vec<Entry>, String> {
        Ok(parse_history(&self.get(&format!("/api/sessions/{id}"))?))
    }

    /// Fetches one of a session's stored pictures.
    pub fn image(&self, id: &str, name: &str) -> Result<Vec<u8>, String> {
        let path = format!("/api/sessions/{id}/images/{name}");
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .http_status_as_error(false)
            .build()
            .into();
        let mut response = agent
            .get(format!("{}{}", self.base, path))
            .header("Authorization", format!("Bearer {}", self.token))
            .call()
            .map_err(|e| format!("GET {path}: {e}"))?;
        if response.status().as_u16() != 200 {
            return Err(format!("GET {path}: HTTP {}", response.status().as_u16()));
        }
        response
            .body_mut()
            .read_to_vec()
            .map_err(|e| format!("GET {path}: {e}"))
    }

    /// `mode` is "steer" (into the running turn) or "queue" (a turn of its own, after it).
    pub fn send_mode(
        &self,
        id: &str,
        text: &str,
        images: &[OutgoingImage],
        mode: &str,
    ) -> Result<String, String> {
        let mut payload = serde_json::json!({ "text": text, "mode": mode });
        if !images.is_empty() {
            payload["images"] = Value::Array(
                images
                    .iter()
                    .map(|image| serde_json::json!({ "name": image.name, "data": image.data }))
                    .collect(),
            );
        }
        let body = self.post(&format!("/api/sessions/{id}/message"), &payload)?;
        Ok(body
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or("started")
            .to_string())
    }

    pub fn interrupt(&self, id: &str) -> Result<(), String> {
        self.post(
            &format!("/api/sessions/{id}/interrupt"),
            &serde_json::json!({}),
        )
        .map(|_| ())
    }

    pub fn rename(&self, id: &str, title: &str) -> Result<(), String> {
        self.post(
            &format!("/api/sessions/{id}/title"),
            &serde_json::json!({ "title": title }),
        )
        .map(|_| ())
    }

    /// `name` is "pinned" or "archived".
    pub fn flag(&self, id: &str, name: &str, on: bool) -> Result<(), String> {
        self.post(
            &format!("/api/sessions/{id}/flag"),
            &serde_json::json!({ "name": name, "on": on }),
        )
        .map(|_| ())
    }

    /// The server moves the session to its trash folder; it does not erase it.
    pub fn delete(&self, id: &str) -> Result<(), String> {
        self.post(
            &format!("/api/sessions/{id}/delete"),
            &serde_json::json!({}),
        )
        .map(|_| ())
    }

    /// A project's archived sessions, which the list leaves out.
    pub fn archived(&self, path: Option<&str>) -> Result<Vec<Session>, String> {
        let q = match path {
            Some(p) => format!("path={}", encode(p)),
            None => "no_project=1".to_string(),
        };
        Ok(parse_sessions(
            self.get(&format!("/api/archived?{q}"))?.get("hits"),
        ))
    }

    /// Takes a project off the sidebar (its sessions stay on disk).
    pub fn remove_project(&self, path: &str) -> Result<(), String> {
        self.post(
            "/api/projects",
            &serde_json::json!({ "path": path, "remove": true }),
        )
        .map(|_| ())
    }

    pub fn trash(&self) -> Result<Vec<TrashItem>, String> {
        Ok(parse_trash(&self.get("/api/workbench/trash")?))
    }

    pub fn restore(&self, id: &str) -> Result<(), String> {
        self.post("/api/workbench/restore", &serde_json::json!({ "id": id }))
            .map(|_| ())
    }

    /// Erases a session from the trash for good; the server asks for its id as the confirmation.
    pub fn purge(&self, id: &str) -> Result<(), String> {
        self.post(
            "/api/workbench/purge",
            &serde_json::json!({ "id": id, "confirm": id }),
        )
        .map(|_| ())
    }

    /// Writes a skill's SKILL.md (replacing one of the same name).
    pub fn save_skill(&self, name: &str, text: &str) -> Result<(), String> {
        self.post(
            "/api/workbench/skill",
            &serde_json::json!({ "name": name, "text": text, "replace": true }),
        )
        .map(|_| ())
    }

    pub fn remove_skill(&self, name: &str) -> Result<(), String> {
        self.post(
            "/api/workbench/skill",
            &serde_json::json!({ "name": name, "remove": true, "confirm": true }),
        )
        .map(|_| ())
    }

    pub fn search(&self, query: &str) -> Result<Vec<Hit>, String> {
        let q = encode(&query.chars().take(200).collect::<String>());
        Ok(parse_hits(&self.get(&format!("/api/search?q={q}"))?))
    }

    /// Creates a session in `cwd`. A folder nobody has decided about answers
    /// `Err(Refusal::NeedsTrust)`; trust it with `trust` and ask again.
    pub fn create_session(&self, cwd: &str) -> Result<String, Refusal> {
        match self.post("/api/sessions", &serde_json::json!({ "cwd": cwd })) {
            Ok(body) => body
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| Refusal::Other("the server returned no session id".into())),
            Err(message) if message.contains("needs_trust") => Err(Refusal::NeedsTrust),
            Err(message) => Err(Refusal::Other(message)),
        }
    }

    pub fn trust(&self, cwd: &str) -> Result<(), String> {
        self.post(
            "/api/trust",
            &serde_json::json!({ "cwd": cwd, "trusted": true }),
        )
        .map(|_| ())
    }

    pub fn add_project(&self, path: &str) -> Result<(), String> {
        self.post("/api/projects", &serde_json::json!({ "path": path }))
            .map(|_| ())
    }

    pub fn prefs(&self) -> Result<Prefs, String> {
        Ok(parse_prefs(&self.get("/api/settings")?))
    }

    /// Sets one knob (null puts it back to the default).
    pub fn set_pref(&self, key: &str, value: Value) -> Result<(), String> {
        self.post(
            "/api/settings",
            &serde_json::json!({ "key": key, "value": value }),
        )
        .map(|_| ())
    }

    /// Adds an MCP server from a command line (`npx -y pkg`) or an http(s) address.
    pub fn add_mcp(&self, name: &str, target: &str, pairs: &str) -> Result<(), String> {
        let mut body = serde_json::json!({ "name": name, "pairs_line": pairs });
        if target.starts_with("http://") || target.starts_with("https://") {
            body["url"] = Value::String(target.to_string());
        } else {
            body["command_line"] = Value::String(target.to_string());
        }
        self.post("/api/mcp", &body).map(|_| ())
    }

    pub fn remove_mcp(&self, name: &str) -> Result<(), String> {
        self.post(
            "/api/mcp",
            &serde_json::json!({ "name": name, "remove": true }),
        )
        .map(|_| ())
    }

    pub fn credentials(&self) -> Result<Vec<Credential>, String> {
        Ok(parse_credentials(&self.get("/api/settings")?))
    }

    /// Saves an API key. The reply is the settings page, which carries the key's
    /// presence but never the key itself.
    pub fn save_key(&self, service: &str, key: &str) -> Result<(), String> {
        self.post(
            "/api/login",
            &serde_json::json!({ "service": service, "key": key, "default": true }),
        )
        .map(|_| ())
    }

    /// Saves a connection to a model service at `base` and makes it the default for new
    /// sessions. Without a key the service is reached unauthenticated (a local server).
    pub fn save_connection(
        &self,
        name: &str,
        provider: &str,
        base: &str,
        model: &str,
        key: &str,
        user_agent: &str,
    ) -> Result<(), String> {
        let mut body = serde_json::json!({
            "operation": "save",
            "name": name,
            "default": true,
            "config": {
                "provider": provider,
                "api_base": base,
                "model": model,
                "auth": if key.is_empty() { "none" } else { "api_key" },
            },
        });
        if !user_agent.is_empty() {
            body["config"]["user_agent"] = Value::String(user_agent.to_string());
        }
        if !key.is_empty() {
            body["key"] = Value::String(key.to_string());
        }
        self.post("/api/workbench/connection", &body).map(|_| ())
    }

    pub fn connections(&self) -> Result<Vec<Conn>, String> {
        Ok(parse_connections(&self.get("/api/workbench/connections")?))
    }

    pub fn activate_connection(&self, id: &str) -> Result<(), String> {
        self.post(
            "/api/workbench/connection",
            &serde_json::json!({ "operation": "activate", "id": id }),
        )
        .map(|_| ())
    }

    /// Updates a saved connection in place. Only the fields the form shows change; the rest of
    /// its config (sign-in, key variable, tiers) is kept. An empty `key` keeps the saved key
    /// unless `clear_key` asks for it to go. It becomes the default for new sessions only if it
    /// already was.
    #[allow(clippy::too_many_arguments)]
    pub fn update_connection(
        &self,
        conn: &Conn,
        name: &str,
        base: &str,
        model: &str,
        key: &str,
        user_agent: &str,
        clear_key: bool,
    ) -> Result<(), String> {
        self.post(
            "/api/workbench/connection",
            &edit_body(conn, name, base, model, key, user_agent, clear_key),
        )
        .map(|_| ())
    }

    /// Removes a saved connection (the server refuses the one in use).
    pub fn delete_connection(&self, id: &str) -> Result<(), String> {
        self.post(
            "/api/workbench/connection",
            &serde_json::json!({ "operation": "delete", "id": id, "confirm": true }),
        )
        .map(|_| ())
    }

    pub fn session_models(&self, id: &str) -> Result<ModelList, String> {
        Ok(parse_models(
            &self.get(&format!("/api/sessions/{id}/models"))?,
        ))
    }

    pub fn set_model(&self, id: &str, model: &str) -> Result<(), String> {
        self.post(
            &format!("/api/sessions/{id}/config"),
            &serde_json::json!({ "key": "model", "value": model }),
        )
        .map(|_| ())
    }

    pub fn effort(&self, id: &str) -> Result<EffortInfo, String> {
        Ok(parse_effort(
            &self.get(&format!("/api/sessions/{id}/state"))?,
        ))
    }

    pub fn set_effort(&self, id: &str, effort: &str) -> Result<(), String> {
        self.post(
            &format!("/api/sessions/{id}/config"),
            &serde_json::json!({ "key": "reasoning_effort", "value": effort }),
        )
        .map(|_| ())
    }

    pub fn sign_out(&self, service: &str) -> Result<(), String> {
        self.post("/api/logout", &serde_json::json!({ "service": service }))
            .map(|_| ())
    }

    /// Starts the ChatGPT browser sign-in. Returns the address to open.
    pub fn start_chatgpt_signin(&self) -> Result<String, String> {
        let reply = self.post("/api/login", &serde_json::json!({ "service": "chatgpt" }))?;
        let signin = reply.get("signin").cloned().unwrap_or(Value::Null);
        if let Some(error) = signin.get("error").and_then(Value::as_str) {
            return Err(error.to_string());
        }
        signin
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "the sign-in gave no address to open".to_string())
    }

    /// Asks the server for a GitHub Copilot sign-in. Without `agreed` nothing starts: the
    /// answer is where the sign-in would be kept, to ask the person first. With it the
    /// server issues a device code.
    pub fn start_copilot_signin(&self, agreed: bool) -> Result<CopilotStep, String> {
        let reply = self.post(
            "/api/login",
            &serde_json::json!({ "service": "copilot", "allow_plaintext": agreed }),
        )?;
        Ok(parse_copilot(reply.get("signin").unwrap_or(&Value::Null)))
    }

    /// Where a Copilot sign-in has got to, while the person confirms it on GitHub.
    pub fn copilot_progress(&self) -> Result<CopilotStep, String> {
        let reply = self.post(
            "/api/login",
            &serde_json::json!({ "service": "copilot", "allow_plaintext": true }),
        )?;
        Ok(parse_copilot(reply.get("signin").unwrap_or(&Value::Null)))
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .build()
            .into();
        let mut response = agent
            .post(format!("{}{}", self.base, path))
            .header("Authorization", format!("Bearer {}", self.token))
            .content_type("application/json")
            .send(body.to_string())
            .map_err(|e| format!("POST {path}: {e}"))?;
        let status = response.status().as_u16();
        let reply: Value = response
            .body_mut()
            .read_to_string()
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        if status == 200 {
            return Ok(reply);
        }
        Err(refusal_text(status, &reply))
    }

    /// Blocks reading the session's event stream, calling `on_event` for each event,
    /// until the connection ends or `on_event` returns false. `after` is the last
    /// sequence number already seen: the server then replays what came after it.
    pub fn stream(
        &self,
        id: &str,
        after: Option<i64>,
        mut on_event: impl FnMut(Seen) -> bool,
    ) -> Result<(), String> {
        use std::io::{BufRead, BufReader};
        let mut path = format!("/api/sessions/{id}/events");
        if let Some(after) = after {
            path.push_str(&format!("?after={after}"));
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            // The server sends a comment line every 15 s; silence for longer is a dead
            // connection, not a quiet session.
            .timeout_recv_body(Some(Duration::from_secs(45)))
            .build()
            .into();
        let response = agent
            .get(format!("{}{}", self.base, path))
            .header("Authorization", format!("Bearer {}", self.token))
            .call()
            .map_err(|e| format!("GET {path}: {e}"))?;
        let reader = BufReader::new(response.into_body().into_reader());
        for line in reader.lines() {
            let line = line.map_err(|e| format!("event stream: {e}"))?;
            if let Some(seen) = parse_seen(&line) {
                if !on_event(seen) {
                    return Ok(());
                }
            }
        }
        Err("the event stream ended".to_string())
    }
}

/// One event with its place in the stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub event: Event,
    pub seq: Option<i64>,
    /// Only on the first event of a connection: whether the server filled in what was
    /// missed since `after`. False means the gap is lost and the history must be read again.
    pub resumed: Option<bool>,
}

pub fn parse_seen(line: &str) -> Option<Seen> {
    let event = parse_event(line)?;
    let json: Value = serde_json::from_str(line.strip_prefix("data:")?.trim()).ok()?;
    Some(Seen {
        event,
        seq: json.get("seq").and_then(Value::as_i64),
        resumed: json.get("resumed").and_then(Value::as_bool),
    })
}

/// What to do with the screen when a connection is made again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Catch {
    /// The server replayed the gap: keep the screen, carry on.
    Continue,
    /// The gap could not be replayed (too old, or the server restarted): read the
    /// history again so nothing is missing or doubled.
    Reload,
}

pub fn catch_up(asked_after: Option<i64>, hello_resumed: bool) -> Catch {
    match (asked_after, hello_resumed) {
        (Some(_), true) => Catch::Continue,
        (Some(_), false) => Catch::Reload,
        // A first connection starts from the history just read.
        (None, _) => Catch::Continue,
    }
}

/// Waits before the next try: 1, 2, 4, 8 s, then every 10 s.
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(match attempt {
        0 => 1,
        1 => 2,
        2 => 4,
        3 => 8,
        _ => 10,
    })
}

/// What `/api/settings` holds beyond the accounts: the knobs, MCP servers and skills.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Prefs {
    pub values: std::collections::BTreeMap<String, Value>,
    pub mcp: Vec<(String, String)>,
    pub skills: Vec<Skill>,
    /// The models the subagent model picker offers.
    pub subagent_models: Vec<String>,
    pub version: String,
    pub config_path: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// It is the person's own skill, in a folder of its name, so the server's remove (which
    /// takes a folder under ~/.freehand/skills) removes this one and no other.
    pub removable: bool,
}

/// A path in one spelling: backslashes, lower case, and an MSYS `/c/...` home written
/// `c:\...`, so a server started from a shell (HOME) and the app (USERPROFILE) agree.
fn norm_path(p: &str) -> String {
    let swapped = p.replace('/', "\\");
    let trimmed = swapped.trim_end_matches('\\');
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'\\' && bytes[1].is_ascii_alphabetic() && bytes[2] == b'\\'
    {
        let mut out = String::with_capacity(trimmed.len() + 1);
        out.push(bytes[1] as char);
        out.push(':');
        out.push_str(&trimmed[2..]);
        return out.to_lowercase();
    }
    trimmed.to_lowercase()
}

/// Whether `path` (a SKILL.md) is the person's own skill in the folder of its name, under the
/// home directory either side reads.
pub fn removable_skill(name: &str, path: &str, home: &std::path::Path) -> bool {
    if name.is_empty() || path.is_empty() {
        return false;
    }
    let want = norm_path(path);
    let mut homes = vec![home.to_path_buf()];
    for var in ["HOME", "USERPROFILE"] {
        if let Some(dir) = std::env::var_os(var).filter(|d| !d.is_empty()) {
            let candidate = std::path::PathBuf::from(dir).join(".freehand");
            if !homes.contains(&candidate) {
                homes.push(candidate);
            }
        }
    }
    homes.iter().any(|home| {
        want == norm_path(
            &home
                .join("skills")
                .join(name)
                .join("SKILL.md")
                .to_string_lossy(),
        )
    })
}

pub fn parse_prefs(body: &Value) -> Prefs {
    let pairs = |key: &str, a: &str, b: &str| -> Vec<(String, String)> {
        body.get(key)
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let name = row.get(a)?.as_str()?.to_string();
                        let detail = row
                            .get(b)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        Some((name, detail))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    Prefs {
        values: body
            .get("values")
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        mcp: pairs("mcp", "name", "target"),
        skills: body
            .get("skills")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let text = |key: &str| {
                            row.get(key)
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string()
                        };
                        let name = row.get("name")?.as_str()?.to_string();
                        let removable = removable_skill(&name, &text("path"), &home());
                        Some(Skill {
                            name,
                            description: text("description"),
                            removable,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        subagent_models: body
            .get("subagent_models")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|m| m.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        version: body
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        config_path: body
            .pointer("/paths/config")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

/// Where a GitHub Copilot sign-in is.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CopilotStep {
    /// Where the sign-in would be stored: set when the person has not agreed yet.
    pub consent: Option<String>,
    /// The page to open and the code to type there.
    pub url: Option<String>,
    pub code: Option<String>,
    pub done: bool,
    pub error: Option<String>,
}

pub fn parse_copilot(signin: &Value) -> CopilotStep {
    let text = |key: &str| {
        signin
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    CopilotStep {
        consent: text("consent"),
        url: text("url"),
        code: text("code"),
        done: signin.get("done").and_then(Value::as_bool).unwrap_or(false),
        error: text("error"),
    }
}

/// The reasoning effort of a session and the ones its model takes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EffortInfo {
    pub current: String,
    pub offered: Vec<String>,
}

pub fn parse_effort(body: &Value) -> EffortInfo {
    let state = body.get("state").unwrap_or(body);
    EffortInfo {
        current: state
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        offered: state
            .get("efforts")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|e| e.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Conn {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub model: String,
    pub base: String,
    pub user_agent: String,
    pub active: bool,
    /// The whole saved config, so an edit can keep what the form does not show.
    pub config: serde_json::Map<String, Value>,
}

impl Conn {
    /// The form edits only services it could have made: an OpenAI-compatible or Anthropic
    /// address reached with a key or none. Sign-ins have fields it does not know.
    pub fn editable(&self) -> bool {
        matches!(self.provider.as_str(), "openai-chat" | "anthropic")
            && matches!(
                self.config.get("auth").and_then(Value::as_str),
                None | Some("api_key" | "none" | "auto")
            )
    }
}

/// The save request for an edited connection: its saved config with the form's fields laid
/// over it. A new key switches it to key auth; without one the saved auth and key stay, unless
/// `remove_key` asks for the key to go. An empty `base` falls back to the service's default
/// address.
pub fn edit_body(
    conn: &Conn,
    name: &str,
    base: &str,
    model: &str,
    key: &str,
    user_agent: &str,
    remove_key: bool,
) -> Value {
    let mut config = conn.config.clone();
    if base.is_empty() {
        config.remove("api_base");
    } else {
        config.insert("api_base".into(), Value::String(base.to_string()));
    }
    config.insert("model".into(), Value::String(model.to_string()));
    if user_agent.is_empty() {
        config.remove("user_agent");
    } else {
        config.insert("user_agent".into(), Value::String(user_agent.to_string()));
    }
    let mut body = serde_json::json!({
        "operation": "save",
        "id": &conn.id,
        "name": name,
    });
    if !key.is_empty() {
        config.insert("auth".into(), Value::String("api_key".into()));
        body["key"] = Value::String(key.to_string());
    } else if remove_key {
        // No sign-in, and the server deletes the stored key.
        config.insert("auth".into(), Value::String("none".into()));
        body["remove_key"] = Value::Bool(true);
    }
    if conn.active {
        body["default"] = Value::Bool(true);
    }
    body["config"] = Value::Object(config);
    body
}

pub fn parse_connections(body: &Value) -> Vec<Conn> {
    let active = body
        .get("active")
        .and_then(Value::as_str)
        .unwrap_or_default();
    body.get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item.get("id")?.as_str()?.to_string();
                    let config = item.get("config");
                    let text = |key: &str| {
                        config
                            .and_then(|c| c.get(key))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string()
                    };
                    Some(Conn {
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(&id)
                            .to_string(),
                        provider: text("provider"),
                        model: text("model"),
                        base: text("api_base"),
                        user_agent: text("user_agent"),
                        active: id == active,
                        config: config
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default(),
                        id,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The models a session's service offers, and the one it is on.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelList {
    pub models: Vec<String>,
    pub current: String,
}

pub fn parse_models(body: &Value) -> ModelList {
    ModelList {
        models: body
            .get("models")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|m| m.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        current: body
            .get("current")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Credential {
    pub id: String,
    pub label: String,
    pub present: bool,
    pub detail: String,
    /// ChatGPT and Copilot sign in through a browser; the rest take an API key.
    pub primary: bool,
}

pub fn parse_credentials(settings: &Value) -> Vec<Credential> {
    settings
        .get("credentials")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = row.get("id")?.as_str()?.to_string();
                    let label = row
                        .get("label")
                        .or_else(|| row.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or(&id)
                        .to_string();
                    Some(Credential {
                        label,
                        present: row.get("present").and_then(Value::as_bool).unwrap_or(false),
                        detail: row
                            .get("detail")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        primary: row.get("primary").and_then(Value::as_bool).unwrap_or(false),
                        id,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    NeedsTrust,
    Other(String),
}

fn refusal_text(status: u16, body: &Value) -> String {
    let message = body
        .get("error")
        .or_else(|| body.get("message"))
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty());
    match (body.get("code").and_then(Value::as_str), message) {
        (Some("needs_trust"), m) => format!("needs_trust: {}", m.unwrap_or("untrusted folder")),
        // The server's own words are for the person; the status number is only for
        // the case where it said nothing.
        (_, Some(m)) => m.to_string(),
        (_, None) => format!("request refused (HTTP {status})"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The turn state at connect time: whether the session is busy now.
    Hello {
        busy: bool,
    },
    User(String),
    Text(String),
    Reasoning(String),
    ToolStart {
        name: String,
        command: String,
    },
    ToolEnd {
        output: String,
        ok: bool,
        status: String,
    },
    Idle {
        problem: Option<String>,
    },
}

pub fn parse_event(line: &str) -> Option<Event> {
    let json = line.strip_prefix("data:")?.trim();
    let e: Value = serde_json::from_str(json).ok()?;
    let s = |key: &str| {
        e.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Some(match e.get("type")?.as_str()? {
        "hello" => Event::Hello {
            busy: e
                .get("state")
                .and_then(|st| st.get("busy"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "user" => Event::User(s("text")),
        "text" => Event::Text(s("delta")),
        "reasoning" => Event::Reasoning(s("delta")),
        "tool_start" => Event::ToolStart {
            name: s("name"),
            command: e
                .get("args")
                .and_then(|a| a.get("command"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        },
        "tool_end" => Event::ToolEnd {
            output: s("output"),
            ok: e.get("ok").and_then(Value::as_bool).unwrap_or(true),
            status: s("status"),
        },
        "idle" => Event::Idle {
            problem: e
                .get("problem")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(str::to_string),
        },
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    User,
    Assistant,
    Thought,
    Tool,
    Note,
}

/// What a tool call came to: still running, or done well or badly.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolInfo {
    pub name: String,
    pub command: String,
    pub output: String,
    pub done: bool,
    pub ok: bool,
    /// "1.2s", "killed after 120.0s", or empty.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub kind: Kind,
    /// For a tool call: its name and command on one line (what Copy puts on the clipboard,
    /// with the output after it).
    pub text: String,
    pub tool: Option<ToolInfo>,
    /// Stored file names of pictures the message carried, in display order.
    pub pictures: Vec<String>,
}

/// One picture sent with a message: its file name and base64 of its bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct OutgoingImage {
    pub name: String,
    pub data: String,
}

impl Entry {
    pub fn plain(kind: Kind, text: String) -> Entry {
        Entry {
            kind,
            text,
            tool: None,
            pictures: Vec::new(),
        }
    }

    pub fn tool_started(name: String, command: String) -> Entry {
        let text = format!("{name} {command}").trim().to_string();
        Entry {
            kind: Kind::Tool,
            text,
            tool: Some(ToolInfo {
                name,
                command,
                ok: true,
                ..Default::default()
            }),
            pictures: Vec::new(),
        }
    }

    /// Records how the call ended; the output joins the copied text.
    pub fn tool_ended(&mut self, output: &str, ok: bool, status: String) {
        let output = output.trim();
        if let Some(tool) = self.tool.as_mut() {
            tool.output = output.to_string();
            tool.done = true;
            tool.ok = ok;
            tool.status = status;
        }
        if !output.is_empty() {
            self.text.push('\n');
            self.text.push_str(output);
        }
    }
}

pub fn parse_history(body: &Value) -> Vec<Entry> {
    let text_of = |e: &Value, key: &str| {
        e.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    body.get("history")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| {
                    let (kind, text) = match e.get("type")?.as_str()? {
                        "user" => (Kind::User, text_of(e, "text")),
                        "assistant" => (Kind::Assistant, text_of(e, "text")),
                        "thought" => (Kind::Thought, text_of(e, "text")),
                        "tool" => {
                            let name = text_of(e, "name");
                            let command = e
                                .get("args")
                                .and_then(|a| a.get("command"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let mut entry = Entry::tool_started(name, command);
                            if e.get("done").and_then(Value::as_bool).unwrap_or(false) {
                                entry.tool_ended(
                                    &text_of(e, "output"),
                                    e.get("ok").and_then(Value::as_bool).unwrap_or(true),
                                    text_of(e, "status"),
                                );
                            }
                            return (!entry.text.is_empty()).then_some(entry);
                        }
                        "compaction" => (Kind::Note, text_of(e, "note")),
                        "interrupt" => (Kind::Note, "Interrupted".to_string()),
                        _ => return None,
                    };
                    let pictures: Vec<String> = e
                        .get("pictures")
                        .and_then(Value::as_array)
                        .map(|names| {
                            names
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    if text.is_empty() && pictures.is_empty() {
                        return None;
                    }
                    let mut entry = Entry::plain(kind, text);
                    entry.pictures = pictures;
                    Some(entry)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One search result: a session and the line of it that matched.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub session: Session,
    pub project: String,
    pub line: String,
}

pub fn parse_hits(body: &Value) -> Vec<Hit> {
    body.get("hits")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    Some(Hit {
                        session: parse_session(row)?,
                        project: row
                            .get("project")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        line: row
                            .get("line")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Percent-encodes everything but unreserved ASCII.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A session in the trash: its folder name is what restoring asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct TrashItem {
    pub id: String,
    pub title: String,
}

pub fn parse_trash(body: &Value) -> Vec<TrashItem> {
    body.get("items")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    Some(TrashItem {
                        id: row.get("id")?.as_str()?.to_string(),
                        title: row
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A session as the sidebar lists it.
fn parse_session(row: &Value) -> Option<Session> {
    Some(Session {
        id: row.get("id")?.as_str()?.to_string(),
        title: row
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        busy: row.get("busy").and_then(Value::as_bool).unwrap_or(false),
        pinned: row.get("pinned").and_then(Value::as_bool).unwrap_or(false),
        updated: row.get("updated").and_then(Value::as_f64).unwrap_or(0.0),
        branch: row
            .get("branch")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        project: row
            .get("project")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

fn parse_sessions(rows: Option<&Value>) -> Vec<Session> {
    rows.and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(parse_session).collect())
        .unwrap_or_default()
}

/// A session just made in this window. The server lists a session only once it has a
/// message, so until then the window keeps it in the sidebar itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Fresh {
    pub id: String,
    pub folder: String,
}

/// Puts each session in `fresh` into its project's list, unless the server already lists
/// it. Returns the ids the server has caught up on, which can leave `fresh`.
pub fn merge_fresh(projects: &mut [Project], fresh: &[Fresh]) -> Vec<String> {
    let listed: std::collections::HashSet<String> = projects
        .iter()
        .flat_map(|p| p.sessions.iter().map(|s| s.id.clone()))
        .collect();
    let mut caught_up = Vec::new();
    for item in fresh {
        if listed.contains(&item.id) {
            caught_up.push(item.id.clone());
            continue;
        }
        if let Some(project) = projects
            .iter_mut()
            .find(|p| p.path.as_deref() == Some(item.folder.as_str()))
        {
            project.sessions.insert(
                0,
                Session {
                    id: item.id.clone(),
                    title: String::new(),
                    busy: false,
                    pinned: false,
                    updated: 0.0,
                    branch: String::new(),
                    project: String::new(),
                },
            );
            project.count += 1;
        }
    }
    caught_up
}

pub fn parse_projects(state: &Value) -> Vec<Project> {
    let mut out: Vec<Project> = state
        .get("projects")
        .and_then(Value::as_array)
        .map(|projects| {
            projects
                .iter()
                .map(|project| {
                    let sessions = parse_sessions(project.get("sessions"));
                    Project {
                        name: project
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("?")
                            .to_string(),
                        path: project
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|p| !p.is_empty())
                            .map(str::to_string),
                        count: project
                            .get("count")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize)
                            .unwrap_or(sessions.len()),
                        archived: project
                            .get("archived")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize)
                            .unwrap_or(0),
                        missing: project
                            .get("missing")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        sessions,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let loose = parse_sessions(state.pointer("/no_project/sessions"));
    if !loose.is_empty() {
        out.push(Project {
            name: "No project".to_string(),
            path: None,
            count: loose.len(),
            archived: state
                .pointer("/no_project/archived")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(0),
            missing: false,
            sessions: loose,
        });
    }
    out
}

/// The pinned sessions of every project, listed above the projects.
pub fn parse_pinned(state: &Value) -> Vec<Session> {
    parse_sessions(state.get("pinned"))
}

/// "5m", "3h", "2d": how long ago, for a row's right edge. Empty when unknown.
pub fn ago(updated: f64, now: f64) -> String {
    if updated <= 0.0 || now < updated {
        return String::new();
    }
    let s = (now - updated) as u64;
    match s {
        0..=59 => "now".to_string(),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h", s / 3600),
        86400..=2_591_999 => format!("{}d", s / 86400),
        _ => format!("{}mo", s / 2_592_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sidebar_details_are_read() {
        let state = json!({
            "projects": [{"name": "Qoder", "path": "C:\\p", "count": 3, "archived": 2,
                          "missing": true,
                          "sessions": [{"id": "a", "title": "T", "updated": 1000.0,
                                        "branch": "main", "project": "Qoder"}]}],
            "sessions": [],
            "pinned": [{"id": "b", "title": "P", "pinned": true, "project": "app"}],
        });
        let projects = parse_projects(&state);
        assert_eq!(projects[0].archived, 2);
        assert!(projects[0].missing);
        assert_eq!(projects[0].sessions[0].branch, "main");
        assert_eq!(projects[0].sessions[0].updated, 1000.0);
        let pinned = parse_pinned(&state);
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].project, "app");
        assert!(parse_pinned(&json!({})).is_empty());
    }

    #[test]
    fn ago_is_short_and_empty_when_unknown() {
        assert_eq!(ago(0.0, 100.0), "");
        assert_eq!(ago(200.0, 100.0), "");
        assert_eq!(ago(100.0, 130.0), "now");
        assert_eq!(ago(100.0, 100.0 + 5.0 * 60.0), "5m");
        assert_eq!(ago(100.0, 100.0 + 3.0 * 3600.0), "3h");
        assert_eq!(ago(100.0, 100.0 + 2.0 * 86400.0), "2d");
        assert_eq!(ago(100.0, 100.0 + 70.0 * 86400.0), "2mo");
    }

    #[test]
    fn trash_and_encoding() {
        let items = parse_trash(&json!({"items": [{"id": "s1", "title": "Old"}, {"title": "x"}]}));
        assert_eq!(
            items,
            vec![TrashItem {
                id: "s1".into(),
                title: "Old".into()
            }]
        );
        assert_eq!(encode("C:\\a b"), "C%3A%5Ca%20b");
        assert_eq!(encode("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(encode("中"), "%E4%B8%AD");
    }

    #[test]
    fn prefs_are_read_from_settings() {
        let p = parse_prefs(&json!({
            "values": {"web_theme": "dark", "notify": null, "subagents_enabled": false},
            "mcp": [{"name": "docs", "target": "npx -y docs"}, {"target": "x"}],
            "skills": [{"name": "review", "description": "Reviews code"}],
            "subagent_models": ["a/b", 3, "c"],
            "version": "1.2.3",
            "paths": {"config": "C:\\Users\\a\\.freehand\\config.json"}
        }));
        assert_eq!(p.values["web_theme"], json!("dark"));
        assert_eq!(p.values["notify"], Value::Null);
        assert_eq!(p.mcp, vec![("docs".to_string(), "npx -y docs".to_string())]);
        assert_eq!(p.skills[0].name, "review");
        assert!(!p.skills[0].removable);
        assert_eq!(p.subagent_models, vec!["a/b".to_string(), "c".to_string()]);
        assert_eq!(p.version, "1.2.3");
        assert!(p.config_path.ends_with("config.json"));
        assert_eq!(parse_prefs(&json!({})), Prefs::default());
    }

    #[test]
    fn effort_is_read_from_the_state() {
        let flat =
            parse_effort(&json!({"reasoning_effort": "medium", "efforts": ["low", "medium", 5]}));
        assert_eq!(flat.current, "medium");
        assert_eq!(flat.offered, vec!["low", "medium"]);
        let nested = parse_effort(&json!({"state": {"reasoning_effort": "high", "efforts": []}}));
        assert_eq!(nested.current, "high");
        assert!(nested.offered.is_empty());
        assert_eq!(parse_effort(&json!({})), EffortInfo::default());
    }

    #[test]
    fn connections_and_models_are_read() {
        let conns = parse_connections(&json!({
            "active": "b",
            "items": [
                {"id": "a", "name": "A", "config": {"model": "m1", "api_base": "http://x/v1", "provider": "openai-chat", "user_agent": "ua"}},
                {"id": "b", "name": "openpangu", "config": {"model": "codearts/openpangu-2.1-pro"}},
                {"name": "no id"}
            ]
        }));
        assert_eq!(conns.len(), 2);
        assert!(!conns[0].active && conns[1].active);
        assert_eq!(conns[0].base, "http://x/v1");
        assert_eq!(conns[0].provider, "openai-chat");
        assert_eq!(conns[0].user_agent, "ua");
        assert_eq!(conns[1].model, "codearts/openpangu-2.1-pro");
        let list = parse_models(&json!({"models": ["a", 3, "b"], "current": "b"}));
        assert_eq!(list.models, vec!["a", "b"]);
        assert_eq!(list.current, "b");
        assert_eq!(parse_models(&json!({})), ModelList::default());
    }

    #[test]
    fn an_edit_keeps_the_saved_config_and_key() {
        let conns = parse_connections(&json!({
            "active": "b",
            "items": [
                {"id": "a", "name": "A", "config": {"provider": "openai-chat", "auth": "api_key",
                    "api_base": "http://x/v1", "model": "m1", "service_tier": "flex",
                    "api_key_env": "FREEHAND_CONNECTION_A_API_KEY", "user_agent": "old"}},
                {"id": "b", "name": "B", "config": {"provider": "anthropic"}},
                {"id": "c", "name": "ChatGPT", "config": {"provider": "openai-responses", "auth": "chatgpt"}},
                {"id": "d", "name": "Copilot", "config": {"provider": "copilot"}},
                {"id": "e", "name": "Vertex", "config": {"provider": "anthropic", "auth": "google"}}
            ]
        }));
        let editable: Vec<bool> = conns.iter().map(Conn::editable).collect();
        assert_eq!(editable, vec![true, true, false, false, false]);

        let body = edit_body(&conns[0], "A2", "http://y/v1", "m2", "", "", false);
        assert_eq!(body["id"], json!("a"));
        assert_eq!(body["name"], json!("A2"));
        assert_eq!(body["config"]["auth"], json!("api_key"));
        assert_eq!(body["config"]["service_tier"], json!("flex"));
        assert_eq!(
            body["config"]["api_key_env"],
            json!("FREEHAND_CONNECTION_A_API_KEY")
        );
        assert_eq!(body["config"]["api_base"], json!("http://y/v1"));
        assert_eq!(body["config"]["model"], json!("m2"));
        assert!(body["config"].get("user_agent").is_none());
        assert!(body.get("key").is_none() && body.get("default").is_none());

        let body = edit_body(&conns[1], "B", "http://z", "claude", "sk-new", "ua", false);
        assert_eq!(body["key"], json!("sk-new"));
        assert_eq!(body["config"]["auth"], json!("api_key"));
        assert_eq!(body["config"]["provider"], json!("anthropic"));
        assert_eq!(body["config"]["user_agent"], json!("ua"));
        assert_eq!(body["default"], json!(true));

        // Clearing the address lets the service's own default stand again.
        let body = edit_body(&conns[0], "A", "", "m1", "", "", false);
        assert!(body["config"].get("api_base").is_none());

        // Removing the key switches it to no sign-in and asks the server to delete the key.
        let body = edit_body(&conns[0], "A", "http://x/v1", "m1", "", "", true);
        assert_eq!(body["config"]["auth"], json!("none"));
        assert_eq!(body["remove_key"], json!(true));
        assert!(body.get("key").is_none());
        // A new key wins over the removal request.
        let body = edit_body(&conns[0], "A", "http://x/v1", "m1", "sk-new", "", true);
        assert_eq!(body["config"]["auth"], json!("api_key"));
        assert_eq!(body["key"], json!("sk-new"));
        assert!(body.get("remove_key").is_none());
    }

    #[test]
    fn only_own_skills_in_their_own_folder_can_be_removed() {
        let home = std::path::Path::new("C:\\Users\\me\\.freehand");
        let own = "C:\\Users\\me\\.freehand\\skills\\review\\SKILL.md";
        assert!(removable_skill("review", own, home));
        assert!(removable_skill("review", &own.replace('\\', "/"), home));
        // a server started from git-bash names the same folder /c/Users/me/.freehand
        assert!(removable_skill(
            "review",
            "/c/Users/me/.freehand/skills/review/SKILL.md",
            home
        ));
        // the front matter names it differently from its folder
        assert!(!removable_skill("code-review", own, home));
        // a project's skill
        assert!(!removable_skill(
            "review",
            "C:\\app\\.agents\\skills\\review\\SKILL.md",
            home
        ));
        assert!(!removable_skill("review", "", home));
    }

    #[test]
    fn state_file_gives_base_without_query() {
        let b =
            backend_from_state(&json!({"url": "http://127.0.0.1:5000/?token=abc", "token": "t"}))
                .unwrap();
        assert_eq!(b.base, "http://127.0.0.1:5000");
        assert_eq!(b.token, "t");
        assert!(backend_from_state(&json!({"url": "", "token": "t"})).is_none());
    }

    #[test]
    fn token_comes_from_the_address_when_there_is_no_field() {
        let b = backend_from_state(
            &json!({"url": "http://127.0.0.1:49907/?token=abc_-123", "reused": true}),
        )
        .unwrap();
        assert_eq!(b.base, "http://127.0.0.1:49907");
        assert_eq!(b.token, "abc_-123");
        assert!(backend_from_state(&json!({"url": "http://127.0.0.1:1/"})).is_none());
        assert!(backend_from_state(&json!({"url": "http://127.0.0.1:1/?token="})).is_none());
        // A token field wins over the one in the address.
        let b = backend_from_state(&json!({"url": "http://h:1/?token=x", "token": "y"})).unwrap();
        assert_eq!(b.token, "y");
    }

    #[test]
    fn credentials_never_carry_a_key() {
        let settings = json!({"credentials": [
            {"id": "chatgpt", "label": "ChatGPT", "present": true, "detail": "me@example.com", "primary": true},
            {"id": "anthropic", "name": "Anthropic", "present": false, "source": ""},
            {"label": "no id is skipped"}
        ]});
        let rows = parse_credentials(&settings);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].present && rows[0].primary);
        assert_eq!(rows[0].detail, "me@example.com");
        assert_eq!(rows[1].label, "Anthropic");
        assert!(!rows[1].present && !rows[1].primary);
    }

    #[test]
    fn refusals_name_the_trust_question() {
        let body =
            json!({"error": "Do you trust the files in this folder?", "code": "needs_trust"});
        assert!(refusal_text(409, &body).starts_with("needs_trust:"));
        assert_eq!(refusal_text(500, &json!({"error": "boom"})), "boom");
        assert_eq!(refusal_text(502, &json!({})), "request refused (HTTP 502)");
    }

    #[test]
    fn seen_events_carry_their_place_and_whether_the_gap_was_replayed() {
        let hello =
            parse_seen(r#"data: {"type":"hello","state":{"busy":false},"resumed":true,"seq":7}"#)
                .unwrap();
        assert_eq!(hello.seq, Some(7));
        assert_eq!(hello.resumed, Some(true));
        let text = parse_seen(r#"data: {"type":"text","delta":"x","seq":8}"#).unwrap();
        assert_eq!(text.seq, Some(8));
        assert_eq!(text.resumed, None);
        assert!(parse_seen(": ping").is_none());
    }

    #[test]
    fn a_gap_that_was_not_replayed_reloads_the_history() {
        assert_eq!(catch_up(None, false), Catch::Continue);
        assert_eq!(catch_up(Some(5), true), Catch::Continue);
        assert_eq!(catch_up(Some(5), false), Catch::Reload);
    }

    #[test]
    fn retries_slow_down_and_settle() {
        let secs: Vec<u64> = (0..7).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 10, 10, 10]);
    }

    #[test]
    fn stream_lines_become_events() {
        assert_eq!(parse_event(": ping"), None);
        assert_eq!(parse_event("id: 4"), None);
        assert_eq!(
            parse_event(r#"data: {"type":"hello","state":{"busy":true},"seq":3}"#),
            Some(Event::Hello { busy: true })
        );
        assert_eq!(
            parse_event(r#"data: {"type":"text","delta":"Hel"}"#),
            Some(Event::Text("Hel".into()))
        );
        assert_eq!(
            parse_event(r#"data: {"type":"tool_start","name":"bash","args":{"command":"dir"}}"#),
            Some(Event::ToolStart {
                name: "bash".into(),
                command: "dir".into()
            })
        );
        assert_eq!(
            parse_event(
                r#"data: {"type":"tool_end","name":"bash","output":"x","ok":false,"status":"exit 2"}"#
            ),
            Some(Event::ToolEnd {
                output: "x".into(),
                ok: false,
                status: "exit 2".into()
            })
        );
        assert_eq!(
            parse_event(r#"data: {"type":"idle","state":{"busy":false},"problem":"boom"}"#),
            Some(Event::Idle {
                problem: Some("boom".into())
            })
        );
        assert_eq!(parse_event(r#"data: {"type":"compaction_start"}"#), None);
    }

    #[test]
    fn copilot_steps_are_read() {
        let asked = parse_copilot(
            &json!({"consent": "C:\\x\\copilot", "url": null, "code": null,
                                          "done": false, "error": null}),
        );
        assert_eq!(asked.consent.as_deref(), Some("C:\\x\\copilot"));
        assert!(asked.url.is_none() && asked.code.is_none() && !asked.done);
        let running = parse_copilot(&json!({"url": "https://github.com/login/device",
                                            "code": "ABCD-1234", "done": false}));
        assert_eq!(running.code.as_deref(), Some("ABCD-1234"));
        assert!(running.consent.is_none());
        assert!(parse_copilot(&json!({"done": true})).done);
        let failed = parse_copilot(&json!({"error": "not completed", "code": ""}));
        assert_eq!(failed.error.as_deref(), Some("not completed"));
        assert!(failed.code.is_none());
        assert_eq!(parse_copilot(&json!(null)), CopilotStep::default());
    }

    #[test]
    fn a_tool_call_runs_then_ends_well_or_badly() {
        let mut call = Entry::tool_started("bash".into(), "dir".into());
        let tool = call.tool.as_ref().unwrap();
        assert!(!tool.done && tool.ok);
        assert_eq!(call.text, "bash dir");
        call.tool_ended("  a.txt\nb.txt \n", false, "exit 1".into());
        let tool = call.tool.as_ref().unwrap();
        assert!(tool.done && !tool.ok);
        assert_eq!(tool.output, "a.txt\nb.txt");
        assert_eq!(tool.status, "exit 1");
        assert_eq!(call.text, "bash dir\na.txt\nb.txt");
        // A call with no output adds nothing to the copied text.
        let mut quiet = Entry::tool_started("apply_patch".into(), String::new());
        quiet.tool_ended("", true, String::new());
        assert_eq!(quiet.text, "apply_patch");
    }

    #[test]
    fn history_keeps_readable_entries() {
        let body = json!({"history": [
            {"type": "user", "text": "hi"},
            {"type": "tool", "name": "bash", "args": {"command": "dir"}},
            {"type": "assistant", "text": "done"},
            {"type": "turn_end", "status": "end_turn"},
            {"type": "assistant", "text": ""}
        ]});
        let h = parse_history(&body);
        assert_eq!(h.len(), 3);
        assert_eq!(h[0].kind, Kind::User);
        assert_eq!(h[1].text, "bash dir");
        assert!(!h[1].tool.as_ref().unwrap().done);
        assert_eq!(h[2].kind, Kind::Assistant);
    }

    #[test]
    fn history_user_messages_carry_their_pictures() {
        let body = json!({"history": [
            {"type": "user", "text": "look", "pictures": ["0001.png", "0002.jpg"]},
            {"type": "user", "text": "", "pictures": ["0003.png"]},
            {"type": "user", "text": "plain", "pictures": []},
            {"type": "assistant", "text": "ok"}
        ]});
        let h = parse_history(&body);
        assert_eq!(h.len(), 4);
        assert_eq!(h[0].pictures, vec!["0001.png", "0002.jpg"]);
        assert_eq!(h[1].text, "");
        assert_eq!(h[1].pictures, vec!["0003.png"]);
        assert!(h[2].pictures.is_empty());
        assert!(h[3].pictures.is_empty());
    }

    #[test]
    fn history_tools_carry_their_result() {
        let body = json!({"history": [
            {"type": "tool", "name": "bash", "args": {"command": "make"}, "done": true,
             "ok": false, "status": "exit 2", "output": "error: x"},
            {"type": "tool", "name": "apply_patch", "args": {}, "done": true, "ok": true,
             "status": ""}
        ]});
        let h = parse_history(&body);
        let first = h[0].tool.as_ref().unwrap();
        assert!(first.done && !first.ok);
        assert_eq!(first.output, "error: x");
        assert_eq!(first.status, "exit 2");
        // No command: still shown, by its name.
        assert_eq!(h[1].text, "apply_patch");
        assert!(h[1].tool.as_ref().unwrap().ok);
    }

    #[test]
    fn search_results_carry_the_matching_line() {
        let body = json!({"hits": [
            {"id": "s1", "title": "Fix bug", "project": "app", "line": "…the bug is here", "busy": false},
            {"title": "no id is skipped"}
        ], "projects": []});
        let hits = parse_hits(&body);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session.id, "s1");
        assert_eq!(hits[0].project, "app");
        assert_eq!(hits[0].line, "…the bug is here");
        assert!(parse_hits(&json!({})).is_empty());
    }

    #[test]
    fn a_new_empty_session_shows_until_the_server_lists_it() {
        let state = json!({"projects": [
            {"name": "app", "path": "C:\\app", "count": 1, "sessions": [{"id": "old"}]}
        ]});
        let fresh = vec![
            Fresh {
                id: "new".into(),
                folder: "C:\\app".into(),
            },
            Fresh {
                id: "old".into(),
                folder: "C:\\app".into(),
            },
            Fresh {
                id: "lost".into(),
                folder: "C:\\gone".into(),
            },
        ];
        let mut projects = parse_projects(&state);
        let caught_up = merge_fresh(&mut projects, &fresh);
        let ids: Vec<_> = projects[0].sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["new", "old"]);
        assert_eq!(projects[0].count, 2);
        // Only the one the server now lists can leave the list; one whose folder is not
        // shown stays (it is not lost, just not on screen).
        assert_eq!(caught_up, vec!["old".to_string()]);
    }

    #[test]
    fn projects_and_loose_sessions_are_listed() {
        let state = json!({
            "projects": [{"name": "app", "path": "C:/app", "count": 3, "sessions": [
                {"id": "s1", "title": "Hello", "busy": true, "pinned": false},
                {"title": "no id is skipped"}
            ]}],
            "no_project": {"sessions": [{"id": "s2", "title": ""}]},
            "sessions": [{"id": "s1", "title": "the cwd project's own list"}]
        });
        let projects = parse_projects(&state);
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].name, "app");
        assert_eq!(projects[0].count, 3);
        assert_eq!(projects[0].sessions.len(), 1);
        assert!(projects[0].sessions[0].busy);
        assert_eq!(projects[1].name, "No project");
        assert_eq!(projects[1].sessions[0].id, "s2");
    }
}
