//! ACP v1 over newline-delimited JSON-RPC on stdio; no changes to the agent's tools or
//! loop. Parity port of `acp.py`.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Map, Value};

use crate::agent::{self, VERSION};
use crate::control::{self, Controller};
use crate::{acp_mcp, mcp, session};

pub const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
        }
    }
}

fn string(obj: &Map<String, Value>, key: &str) -> Result<String, RpcError> {
    match obj.get(key).and_then(Value::as_str) {
        Some(value) if !value.is_empty() && !value.contains('\0') => Ok(value.to_string()),
        _ => Err(RpcError::new(
            -32602,
            format!("{key} must be a nonempty string."),
        )),
    }
}

/// Prompt content blocks as (text, images): text and resource_link become text, embedded
/// resources become text or an image, images are checked against their MIME type.
pub fn content(blocks: Option<&Value>) -> Result<(String, control::Images), RpcError> {
    let Some(blocks) = blocks.and_then(Value::as_array).filter(|b| !b.is_empty()) else {
        return Err(RpcError::new(
            -32602,
            "prompt must be a nonempty list of content blocks.",
        ));
    };
    let mut texts: Vec<String> = Vec::new();
    let mut images: control::Images = Vec::new();
    for block in blocks {
        let Some(block) = block.as_object() else {
            return Err(RpcError::new(-32602, "Content blocks must be objects."));
        };
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let Some(text) = block.get("text").and_then(Value::as_str) else {
                    return Err(RpcError::new(-32602, "Text content must be a string."));
                };
                texts.push(text.to_string());
            }
            Some("resource_link") => {
                texts.push(format!(
                    "{}: {}",
                    string(block, "name")?,
                    string(block, "uri")?
                ));
            }
            Some(kind @ ("image" | "resource")) => {
                let resource = if kind == "image" {
                    Some(block)
                } else {
                    block.get("resource").and_then(Value::as_object)
                };
                let Some(resource) = resource else {
                    return Err(RpcError::new(-32602, "resource must be an object."));
                };
                let label = if kind == "image" {
                    "image".to_string()
                } else {
                    string(resource, "uri")?
                };
                if kind == "resource" {
                    if let Some(text) = resource.get("text").and_then(Value::as_str) {
                        texts.push(format!("{label}:\n{text}"));
                        continue;
                    }
                }
                let encoded = string(resource, if kind == "image" { "data" } else { "blob" })?;
                let data = base64::engine::general_purpose::STANDARD
                    .decode(&encoded)
                    .map_err(|_| RpcError::new(-32602, "Invalid base64 content."))?;
                let mime = resource
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if mime.starts_with("image/") {
                    let part = agent::image_part(&data);
                    let ok = part.as_ref().is_some_and(|part| {
                        part.get("image_url")
                            .and_then(Value::as_str)
                            .is_some_and(|url| url.starts_with(&format!("data:{mime};")))
                    });
                    if !ok {
                        return Err(RpcError::new(
                            -32602,
                            "Unsupported image format or mismatched MIME type.",
                        ));
                    }
                    images.push((label, data));
                } else if kind == "resource" {
                    match String::from_utf8(data) {
                        Ok(text) => texts.push(format!("{label}:\n{text}")),
                        Err(_) => {
                            return Err(RpcError::new(
                                -32602,
                                "Binary resources other than images are not supported.",
                            ))
                        }
                    }
                } else {
                    return Err(RpcError::new(
                        -32602,
                        "Image content requires a supported image MIME type.",
                    ));
                }
            }
            _ => return Err(RpcError::new(-32602, "Unsupported prompt content type.")),
        }
    }
    let text = texts.join("\n\n");
    if images.len() > control::IMAGES_MAX || (text.trim().is_empty() && images.is_empty()) {
        return Err(RpcError::new(
            -32602,
            "The prompt is empty or contains too many images (maximum 8).",
        ));
    }
    Ok((text, images))
}

type WriteFn = Arc<dyn Fn(&Map<String, Value>) + Send + Sync>;

struct ConversationState {
    active: bool,
    cancelled: bool,
    status: String,
    not_sent: bool, // the turn ended before the prompt was recorded
    tool: Option<String>,
    output: String,
}

pub struct Conversation {
    ctl: Arc<Controller>,
    broker: Arc<acp_mcp::Broker>,
    write: WriteFn,
    state: Mutex<ConversationState>,
    cancel_done: Mutex<bool>,
    cancel_cvar: std::sync::Condvar,
    listener: Mutex<Option<u64>>,
    finished: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Conversation {
    fn new(ctl: Arc<Controller>, broker: Arc<acp_mcp::Broker>, write: WriteFn) -> Arc<Self> {
        let conv = Arc::new(Conversation {
            ctl,
            broker,
            write,
            state: Mutex::new(ConversationState {
                active: false,
                cancelled: false,
                status: "error".into(),
                not_sent: false,
                tool: None,
                output: String::new(),
            }),
            cancel_done: Mutex::new(true),
            cancel_cvar: std::sync::Condvar::new(),
            listener: Mutex::new(None),
            finished: Mutex::new(None),
        });
        let weak = Arc::downgrade(&conv);
        let id = conv.ctl.add_listener(Box::new(move |event| {
            if let Some(conv) = weak.upgrade() {
                conv.event(event);
            }
        }));
        *conv.listener.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);
        conv
    }

    fn session_id(&self) -> String {
        self.ctl
            .dir()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn update(&self, update: Map<String, Value>) {
        let mut message = Map::new();
        message.insert("jsonrpc".into(), json!("2.0"));
        message.insert("method".into(), json!("session/update"));
        message.insert(
            "params".into(),
            json!({"sessionId": self.session_id(), "update": update}),
        );
        (self.write)(&message);
    }

    fn text(&self, kind: &str, text: &str) {
        if !text.is_empty() {
            self.update(obj(json!({
                "sessionUpdate": kind,
                "content": {"type": "text", "text": text},
            })));
        }
    }

    fn start_tool(&self, event: &Map<String, Value>) {
        let tool = uuid_hex();
        let args = event
            .get("args")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let name = event
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.tool = Some(tool.clone());
            state.output = String::new();
        }
        let title = args
            .get("description")
            .filter(|v| mcp::truthy(Some(v)))
            .map(|v| mcp::py_str(Some(v)))
            .unwrap_or_else(|| name.clone());
        self.update(obj(json!({
            "sessionUpdate": "tool_call", "toolCallId": tool, "title": title,
            "kind": if name == "bash" { "execute" } else { "other" },
            "status": "in_progress", "rawInput": args,
        })));
    }

    fn tool_update(&self, text: &str, status: &str) {
        let tool = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tool
            .clone();
        if let Some(tool) = tool {
            self.update(obj(json!({
                "sessionUpdate": "tool_call_update", "toolCallId": tool,
                "status": status,
                "content": [{"type": "content",
                             "content": {"type": "text", "text": text}}],
            })));
        }
    }

    fn event(&self, event: &Map<String, Value>) {
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.active {
                return;
            }
        }
        match kind.as_str() {
            "text" | "reasoning" => {
                self.text(
                    if kind == "text" {
                        "agent_message_chunk"
                    } else {
                        "agent_thought_chunk"
                    },
                    event
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
            }
            "retry" | "transport_fallback" => {
                // ACP chunks cannot be retracted; separate a restarted response from its
                // partial predecessor.
                self.text(
                    "agent_message_chunk",
                    "\n\n[Retrying the model request; partial output may repeat.]\n\n",
                );
            }
            "tool_start" => self.start_tool(event),
            "tool_output" => {
                let output = {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.tool.is_none() {
                        return;
                    }
                    let delta = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    state.output = format!("{}{delta}", state.output)
                        .chars()
                        .take(control::OUTPUT_MAX)
                        .collect();
                    state.output.clone()
                };
                self.tool_update(&output, "in_progress");
            }
            "tool_end" => {
                self.tool_update(
                    event
                        .get("output")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    if mcp::truthy(event.get("ok")) {
                        "completed"
                    } else {
                        "failed"
                    },
                );
                self.state.lock().unwrap_or_else(|e| e.into_inner()).tool = None;
            }
            "turn_end" => {
                let status = event
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.status = status.clone();
                    // only a session another process took first ends in an error with
                    // the message handed back
                    state.not_sent = status == "error" && mcp::truthy(event.get("not_sent"));
                }
                if !matches!(status.as_str(), "replied" | "interrupted" | "error") {
                    self.text(
                        "agent_message_chunk",
                        event
                            .get("summary")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    );
                }
            }
            _ => {}
        }
    }

    fn prompt(
        self: &Arc<Self>,
        rid: Value,
        blocks: Option<&Value>,
        finish: Arc<dyn Fn(Value, Map<String, Value>) + Send + Sync>,
    ) -> Result<(), RpcError> {
        let (text, images) = content(blocks)?;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.active {
                return Err(RpcError::new(
                    -32000,
                    "A prompt is already running in this session.",
                ));
            }
            let problem = session::credentials_problem(&self.ctl.agent_cfg())
                .ok()
                .flatten();
            if problem.is_some() {
                return Err(RpcError::new(
                    -32000,
                    "Authentication required. Run `freehand login` in a terminal first.",
                ));
            }
            state.active = true;
            state.cancelled = false;
            state.status = "error".into();
            state.not_sent = false;
        }
        if let Err(exc) = self.ctl.send(&text, images) {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).active = false;
            // control.ControlError reaches the client as -32000 (Server.receive).
            return Err(RpcError::new(-32000, exc.message));
        }
        let conv = Arc::clone(self);
        let finished = std::thread::Builder::new()
            .name("freehand-acp-prompt".into())
            .spawn(move || {
                conv.ctl.join_worker(Duration::from_secs(86400));
                {
                    {
                        let mut done = conv.cancel_done.lock().unwrap_or_else(|e| e.into_inner());
                        while !*done {
                            done = conv
                                .cancel_cvar
                                .wait(done)
                                .unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    let (reply, tool_output) = {
                        let mut state = conv.state.lock().unwrap_or_else(|e| e.into_inner());
                        let tool_output = if state.tool.is_some() {
                            Some(state.output.clone())
                        } else {
                            None
                        };
                        let reasons: HashMap<&str, &str> = [
                            ("replied", "end_turn"),
                            ("done", "end_turn"),
                            ("stopped_refusal", "refusal"),
                            ("stopped_max_turns", "max_turn_requests"),
                            ("context_full", "max_tokens"),
                        ]
                        .into_iter()
                        .collect();
                        let reply = if state.not_sent {
                            // -32000 as for the busy check in prompt(): nothing was
                            // recorded, so the client may resend
                            obj(json!({"error": {
                                "code": -32000,
                                "message": "Session is running in another Freehand \
                                            process; the prompt was not sent.",
                            }}))
                        } else if state.cancelled || state.status == "interrupted" {
                            obj(json!({"result": {"stopReason": "cancelled"}}))
                        } else if let Some(reason) = reasons.get(state.status.as_str()) {
                            obj(json!({"result": {"stopReason": reason}}))
                        } else {
                            obj(json!({"error": {
                                "code": -32603,
                                "message": "The Freehand turn failed or reached a \
                                            usage limit.",
                            }}))
                        };
                        state.active = false;
                        (reply, tool_output)
                    };
                    if let Some(output) = tool_output {
                        conv.tool_update(&output, "failed");
                        conv.state.lock().unwrap_or_else(|e| e.into_inner()).tool = None;
                    }
                    finish(rid, reply);
                }
            })
            .map_err(|e| RpcError::new(-32603, e.to_string()))?;
        *self.finished.lock().unwrap_or_else(|e| e.into_inner()) = Some(finished);
        Ok(())
    }

    fn cancel(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.active {
                return;
            }
            state.cancelled = true;
        }
        *self.cancel_done.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.ctl.interrupt();
        self.broker.cancel();
        *self.cancel_done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cancel_cvar.notify_all();
    }

    fn replay(&self) {
        for event in control::history(self.ctl.dir()) {
            match event.get("type").and_then(Value::as_str) {
                Some(kind @ ("user" | "assistant" | "thought")) => {
                    self.text(
                        match kind {
                            "user" => "user_message_chunk",
                            "assistant" => "agent_message_chunk",
                            _ => "agent_thought_chunk",
                        },
                        event
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    );
                    if let Some(pictures) = event.get("pictures").and_then(Value::as_array) {
                        for name in pictures {
                            let name = mcp::py_str(Some(name));
                            let path = self.ctl.dir().join("images").join(&name);
                            if let Ok((data, mime)) = self.ctl.image_file(&path.to_string_lossy()) {
                                self.update(obj(json!({
                                    "sessionUpdate": "user_message_chunk",
                                    "content": {
                                        "type": "image", "mimeType": mime,
                                        "data": base64::engine::general_purpose::STANDARD
                                            .encode(data),
                                    },
                                })));
                            }
                        }
                    }
                }
                Some("tool") => {
                    self.start_tool(&event);
                    self.tool_update(
                        event
                            .get("output")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                        if mcp::truthy(event.get("ok")) {
                            "completed"
                        } else {
                            "failed"
                        },
                    );
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).tool = None;
                }
                _ => {}
            }
        }
    }

    fn active(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active
    }

    fn close(&self) {
        self.cancel();
        self.ctl.set_closed();
        self.ctl.suggestions_cancel();
        self.ctl.stop_tail();
        if let Some(finished) = self
            .finished
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !finished.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if finished.is_finished() {
                let _ = finished.join();
            }
        }
        self.broker.close();
        if let Some(id) = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            self.ctl.remove_listener(id);
        }
    }
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// The model list an ACP client's picker shows for a session (Orca reads `models` from the
/// `session/new` and `session/load` responses): the session's current model first, then the
/// connection's list (its saved models, or the service's `/models` list), as ACP's
/// `availableModels` of `{modelId, name}`. Discovery errors leave the current model alone.
fn session_models(cfg: &Map<String, Value>) -> Value {
    let mut current = cfg
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut names: Vec<String> = Vec::new();
    if !current.is_empty() {
        names.push(current.clone());
    }
    if let Ok(list) = crate::ui::offered_models(cfg) {
        for name in list {
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    if current.is_empty() {
        current = names.first().cloned().unwrap_or_default();
    }
    let available: Vec<Value> = names
        .iter()
        .map(|name| json!({"modelId": name, "name": name}))
        .collect();
    json!({"availableModels": available, "currentModelId": current})
}

/// Strip the `\\?\` verbatim prefix Windows canonicalize adds, so paths stored in
/// config.json and handed to cmd.exe/PowerShell stay ordinary drive/UNC paths.
fn normalize_windows_path(path: PathBuf) -> PathBuf {
    crate::snapshots::plain(path)
}

fn canonicalize_path(path: &Path) -> PathBuf {
    normalize_windows_path(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn uuid_hex() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        let _ = file.read_exact(&mut bytes);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub struct Server {
    write: WriteFn,
    overrides: Map<String, Value>,
    state: Mutex<ServerState>,
}

struct ServerState {
    initialized: bool,
    sessions: HashMap<String, Arc<Conversation>>,
    pending: HashSet<String>,
}

impl Server {
    pub fn new(
        write: impl Fn(&Map<String, Value>) + Send + Sync + 'static,
        overrides: Map<String, Value>,
    ) -> Arc<Self> {
        Arc::new(Server {
            write: Arc::new(write),
            overrides,
            state: Mutex::new(ServerState {
                initialized: false,
                sessions: HashMap::new(),
                pending: HashSet::new(),
            }),
        })
    }

    fn finish(&self, rid: Value, reply: Map<String, Value>) {
        let mut message = Map::new();
        message.insert("jsonrpc".into(), json!("2.0"));
        message.insert("id".into(), rid.clone());
        message.extend(reply);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (self.write)(&message);
        state.pending.remove(&pending_key(&rid));
    }

    pub fn receive(self: &Arc<Self>, raw: &[u8]) {
        let msg: Map<String, Value> = match std::str::from_utf8(raw)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
        {
            Some(Value::Object(msg)) => msg,
            Some(_) => {
                self.write_error(Value::Null, -32600, "Invalid request");
                return;
            }
            None => {
                self.write_error(Value::Null, -32700, "Parse error");
                return;
            }
        };
        let id_ok = match msg.get("id") {
            None => true,
            Some(Value::Null) | Some(Value::String(_)) => true,
            Some(Value::Number(n)) => n.is_i64() || n.is_u64(),
            Some(_) => false,
        };
        if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || !msg.get("method").is_some_and(Value::is_string)
            || !id_ok
        {
            self.write_error(Value::Null, -32600, "Invalid request");
            return;
        }
        let method = msg["method"].as_str().unwrap_or_default().to_string();
        let notification = !msg.contains_key("id");
        let rid = msg.get("id").cloned().unwrap_or(Value::Null);
        if notification && method != "session/cancel" {
            return;
        }
        if !notification {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.pending.insert(pending_key(&rid)) {
                // Do not send a second response bearing the id of the still-running
                // request.
                drop(state);
                self.write_error(Value::Null, -32600, "Duplicate outstanding request id");
                return;
            }
        }
        let reply = (|| -> Map<String, Value> {
            let params = match msg.get("params") {
                None => Map::new(),
                Some(Value::Object(params)) => params.clone(),
                Some(_) => {
                    return error_reply(-32602, "params must be an object.");
                }
            };
            match self.dispatch(&method, &params, rid.clone()) {
                Ok(result) => obj(json!({"result": result})),
                Err(DispatchError::Rpc(exc)) => error_reply(exc.code, &exc.message),
                Err(DispatchError::Value) => {
                    error_reply(-32602, "Invalid session or MCP configuration.")
                }
                Err(DispatchError::Control) => {
                    error_reply(-32000, "Session is busy or unavailable.")
                }
                Err(DispatchError::Other) => {
                    // Client MCP values and provider errors may carry secrets. Protocol
                    // diagnostics must not echo them.
                    error_reply(-32603, "Freehand could not complete the request.")
                }
            }
        })();
        if method == "session/prompt" && reply.get("result").is_some() {
            // The prompt's reply comes from its finish thread.
            return;
        }
        if !notification {
            self.finish(rid, reply);
        }
    }

    fn write_error(&self, rid: Value, code: i64, message: &str) {
        let mut reply = Map::new();
        reply.insert("jsonrpc".into(), json!("2.0"));
        reply.insert("id".into(), rid);
        reply.insert("error".into(), json!({"code": code, "message": message}));
        (self.write)(&reply);
    }

    fn dispatch(
        self: &Arc<Self>,
        method: &str,
        params: &Map<String, Value>,
        rid: Value,
    ) -> Result<Map<String, Value>, DispatchError> {
        if method == "initialize" {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.initialized {
                return Err(RpcError::new(-32600, "Already initialized.").into());
            }
            let version_ok = params
                .get("protocolVersion")
                .and_then(Value::as_i64)
                .is_some_and(|v| v >= 1)
                && params
                    .get("protocolVersion")
                    .is_some_and(|v| v.is_i64() || v.is_u64());
            if !version_ok {
                return Err(
                    RpcError::new(-32602, "protocolVersion must be a positive integer.").into(),
                );
            }
            if let Some(capabilities) = params.get("clientCapabilities") {
                if !capabilities.is_object() {
                    return Err(
                        RpcError::new(-32602, "clientCapabilities must be an object.").into(),
                    );
                }
            }
            state.initialized = true;
            return Ok(obj(json!({
                "protocolVersion": 1,
                "agentInfo": {"name": "freehand", "version": VERSION},
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {"image": true, "embeddedContext": true},
                    "mcpCapabilities": {"http": true, "sse": false},
                },
                "authMethods": [],
            })));
        }
        if !self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .initialized
        {
            return Err(RpcError::new(-32600, "Initialize the connection first.").into());
        }
        if method == "session/new" || method == "session/load" {
            return self.open(params, method == "session/load");
        }
        if method == "session/list" {
            return Ok(obj(json!({"sessions": []})));
        }
        if !matches!(
            method,
            "session/prompt"
                | "session/cancel"
                | "session/set_model"
                | "session/set_mode"
                | "session/set_config_option"
                | "session/close"
        ) {
            return Err(RpcError::new(-32601, "Method not found").into());
        }
        let sid = string(params, "sessionId")?;
        let conv = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .get(&sid)
            .cloned();
        let Some(conv) = conv else {
            return Err(RpcError::new(
                -32602,
                "Unknown sessionId; create or load the session first.",
            )
            .into());
        };
        if method == "session/cancel" {
            conv.cancel();
        } else if method == "session/set_model" {
            let model = string(params, "modelId")?;
            conv.ctl
                .configure("model", json!(model))
                .map_err(|exc| RpcError::new(-32602, exc.message))?;
        } else if method == "session/set_mode" {
            let _ = string(params, "modeId")?;
        } else if method == "session/set_config_option" {
            let config_id = string(params, "configId")?;
            let Some(value) = params.get("value") else {
                return Err(RpcError::new(-32602, "value is required.").into());
            };
            let key = match config_id.as_str() {
                "model" => Some("model"),
                "reasoning_effort" | "thought_level" | "effort" => Some("reasoning_effort"),
                _ => None,
            };
            if let Some(key) = key {
                conv.ctl
                    .configure(key, value.clone())
                    .map_err(|exc| RpcError::new(-32602, exc.message))?;
            }
            let option = if value.is_boolean() {
                json!({"id": config_id, "name": config_id, "type": "boolean", "currentValue": value})
            } else {
                json!({"id": config_id, "name": config_id, "type": "select",
                       "currentValue": value,
                       "options": [{"value": value, "name": value}]})
            };
            return Ok(obj(json!({"configOptions": [option]})));
        } else if method == "session/close" {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sessions
                .remove(&sid);
            conv.close();
        } else {
            let server = Arc::clone(self);
            let finish: Arc<dyn Fn(Value, Map<String, Value>) + Send + Sync> =
                Arc::new(move |rid, reply| server.finish(rid, reply));
            conv.prompt(rid, params.get("prompt"), finish)
                .map_err(|exc| {
                    if exc.code == -32000
                        && exc.message != "A prompt is already running in this session."
                        && !exc.message.starts_with("Authentication required")
                    {
                        DispatchError::Control
                    } else {
                        DispatchError::Rpc(exc)
                    }
                })?;
        }
        Ok(Map::new())
    }

    fn open(
        self: &Arc<Self>,
        params: &Map<String, Value>,
        load: bool,
    ) -> Result<Map<String, Value>, DispatchError> {
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let known = params
                .get("sessionId")
                .and_then(Value::as_str)
                .is_some_and(|sid| state.sessions.contains_key(sid));
            if state.sessions.len() >= 64 && (!load || !known) {
                return Err(RpcError::new(
                    -32001,
                    "Too many open sessions; start another ACP connection.",
                )
                .into());
            }
        }
        let cwd = PathBuf::from(string(params, "cwd")?);
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(
                RpcError::new(-32602, "cwd must be an existing absolute directory.").into(),
            );
        }
        let cwd = canonicalize_path(&cwd);
        let specs =
            acp_mcp::validate(params.get("mcpServers"), &cwd).map_err(|_| DispatchError::Value)?;
        let directory = if load {
            let sid = string(params, "sessionId")?;
            if !valid_session_id(&sid) {
                return Err(RpcError::new(-32602, "Invalid sessionId.").into());
            }
            let directory = session::sessions_dir().join(&sid);
            if directory.is_symlink() || !directory.join("config.json").is_file() {
                return Err(RpcError::new(-32602, "Session not found.").into());
            }
            let config: Map<String, Value> = std::fs::read_to_string(directory.join("config.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|v| v.as_object().cloned())
                .ok_or(DispatchError::Other)?;
            let workdir = config
                .get("workdir")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let workdir = canonicalize_path(Path::new(workdir));
            if workdir != cwd {
                return Err(RpcError::new(
                    -32602,
                    "cwd does not match the saved session directory.",
                )
                .into());
            }
            let old = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sessions
                .get(&sid)
                .cloned();
            if let Some(old) = old {
                if old.active() {
                    return Err(RpcError::new(
                        -32000,
                        "Cannot load a session while a prompt is running.",
                    )
                    .into());
                }
                old.close();
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .sessions
                    .remove(&sid);
            }
            directory
        } else {
            session::create(Some(&cwd), true, Some(&self.overrides), true, None, false)
                .map_err(|_| DispatchError::Other)?
        };
        let broker = Arc::new(
            acp_mcp::Broker::new(&directory, specs).map_err(|e| match e {
                acp_mcp::BrokerError::Value(_) => DispatchError::Value,
                acp_mcp::BrokerError::Other(_) => DispatchError::Other,
            })?,
        );
        let opened = (|| -> Result<Arc<Conversation>, DispatchError> {
            let ctl =
                Arc::new(Controller::new(&directory, &cwd).map_err(|_| DispatchError::Other)?);
            if ctl.locked_elsewhere() {
                ctl.set_closed();
                ctl.suggestions_cancel();
                return Err(RpcError::new(
                    -32000,
                    "Session is running in another Freehand process.",
                )
                .into());
            }
            let known = acp_mcp::servers(&session::load_settings(), &directory)
                .map_err(|_| DispatchError::Other)?;
            let names: Vec<String> = known
                .iter()
                .filter(|(_, spec)| !mcp::truthy(spec.get("_acp_removed")))
                .map(|(name, _)| name.clone())
                .collect();
            ctl.set_mcp_names(names.clone());
            if load && !ctl.fresh() {
                ctl.set_mcp_refresh(format!(
                    "<context>\nMCP connections have been refreshed for this session. \
                     The current server list replaces the earlier list.\n{}\n</context>",
                    if names.is_empty() {
                        "No MCP servers.".to_string()
                    } else {
                        mcp::note(&names, &format!("{} mcp", session::own_command()))
                    }
                ));
            }
            let conv = Conversation::new(ctl, Arc::clone(&broker), Arc::clone(&self.write));
            if load {
                conv.replay();
            }
            Ok(conv)
        })();
        let conv = match opened {
            Ok(conv) => conv,
            Err(e) => {
                broker.close();
                return Err(e);
            }
        };
        let sid = directory
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let models = session_models(&conv.ctl.agent_cfg());
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .insert(sid.clone(), conv);
        Ok(if load {
            obj(json!({"models": models}))
        } else {
            obj(json!({"sessionId": sid, "models": models}))
        })
    }

    pub fn close(&self) {
        let sessions: Vec<Arc<Conversation>> = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .values()
            .cloned()
            .collect();
        for conv in &sessions {
            conv.cancel();
        }
        for conv in &sessions {
            conv.close();
        }
    }

    #[cfg(test)]
    fn session_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .len()
    }
}

enum DispatchError {
    Rpc(RpcError),
    Value,
    Control,
    Other,
}

impl From<RpcError> for DispatchError {
    fn from(exc: RpcError) -> Self {
        DispatchError::Rpc(exc)
    }
}

fn error_reply(code: i64, message: &str) -> Map<String, Value> {
    obj(json!({"error": {"code": code, "message": message}}))
}

fn pending_key(rid: &Value) -> String {
    // Python set membership: 1 and "1" differ, 1 and True collide (bool ids are rejected
    // before this), null is its own.
    match rid {
        Value::Null => "null".into(),
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => format!("j:{other}"),
    }
}

fn valid_session_id(sid: &str) -> bool {
    let bytes = sid.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Bounded output: memory stays bounded however slowly the client reads, and a client
/// that stops reading holds up a sender (and with it a cancellation) for at most
/// STALL_S, after which it counts as gone.
pub struct Stdio {
    queue: std::sync::mpsc::SyncSender<Vec<u8>>,
    stopped: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Stdio {
    pub const STALL_S: f64 = 5.0; // how long the client may leave one message unread before it counts as gone

    pub fn new() -> Self {
        Self::with_stall(Self::STALL_S)
    }

    fn with_stall(stall_s: f64) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(128);
        let stopped = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let thread = {
            let stopped = Arc::clone(&stopped);
            let done = Arc::clone(&done);
            std::thread::Builder::new()
                .name("freehand-acp-stdout".into())
                .spawn(move || write_loop(rx, stopped, done, stall_s))
                .expect("spawn acp stdout writer")
        };
        Stdio {
            queue: tx,
            stopped,
            done,
            thread: Mutex::new(Some(thread)),
        }
    }

    pub fn send(&self, msg: &Map<String, Value>) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let data = format!(
            "{}\n",
            mcp::py_json_dumps(&Value::Object(msg.clone()), false, false)
        )
        .into_bytes();
        // A burst, such as the replay of a long session on session/load, outruns the
        // writer even while the client reads: wait for room. write_loop decides when the
        // client has stopped reading, and sets stopped then.
        let mut data = data;
        while !self.stopped.load(Ordering::SeqCst) {
            match self.queue.try_send(data) {
                Ok(()) => return,
                Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                    data = returned;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
            }
        }
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn finish(&self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let deadline = Instant::now() + Duration::from_secs(6);
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

impl Default for Stdio {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
fn write_loop(
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    stopped: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    stall_s: f64,
) {
    use std::os::unix::io::AsRawFd;
    let stdout = std::io::stdout();
    let fd = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
    'outer: while !stopped.load(Ordering::SeqCst) {
        let data = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(data) => data,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if done.load(Ordering::SeqCst) {
                    break;
                }
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let mut rest: &[u8] = &data;
        let deadline = Instant::now() + Duration::from_secs_f64(stall_s);
        while !rest.is_empty() && !stopped.load(Ordering::SeqCst) {
            if Instant::now() > deadline {
                stopped.store(true, Ordering::SeqCst);
                break 'outer;
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
            if ready > 0 && pfd.revents & libc::POLLOUT != 0 {
                let written =
                    unsafe { libc::write(fd, rest.as_ptr() as *const libc::c_void, rest.len()) };
                if written > 0 {
                    rest = &rest[written as usize..];
                } else if written < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::WouldBlock {
                        break 'outer;
                    }
                }
            } else if ready > 0 && pfd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                break 'outer;
            }
        }
    }
    // however the writer ends, no sender is left waiting for room
    stopped.store(true, Ordering::SeqCst);
}

#[cfg(not(unix))]
fn write_loop(
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    stopped: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    _stall_s: f64,
) {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    while !stopped.load(Ordering::SeqCst) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(data) => {
                if stdout
                    .write_all(&data)
                    .and_then(|()| stdout.flush())
                    .is_err()
                {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if done.load(Ordering::SeqCst) {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    stopped.store(true, Ordering::SeqCst);
}

pub fn run(overrides: Map<String, Value>) -> i32 {
    let wire = Arc::new(Stdio::new());
    let server = {
        let wire = Arc::clone(&wire);
        Server::new(move |msg| wire.send(msg), overrides)
    };
    let mut buffer: Vec<u8> = Vec::new();
    let mut failure: Option<RpcError> = None;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let stdin = std::io::stdin();
        let fd = stdin.as_raw_fd();
        let mut chunk = [0u8; 65536];
        'read: while !wire.stopped() {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
            if ready <= 0 {
                continue;
            }
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
            if n <= 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n as usize]);
            while let Some(at) = buffer.iter().position(|b| *b == b'\n') {
                let raw: Vec<u8> = buffer.drain(..=at).collect();
                let raw = &raw[..raw.len() - 1];
                if raw.len() > MAX_BYTES {
                    failure = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
                    break 'read;
                }
                server.receive(raw);
            }
            if buffer.len() > MAX_BYTES {
                failure = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
                break;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        let mut chunk = [0u8; 65536];
        'read: while !wire.stopped() {
            match input.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            }
            while let Some(at) = buffer.iter().position(|b| *b == b'\n') {
                let raw: Vec<u8> = buffer.drain(..=at).collect();
                let raw = &raw[..raw.len() - 1];
                if raw.len() > MAX_BYTES {
                    failure = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
                    break 'read;
                }
                server.receive(raw);
            }
            if buffer.len() > MAX_BYTES {
                failure = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
                break;
            }
        }
    }
    if let Some(exc) = failure {
        let mut message = Map::new();
        message.insert("jsonrpc".into(), json!("2.0"));
        message.insert("id".into(), Value::Null);
        message.insert(
            "error".into(),
            json!({"code": exc.code, "message": exc.message}),
        );
        wire.send(&message);
    }
    server.close();
    drop(server);
    wire.finish();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "freehand-acp-test-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn home_root(tag: &str) -> (PathBuf, crate::session::TestEnvGuard) {
        let root = temp_root(tag);
        let guard = crate::session::test_env_guard(&root.join("home"));
        (root, guard)
    }

    /// A scripted Responses API, as tests/fakes.py: each entry is the output items for
    /// one request, streamed as SSE with the reasoning item first.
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
            let script = Arc::new(Mutex::new(std::collections::VecDeque::from(script)));
            {
                let requests = Arc::clone(&requests);
                std::thread::spawn(move || {
                    for stream in listener.incoming() {
                        let Ok(mut stream) = stream else { break };
                        let requests = Arc::clone(&requests);
                        let script = Arc::clone(&script);
                        std::thread::spawn(move || {
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut first = String::new();
                            let _ = reader.read_line(&mut first);
                            if !first.starts_with("POST ") {
                                // A model listing (`GET /models`) is not part of the scripted
                                // conversation: answer it without consuming a scripted output.
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                                );
                                return;
                            }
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
                            let request: Value =
                                serde_json::from_slice(&body).unwrap_or(Value::Null);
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
            }
            FakeResponses {
                url: format!("http://127.0.0.1:{port}"),
                requests,
            }
        }

        fn configure(&self) {
            std::env::set_var("ACP_TEST_KEY", "offline-test");
            session::write_settings(
                &json!({
                    "api_base": self.url, "provider": "openai-responses",
                    "api_key_env": "ACP_TEST_KEY", "model": "offline",
                    "session_titles": "off",
                })
                .as_object()
                .unwrap()
                .clone(),
            )
            .unwrap();
        }
    }

    struct Peer {
        server: Arc<Server>,
        out: Arc<Mutex<Vec<Map<String, Value>>>>,
        n: i64,
    }

    impl Peer {
        fn new() -> Self {
            let out: Arc<Mutex<Vec<Map<String, Value>>>> = Arc::new(Mutex::new(Vec::new()));
            let server = {
                let out = Arc::clone(&out);
                Server::new(move |msg| out.lock().unwrap().push(msg.clone()), Map::new())
            };
            Peer { server, out, n: 0 }
        }

        fn send(&mut self, method: &str, params: Value) -> i64 {
            self.n += 1;
            let msg = json!({"jsonrpc": "2.0", "id": self.n, "method": method,
                             "params": params});
            self.server.receive(msg.to_string().as_bytes());
            self.n
        }

        fn notify(&mut self, method: &str, params: Value) {
            let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
            self.server.receive(msg.to_string().as_bytes());
        }

        fn response(&self, rid: i64) -> Map<String, Value> {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(msg) = self
                    .out
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|m| m.get("id") == Some(&json!(rid)))
                {
                    return msg.clone();
                }
                assert!(Instant::now() < deadline, "ACP response did not arrive");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn request(&mut self, method: &str, params: Value) -> Value {
            let rid = self.send(method, params);
            let msg = self.response(rid);
            assert!(msg.get("error").is_none(), "{msg:?}");
            msg["result"].clone()
        }

        fn initialize(&mut self) -> Value {
            self.request(
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": {}}),
            )
        }

        fn new_session(&mut self, cwd: &Path, servers: Value) -> String {
            self.request(
                "session/new",
                json!({"cwd": cwd.to_string_lossy(), "mcpServers": servers}),
            )["sessionId"]
                .as_str()
                .unwrap()
                .to_string()
        }

        fn prompt(&mut self, sid: &str, text: &str) -> i64 {
            self.send(
                "session/prompt",
                json!({"sessionId": sid,
                       "prompt": [{"type": "text", "text": text}]}),
            )
        }

        fn updates(&self, kind: &str) -> Vec<Value> {
            self.out
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.get("method").and_then(Value::as_str) == Some("session/update"))
                .map(|m| m["params"]["update"].clone())
                .filter(|u| u["sessionUpdate"] == json!(kind))
                .collect()
        }

        fn close(&self) {
            self.server.close();
        }
    }

    #[test]
    fn initialize_validation_and_session_new() {
        let (root, _guard) = home_root("init");
        let mut peer = Peer::new();
        let early = {
            let rid = peer.send(
                "session/new",
                json!({"cwd": root.to_string_lossy(), "mcpServers": []}),
            );
            peer.response(rid)
        };
        assert_eq!(early["error"]["code"], json!(-32600));
        let hello = peer.initialize();
        assert_eq!(hello["protocolVersion"], json!(1));
        assert_eq!(hello["agentCapabilities"]["loadSession"], json!(true));
        assert_eq!(
            hello["agentCapabilities"]["mcpCapabilities"],
            json!({"http": true, "sse": false})
        );
        let unknown = {
            let rid = peer.send("not/a/method", json!({}));
            peer.response(rid)
        };
        assert_eq!(unknown["error"]["code"], json!(-32601));
        for params in [
            json!({"cwd": ".", "mcpServers": []}),
            json!({"cwd": root.to_string_lossy(), "mcpServers": [{}]}),
        ] {
            let reply = {
                let rid = peer.send("session/new", params);
                peer.response(rid)
            };
            assert_eq!(reply["error"]["code"], json!(-32602));
        }
        let sid = peer.new_session(&root, json!([]));
        let config: Value = serde_json::from_str(
            &std::fs::read_to_string(session::sessions_dir().join(&sid).join("config.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(config["project_instructions"], json!(false));
        let created = peer.request(
            "session/new",
            json!({"cwd": root.to_string_lossy(), "mcpServers": []}),
        );
        assert!(created["models"]["availableModels"].is_array());
        assert!(created["models"]["currentModelId"].is_string());

        // The ACP methods Orca calls to switch a session's model, modes and config
        // options, and to close it, are answered rather than rejected as unknown.
        let model = peer.request(
            "session/set_model",
            json!({"sessionId": sid, "modelId": "switched-model"}),
        );
        assert!(model.is_object());
        let config: Value = serde_json::from_str(
            &std::fs::read_to_string(session::sessions_dir().join(&sid).join("config.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(config["model"], json!("switched-model"));
        let options = peer.request(
            "session/set_config_option",
            json!({"sessionId": sid, "configId": "reasoning_effort",
                   "value": "low"}),
        );
        assert_eq!(options["configOptions"][0]["id"], json!("reasoning_effort"));
        assert_eq!(options["configOptions"][0]["currentValue"], json!("low"));
        let flagged = peer.request(
            "session/set_config_option",
            json!({"sessionId": sid, "configId": "auto_approve", "value": true}),
        );
        assert_eq!(flagged["configOptions"][0]["type"], json!("boolean"));
        assert!(flagged["configOptions"][0]["currentValue"].as_bool().unwrap());
        let mode = peer.request(
            "session/set_mode",
            json!({"sessionId": sid, "modeId": "plan"}),
        );
        assert!(mode.is_object());
        let listed = peer.request("session/list", json!({}));
        assert_eq!(listed["sessions"], json!([]));
        let closed = peer.request("session/close", json!({"sessionId": sid}));
        assert!(closed.is_object());
        let gone = {
            let rid = peer.send(
                "session/set_model",
                json!({"sessionId": sid, "modelId": "again"}),
            );
            peer.response(rid)
        };
        assert_eq!(gone["error"]["code"], json!(-32602));
        peer.close();
    }

    #[test]
    fn prompt_bash_stream_and_reload() {
        let (root, _guard) = home_root("prompt");
        let srv = FakeResponses::new(vec![
            vec![call(
                "bash",
                1,
                json!({"command": "printf acp-demo > result.txt; printf running"}),
            )],
            vec![say("Done ✓")],
            vec![say("Resumed")],
        ]);
        srv.configure();
        let mut peer = Peer::new();
        peer.initialize();
        let sid = peer.new_session(&root, json!([]));
        let reply = {
            let rid = peer.prompt(&sid, "write a file");
            peer.response(rid)
        };
        assert_eq!(reply["result"], json!({"stopReason": "end_turn"}));
        assert_eq!(
            std::fs::read_to_string(root.join("result.txt")).unwrap(),
            "acp-demo"
        );
        let chunks: String = peer
            .updates("agent_message_chunk")
            .iter()
            .filter_map(|u| u["content"]["text"].as_str())
            .collect();
        assert!(chunks.contains("Done ✓"), "{chunks}");
        let starts = peer.updates("tool_call");
        let ends = peer.updates("tool_call_update");
        assert_eq!(starts[0]["kind"], json!("execute"));
        assert_eq!(ends.last().unwrap()["toolCallId"], starts[0]["toolCallId"]);
        assert_eq!(ends.last().unwrap()["status"], json!("completed"));
        peer.close();

        let mut resumed = Peer::new();
        resumed.initialize();
        resumed.request(
            "session/load",
            json!({"sessionId": sid, "cwd": root.to_string_lossy(), "mcpServers": []}),
        );
        assert!(!resumed.updates("user_message_chunk").is_empty());
        assert!(!resumed.updates("tool_call").is_empty());
        assert_eq!(srv.requests.lock().unwrap().len(), 2);
        let reply = {
            let rid = resumed.prompt(&sid, "continue");
            resumed.response(rid)
        };
        assert_eq!(reply["result"]["stopReason"], json!("end_turn"));
        assert_eq!(srv.requests.lock().unwrap().len(), 3);
        resumed.close();
    }

    #[cfg(unix)]
    #[test]
    fn cancel_running_command_and_continue() {
        let (root, _guard) = home_root("cancel");
        let command = "echo $$ > command.pid; printf started; sleep 20; touch should-not-exist";
        let srv = FakeResponses::new(vec![
            vec![call("bash", 1, json!({"command": command}))],
            vec![say("Again")],
        ]);
        srv.configure();
        let mut peer = Peer::new();
        peer.initialize();
        let sid = peer.new_session(&root, json!([]));
        let rid = peer.prompt(&sid, "wait");
        let deadline = Instant::now() + Duration::from_secs(15);
        while peer.updates("tool_call").is_empty() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        while !peer
            .updates("tool_call_update")
            .iter()
            .any(|u| u["content"][0]["content"]["text"] == json!("started"))
        {
            assert!(Instant::now() < deadline, "tool output did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        }
        let pid: i32 = std::fs::read_to_string(root.join("command.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        let busy = {
            let rid = peer.prompt(&sid, "must not steer");
            peer.response(rid)
        };
        assert!(busy.get("error").is_some(), "{busy:?}");
        peer.notify("session/cancel", json!({"sessionId": sid}));
        let reply = peer.response(rid);
        assert_eq!(reply["result"], json!({"stopReason": "cancelled"}));
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
        assert!(!root.join("should-not-exist").exists());
        let reply = {
            let rid = peer.prompt(&sid, "continue");
            peer.response(rid)
        };
        assert_eq!(reply["result"]["stopReason"], json!("end_turn"));
        peer.close();
    }

    #[cfg(windows)]
    #[test]
    fn cancel_running_cmd_on_windows_and_continue() {
        let (root, _guard) = home_root("cancel-win");
        let command = "echo started& ping -n 30 127.0.0.1 >nul & echo bad>should-not-exist.txt";
        let srv = FakeResponses::new(vec![
            vec![call("bash", 1, json!({"command": command}))],
            vec![say("Again")],
        ]);
        srv.configure();
        let mut peer = Peer::new();
        peer.initialize();
        let sid = peer.new_session(&root, json!([]));
        let rid = peer.prompt(&sid, "wait");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !peer
            .updates("tool_call_update")
            .iter()
            .any(|u| u["content"][0]["content"]["text"].as_str().map(str::trim) == Some("started"))
        {
            assert!(Instant::now() < deadline, "tool output did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        }
        peer.notify("session/cancel", json!({"sessionId": sid}));
        let reply = peer.response(rid);
        assert_eq!(reply["result"], json!({"stopReason": "cancelled"}));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!root.join("should-not-exist.txt").exists());
        let reply = {
            let rid = peer.prompt(&sid, "continue");
            peer.response(rid)
        };
        assert_eq!(reply["result"]["stopReason"], json!("end_turn"));
        peer.close();
    }

    #[cfg(windows)]
    #[test]
    fn prompt_bash_windows_defaults_to_cmd() {
        let (root, _guard) = home_root("prompt-win");
        let srv = FakeResponses::new(vec![
            vec![call(
                "bash",
                1,
                json!({"command": "echo hello>hello.txt & type hello.txt"}),
            )],
            vec![say("Done")],
        ]);
        srv.configure();
        let mut peer = Peer::new();
        peer.initialize();
        let sid = peer.new_session(&root, json!([]));
        let reply = {
            let rid = peer.prompt(&sid, "write a file");
            peer.response(rid)
        };
        assert_eq!(reply["result"], json!({"stopReason": "end_turn"}));
        assert_eq!(
            std::fs::read_to_string(root.join("hello.txt"))
                .unwrap()
                .trim(),
            "hello"
        );
        let ends = peer.updates("tool_call_update");
        assert_eq!(ends.last().unwrap()["status"], json!("completed"));
        peer.close();
    }

    #[test]
    fn image_and_embedded_context_survive_reload() {
        let (root, _guard) = home_root("image");
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let srv = FakeResponses::new(vec![vec![say("Saw context")]]);
        srv.configure();
        let mut peer = Peer::new();
        peer.initialize();
        let sid = peer.new_session(&root, json!([]));
        peer.request(
            "session/prompt",
            json!({"sessionId": sid, "prompt": [
                {"type": "image", "mimeType": "image/png", "data": png},
                {"type": "resource",
                 "resource": {"uri": "file:///demo.py", "text": "print('demo')"}},
                {"type": "resource_link", "uri": "file:///reference.md",
                 "name": "reference"},
            ]}),
        );
        {
            let requests = srv.requests.lock().unwrap();
            let parts = requests[0]["input"][0]["content"].as_array().unwrap();
            assert!(parts.iter().any(|p| p["type"] == json!("input_image")));
            let text = parts[0]["text"].as_str().unwrap();
            assert!(text.contains("print('demo')"), "{text}");
            assert!(text.contains("file:///reference.md"), "{text}");
        }
        peer.close();
        let mut peer = Peer::new();
        peer.initialize();
        peer.request(
            "session/load",
            json!({"sessionId": sid, "cwd": root.to_string_lossy(), "mcpServers": []}),
        );
        assert!(peer
            .updates("user_message_chunk")
            .iter()
            .any(|u| u["content"]["data"] == json!(png)));
        peer.close();
    }

    #[test]
    fn prompt_rejects_bad_content_and_load_rejects_traversal() {
        let (root, _guard) = home_root("bad");
        let mut peer = Peer::new();
        peer.initialize();
        let sid = peer.new_session(&root, json!([]));
        for blocks in [
            json!([]),
            json!([{"type": "audio", "data": "AA==", "mimeType": "audio/wav"}]),
            json!([{"type": "image", "data": "not base64", "mimeType": "image/png"}]),
            json!([{"type": "text", "text": 1}]),
            json!([{"type": "resource", "resource": {}}]),
        ] {
            let reply = {
                let rid = peer.send(
                    "session/prompt",
                    json!({"sessionId": sid, "prompt": blocks}),
                );
                peer.response(rid)
            };
            assert_eq!(reply["error"]["code"], json!(-32602), "{reply:?}");
        }
        for bad in ["../elsewhere", "..", "/tmp", "not-found"] {
            let reply = {
                let rid = peer.send(
                    "session/load",
                    json!({"sessionId": bad, "cwd": root.to_string_lossy(),
                       "mcpServers": []}),
                );
                peer.response(rid)
            };
            assert_eq!(reply["error"]["code"], json!(-32602), "{bad}");
        }
        let reply = {
            let rid = peer.send(
                "session/load",
                json!({"sessionId": sid, "cwd": "/tmp", "mcpServers": []}),
            );
            peer.response(rid)
        };
        assert_eq!(reply["error"]["code"], json!(-32602));
        let reply = {
            let rid = peer.prompt(&sid, "no credentials");
            peer.response(rid)
        };
        assert_eq!(reply["error"]["code"], json!(-32000));
        peer.close();
    }

    #[test]
    fn bad_json_notifications_and_duplicate_ids() {
        let (root, _guard) = home_root("frames");
        let _ = root;
        let mut peer = Peer::new();
        peer.server.receive(b"{bad json}");
        peer.server.receive(b"[]");
        {
            let out = peer.out.lock().unwrap();
            assert_eq!(out[0]["error"]["code"], json!(-32700));
            assert_eq!(out[0]["id"], Value::Null);
            assert_eq!(out[1]["error"]["code"], json!(-32600));
            assert_eq!(out[1]["id"], Value::Null);
        }
        peer.initialize();
        peer.notify("unknown/notification", json!({}));
        peer.notify("session/cancel", json!({"sessionId": "not-found"}));
        let before = peer.out.lock().unwrap().len();
        let reply = {
            let rid = peer.send("unknown/request", json!({}));
            peer.response(rid)
        };
        assert_eq!(reply["error"]["code"], json!(-32601));
        assert_eq!(peer.out.lock().unwrap().len(), before + 1);
        peer.close();
    }

    #[test]
    fn load_replays_a_long_history() {
        let (root, _guard) = home_root("replay");
        let mut peer = Peer::new();
        peer.initialize();
        let sid = peer.new_session(&root, json!([]));
        peer.close();
        let turns = 150;
        let journal = session::sessions_dir()
            .join(&sid)
            .join("log")
            .join("journal.jsonl");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let mut text = String::new();
        for n in 0..turns {
            text.push_str(&format!(
                "{{\"kind\": \"user\", \"text\": \"question {n}\"}}\n"
            ));
            text.push_str(&format!(
                "{{\"kind\": \"assistant\", \"text\": \"answer {n}\"}}\n"
            ));
        }
        std::fs::write(&journal, text).unwrap();
        let mut resumed = Peer::new();
        resumed.initialize();
        let result = resumed.request(
            "session/load",
            json!({"sessionId": sid, "cwd": root.to_string_lossy(), "mcpServers": []}),
        );
        assert_eq!(
            result["models"]["availableModels"][0]["modelId"],
            result["models"]["currentModelId"]
        );
        let asked: Vec<String> = resumed
            .updates("user_message_chunk")
            .iter()
            .map(|u| u["content"]["text"].as_str().unwrap().to_string())
            .collect();
        let answered: Vec<String> = resumed
            .updates("agent_message_chunk")
            .iter()
            .map(|u| u["content"]["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            asked,
            (0..turns)
                .map(|n| format!("question {n}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            answered,
            (0..turns)
                .map(|n| format!("answer {n}"))
                .collect::<Vec<_>>()
        );
        resumed.close();
    }

    #[test]
    fn retry_notice_separates_repeated_partial_text() {
        let (root, _guard) = home_root("retry");
        let directory = session::create(Some(&root), true, None, true, None, false).unwrap();
        let ctl = Arc::new(Controller::new(&directory, &root).unwrap());
        let broker = Arc::new(acp_mcp::Broker::new(&directory, Vec::new()).unwrap());
        let out: Arc<Mutex<Vec<Map<String, Value>>>> = Arc::new(Mutex::new(Vec::new()));
        let conv = Conversation::new(ctl, broker, {
            let out = Arc::clone(&out);
            Arc::new(move |msg: &Map<String, Value>| out.lock().unwrap().push(msg.clone()))
        });
        conv.state.lock().unwrap().active = true;
        for event in ["retry", "transport_fallback"] {
            out.lock().unwrap().clear();
            conv.event(&obj(json!({"type": "text", "delta": "partial"})));
            conv.event(&obj(json!({
                "type": event,
                "error": "private-provider-credential",
                "message": "private-provider-credential",
            })));
            conv.event(&obj(json!({"type": "text", "delta": "replacement"})));
            let text: String = out
                .lock()
                .unwrap()
                .iter()
                .filter_map(|m| {
                    m["params"]["update"]["content"]["text"]
                        .as_str()
                        .map(str::to_string)
                })
                .collect();
            assert!(text.to_lowercase().contains("retry"), "{text}");
            assert!(!text.contains("private-provider-credential"), "{text}");
            assert!(text.starts_with("partial") && text.ends_with("replacement"));
        }
        conv.close();
    }
}
