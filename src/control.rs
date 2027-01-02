//! A session driven by a program instead of the terminal interface: the web and desktop
//! interface (server.py) and the ACP agent. Parity port of `control.py`.
//!
//! A Controller owns one session's Agent. It runs each turn in a thread, as the terminal
//! interface does (a snapshot of the files first, the environment and instructions in front
//! of the first message, messages typed meanwhile delivered at the model's next step), and
//! reports what happens as plain maps to whoever listens. What has happened before is read
//! back from the journal with `history()`, in the same shapes.
//!
//! The agent itself is behind a mutex the worker thread holds for a turn; everything
//! another thread needs mid-turn (cancel, queue, take pending) goes through the agent's
//! shared handle, as the Python original reaches the same state through attributes.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::agent::{self, clip, Agent, AgentError, Shared};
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
use crate::snapshots::{SnapshotEvent, Snapshots};
use crate::suggestions::Suggestions;
use crate::{
    attachments, compaction, export, hooks, inputs, judge, memory, present, providers, session,
};

pub const OUTPUT_MAX: usize = 20000; // characters of a command's output sent to an interface; the whole is in the session
pub const TAIL_EVERY_S: f64 = 0.2; // how often a running command's output file is read for the interface
pub const WATCH_EVERY_S: f64 = 0.5; // how often the journal is looked at for what another Freehand process does
pub const IMAGES_MAX: usize = attachments::IMAGES_MAX;

/// Something the person has to know about before a turn can start; the message is for
/// them, *detail* (what a tool said) for a bug report.
#[derive(Debug, Clone)]
pub struct ControlError {
    pub message: String,
    pub detail: String,
}

impl ControlError {
    pub fn new(message: impl Into<String>) -> Self {
        ControlError {
            message: message.into(),
            detail: String::new(),
        }
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ControlError {}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub payload: Map<String, Value>,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self::code(status, message, "error")
    }

    pub fn code(status: u16, message: impl Into<String>, code: &str) -> Self {
        let mut payload = Map::new();
        payload.insert("error".into(), json!(message.into()));
        payload.insert("code".into(), json!(code));
        ApiError { status, payload }
    }

    pub fn extra(mut self, key: &str, value: Value) -> Self {
        self.payload.insert(key.into(), value);
        self
    }

    pub fn message(&self) -> String {
        py_str(self.payload.get("error"))
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

impl std::error::Error for ApiError {}

pub fn edit_event(data: &Map<String, Value>, you: bool) -> Map<String, Value> {
    if truthy(data.get("viewed")) {
        let viewed = data
            .get("viewed")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return obj(json!({
            "type": "context_edit", "viewed": true,
            "note": present::viewed_note(&viewed),
        }));
    }
    obj(json!({
        "type": "context_edit", "you": you,
        "note": present::edit_note(data),
        "tokens_before": data.get("tokens_before").cloned().unwrap_or(Value::Null),
        "tokens_after": data.get("tokens_after_est").cloned().unwrap_or(Value::Null),
    }))
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn py_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn py_float(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Copy the optional observability fields without changing the old wire shape.
/// A few old journals and providers do not have any of these keys.
fn copy_optional_fields(from: &Map<String, Value>, to: &mut Map<String, Value>, fields: &[&str]) {
    for field in fields {
        if let Some(value) = from.get(*field) {
            to.insert((*field).to_string(), value.clone());
        }
    }
}

/// Explicit optional SSE fields keep the wire schema visible to the contract checker.
fn copy_trace_wire_fields(from: &Map<String, Value>, event: &mut Map<String, Value>) {
    if let Some(value) = from.get("call_id") {
        event.insert("call_id".into(), value.clone());
    }
    if let Some(value) = from.get("tool_state") {
        event.insert("tool_state".into(), value.clone());
    }
    if let Some(value) = from.get("thought_id") {
        event.insert("thought_id".into(), value.clone());
    }
    if let Some(value) = from.get("thought_done") {
        event.insert("thought_done".into(), value.clone());
    }
    if let Some(value) = from.get("started_at_ms") {
        event.insert("started_at_ms".into(), value.clone());
    }
    if let Some(value) = from.get("ended_at_ms") {
        event.insert("ended_at_ms".into(), value.clone());
    }
    if let Some(value) = from.get("duration_ms") {
        event.insert("duration_ms".into(), value.clone());
    }
}

fn copy_optional_result_fields(
    entry: &mut Map<String, Value>,
    result: Option<&Map<String, Value>>,
    fields: &[&str],
) {
    if let Some(result) = result {
        copy_optional_fields(result, entry, fields);
    }
}

/// `tool_state` is authoritative when present. In particular, `unknown` is not
/// success: it means the old/partial protocol did not establish an outcome.
fn tool_ok(state: Option<&Value>, fallback: bool) -> bool {
    match state.and_then(Value::as_str) {
        Some("success") => true,
        Some("failed" | "cancelled" | "unknown") => false,
        Some(_) => false,
        None => fallback,
    }
}

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

const CONTEXT_SNAPSHOT_STALE_MS: i64 = 5 * 60 * 1000;

fn projected_context_snapshot(meta: &Map<String, Value>, cfg: &Map<String, Value>) -> Value {
    let now_ms = (now_s() * 1000.0).round() as i64;
    if let Some(snapshot) = meta.get("context_snapshot").and_then(Value::as_object) {
        let mut out = snapshot.clone();
        let stale = snapshot
            .get("sampled_at")
            .and_then(Value::as_i64)
            .map(|sampled_at| {
                sampled_at < 0
                    || sampled_at > now_ms.saturating_add(CONTEXT_SNAPSHOT_STALE_MS)
                    || now_ms.saturating_sub(sampled_at) > CONTEXT_SNAPSHOT_STALE_MS
            })
            .unwrap_or(true);
        out.insert("stale".into(), json!(stale));
        return Value::Object(out);
    }

    // Older sessions only stored a last-context counter. Treat it as an estimate,
    // not as a provider sample; zero is ambiguous in that legacy schema and stays unknown.
    let mut out = obj(json!({
        "source": "legacy_meta",
        "precision": "estimated",
        "stale": true,
        "window_source": "configuration",
        "window_precision": "declared"
    }));
    if let Some(tokens) = meta
        .get("last_context_tokens")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
    {
        out.insert("tokens".into(), json!(tokens));
    }
    if let Some(window) = cfg
        .get("context_window")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
    {
        out.insert("window".into(), json!(window));
    }
    out.insert("sampled_at".into(), Value::Null);
    Value::Object(out)
}

/// The session so far as the events an interface shows, from its journal. "at" is when
/// each happened, where the journal says: how long a turn took is read from it.
pub fn history(d: &Path) -> Vec<Map<String, Value>> {
    let mut out: Vec<Map<String, Value>> = Vec::new();
    history_each(d, &mut |entry| out.push(entry));
    out
}

pub(crate) fn history_each(d: &Path, emit: &mut dyn FnMut(Map<String, Value>)) {
    history_each_records(d, None, 0, 0, emit);
}

// The caption is a sum of completed monotonic turn durations, never wall-clock age.
pub(crate) fn session_elapsed(d: &Path) -> Option<Value> {
    let path = d.join("log").join("journal.jsonl");
    let file = std::fs::File::open(&path).ok()?;
    use std::io::BufRead;
    let mut relevant = Vec::new();
    let mut valid = true;
    for line in std::io::BufReader::new(file).split(b'\n') {
        match line {
            Ok(raw) if raw.iter().all(u8::is_ascii_whitespace) => {}
            Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
                Ok(event)
                    if matches!(
                        event.get("kind").and_then(Value::as_str),
                        Some("user" | "rewind" | "turn_summary")
                    ) =>
                {
                    relevant.push(event)
                }
                Ok(_) => {}
                Err(_) => valid = false,
            },
            Err(_) => {
                valid = false;
                break;
            }
        }
    }
    let timeline = export::timeline_events(relevant, &mut export::LazyKnown::new(d), 0);
    let mut turns = 0u64;
    let mut covered = 0u64;
    let mut sum = 0u64;
    let mut seen = std::collections::HashSet::new();
    let mut current_id: Option<String> = None;
    let mut matched = false;
    for entry in timeline {
        if entry.get("tool_source") == Some(&Value::Bool(true)) {
            continue;
        }
        match entry.get("kind").and_then(Value::as_str) {
            Some("user") if !truthy(entry.get("queued")) => {
                turns += 1;
                current_id = entry
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                matched = false;
            }
            Some("turn_summary") => {
                let Some(summary) = entry.get("turn_summary") else {
                    continue;
                };
                let Some(id) = summary
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                let Some(ms) = summary.get("duration_ms").and_then(Value::as_u64) else {
                    continue;
                };
                if current_id.as_deref() == Some(id) && !matched && seen.insert(id.to_string()) {
                    covered += 1;
                    sum = sum.saturating_add(ms);
                    matched = true;
                }
            }
            _ => {}
        }
    }
    // Malformed or torn JSONL records can hide turns, so a sum cannot be
    // advertised as complete merely because the surviving counts match.
    (covered > 0).then(|| json!({"duration_ms": sum, "complete": covered == turns && valid}))
}

/// `history_each` over one page of journal records (upstream 3a712af): `first`
/// is the turn number the page starts at and `image_offset` how many stored
/// images earlier messages already claimed. With no records, the whole journal.
fn history_each_records(
    d: &Path,
    records: Option<Vec<Value>>,
    first: i64,
    image_offset: i64,
    emit: &mut dyn FnMut(Map<String, Value>),
) {
    // One entry is held back: an interrupt marks the previous assistant
    // entry "cut", so it cannot be emitted before the next entry is known.
    let mut pending: Option<Map<String, Value>> = None;
    macro_rules! push {
        ($entry:expr) => {
            if let Some(prev) = pending.replace($entry) {
                emit(prev);
            }
        };
    }
    let mut asked = first;
    let mut current_turn_id: Option<String> = None;
    // the images sent with each message, stored in order: matched to the messages by when
    // they were sent (a rewound message keeps its images in the folder, so counting the
    // messages shown would go wrong after a rewind)
    let stored = export::stored_images(d);
    let mut pictures: Vec<(Value, Vec<String>)> = Vec::new();
    // One journal parse serves the image pairing and the timeline; with no
    // stored images every message's pictures are empty either way. The
    // known-calls index loads lazily, only for an old-format cut.
    let mut known = export::LazyKnown::new(d);
    let events = records.unwrap_or_else(|| export::journal(d));
    // Older export projections may not yet copy every optional reasoning field.
    // Keep the raw metadata by thought id so history remains lossless when it is present.
    let reasoning_metadata: HashMap<String, Map<String, Value>> = events
        .iter()
        .filter_map(|event| {
            let event = event.as_object()?;
            if event.get("kind").and_then(Value::as_str) != Some("reasoning") {
                return None;
            }
            let thought_id = event.get("thought_id").and_then(Value::as_str)?.to_string();
            let mut fields = Map::new();
            copy_optional_fields(
                event,
                &mut fields,
                &["thought_id", "started_at_ms", "ended_at_ms", "thought_done"],
            );
            Some((thought_id, fields))
        })
        .collect();
    if !stored.is_empty() {
        let mut stored = stored.iter().skip(image_offset.max(0) as usize);
        for ev in &events {
            let Some(ev) = ev.as_object() else { continue };
            if ev.get("kind").and_then(Value::as_str) == Some("user")
                && py_int(ev.get("images")) != 0
            {
                let names: Vec<String> = (0..py_int(ev.get("images")))
                    .filter_map(|_| stored.next())
                    .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .collect();
                pictures.push((ev.get("ts").cloned().unwrap_or(Value::Null), names));
            }
        }
    }
    // Consuming iteration: timeline entries drop as they are transformed,
    // instead of staying resident beside the growing reply buffer.
    for e in export::timeline_events(events, &mut known, first) {
        let Some(e) = e.as_object() else { continue };
        let kind = e.get("kind").and_then(Value::as_str).unwrap_or_default();
        let get = |key: &str| e.get(key).cloned().unwrap_or(Value::Null);
        // Tool names share the timeline kind namespace. Export marks collisions
        // so that even names such as user or rewind reach the tool branch.
        match if e.get("tool_source") == Some(&Value::Bool(true)) {
            "__marked_tool"
        } else {
            kind
        } {
            "user" => {
                let queued = truthy(e.get("queued"));
                let mut entry = obj(json!({
                    "type": "user", "text": get("text"), "queued": queued,
                    "images": e.get("images").cloned().unwrap_or(json!(0)),
                    "at": get("ts"),
                    "pictures": pictures.iter()
                        .find(|(ts, _)| *ts == get("ts"))
                        .map(|(_, names)| json!(names))
                        .unwrap_or_else(|| json!([])),
                }));
                if !queued {
                    current_turn_id = e.get("turn_id").and_then(Value::as_str).map(str::to_string);
                    copy_optional_fields(e, &mut entry, &["turn_id"]);
                    entry.insert("n".into(), json!(asked)); // which of the person's messages this is: what a rewind names
                    asked += 1;
                }
                push!(entry);
            }
            "plan" => {
                let mut entry = e.clone();
                entry.shift_remove("kind");
                entry.insert("type".into(), json!("plan"));
                push!(entry);
            }
            "judge_decision" => {
                let mut entry = e.clone();
                entry.shift_remove("kind");
                entry.insert("type".into(), json!("judge_decision"));
                push!(entry);
            }
            "turn_summary" => {
                // Attach only fields to an existing event: older clients must not
                // see a synthetic terminal status as a failed extra turn.
                if let (Some(previous), Some(summary)) = (
                    pending.as_mut(),
                    e.get("turn_summary").filter(|v| v.is_object()),
                ) {
                    if summary.get("turn_id").and_then(Value::as_str) == current_turn_id.as_deref()
                        && current_turn_id.is_some()
                    {
                        previous.insert("turn_summary".into(), summary.clone());
                    }
                }
            }
            "shared" => push!(obj(json!({
                "type": "shared",
                "text": clip(e.get("text").and_then(Value::as_str).unwrap_or_default(), OUTPUT_MAX),
            }))),
            "assistant" => push!(obj(json!({
                "type": "assistant", "text": get("text"), "at": get("ts"),
            }))),
            "reasoning" => {
                let mut entry = obj(json!({
                    "type": "thought", "text": get("text"), "at": get("ts"),
                }));
                copy_optional_fields(
                    e,
                    &mut entry,
                    &["thought_id", "started_at_ms", "ended_at_ms", "thought_done"],
                );
                if let Some(thought_id) = entry.get("thought_id").and_then(Value::as_str) {
                    if let Some(raw) = reasoning_metadata.get(thought_id) {
                        copy_optional_fields(
                            raw,
                            &mut entry,
                            &["thought_id", "started_at_ms", "ended_at_ms", "thought_done"],
                        );
                    }
                }
                push!(entry);
            }
            "finish" => push!(obj(json!({
                "type": "finish", "summary": get("summary"), "at": get("ts"),
            }))),
            "edit" => {
                let mut data = Map::new();
                for key in [
                    "tokens_before",
                    "tokens_after_est",
                    "before",
                    "after",
                    "viewed",
                    "images_before",
                    "images_after",
                ] {
                    data.insert(key.into(), get(key));
                }
                push!(edit_event(&data, truthy(e.get("you"))));
            }
            "compaction" | "compaction_failed" => push!(obj(json!({
                "type": "compaction", "note": present::compaction_note(e),
            }))),
            "interrupt" => {
                if let Some(last) = pending.as_mut() {
                    if last.get("type").and_then(Value::as_str) == Some("assistant") {
                        last.insert("cut".into(), json!(true)); // what the model was writing when it was stopped
                    }
                }
                push!(obj(json!({"type": "interrupt", "at": get("ts")})));
            }
            "refusal" => push!(obj(json!({
                "type": "turn_end", "status": "stopped_refusal", "summary": "",
            }))),
            "turn_end" => {
                // A refusal journals both "refusal" (shown as an empty-summary
                // turn_end for old sessions) and the turn_end with the summary;
                // keep only the one that says why.
                let refusal_placeholder = pending.as_ref().is_some_and(|prev| {
                    prev.get("type").and_then(Value::as_str) == Some("turn_end")
                        && prev.get("status").and_then(Value::as_str) == Some("stopped_refusal")
                        && prev.get("summary").and_then(Value::as_str) == Some("")
                });
                if refusal_placeholder
                    && e.get("status").and_then(Value::as_str) == Some("stopped_refusal")
                {
                    pending = None;
                }
                push!(obj(json!({
                    "type": "turn_end", "status": get("status"),
                    "summary": get("summary"), "at": get("ts"),
                })));
            }
            "changes" => push!(obj(json!({
                "type": "changes", "files": get("files"),
                "commit": get("commit"), "to": get("to"),
            }))),
            _ if e.contains_key("args") && e.contains_key("result") => {
                let result = e.get("result").and_then(Value::as_object);
                let args = e
                    .get("args")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let args = if args.contains_key("_truncated") {
                    obj(json!({"command": args.get("_truncated").cloned().unwrap_or(Value::Null)}))
                } else {
                    args
                };
                let result_map = result.filter(|r| !r.is_empty());
                // New trace exports put the terminal payload on the folded tool entry,
                // not only in the legacy nested result.  A terminal state is authoritative
                // even when the execution result itself is null (notably cancellation).
                let terminal = e.get("ended_at_ms").is_some()
                    || e.get("tool_state")
                        .and_then(Value::as_str)
                        .is_some_and(|state| matches!(state, "success" | "failed" | "cancelled"));
                let trace_output = e.get("output").filter(|output| !output.is_null());
                let output = trace_output
                    .or_else(|| result_map.and_then(|result| result.get("output")))
                    .filter(|output| !output.is_null());
                let mut entry = obj(json!({
                    "type": "tool", "name": kind, "args": args,
                    "done": result_map.is_some() || terminal,
                    "ok": tool_ok(e.get("tool_state"), result_map.is_some()
                        || (kind == "bash" && e.get("call_id").is_none())), "status": "",
                    "at": result_map.map(|r| r.get("ts").cloned().unwrap_or(Value::Null))
                        .unwrap_or_else(|| e.get("ended_at_ms").cloned().unwrap_or(Value::Null)),
                }));
                copy_optional_result_fields(
                    &mut entry,
                    result_map,
                    &[
                        "call_id",
                        "tool_state",
                        "started_at_ms",
                        "ended_at_ms",
                        "duration_ms",
                    ],
                );
                copy_optional_fields(
                    e,
                    &mut entry,
                    &[
                        "call_id",
                        "tool_state",
                        "started_at_ms",
                        "ended_at_ms",
                        "duration_ms",
                    ],
                );
                if let Some(output) = output {
                    if trace_output.is_some() || !matches!(kind, "apply_patch" | "view_image") {
                        let text = py_str(Some(output));
                        let text = if kind == "bash" && trace_output.is_some() {
                            bash_parts(&text).0
                        } else {
                            text
                        };
                        entry.insert("output".into(), json!(clip(&text, OUTPUT_MAX)));
                    }
                }
                if result_map.is_none() && terminal {
                    entry.insert("done".into(), json!(true));
                    entry.insert("ok".into(), json!(tool_ok(e.get("tool_state"), false)));
                    if let Some(state) = e.get("tool_state").and_then(Value::as_str) {
                        entry.insert("status".into(), json!(state));
                    }
                }
                if kind == "bash" {
                    if let Some(result) = result_map {
                        let took = format!("{:.1}s", py_float(result.get("duration_s")));
                        let ok = result.get("exit_code").is_some_and(|code| {
                            code.as_i64() == Some(0) || code.as_str() == Some("0")
                        }) && !truthy(result.get("killed"));
                        // Bounded read, on demand: prefetching outputs in
                        // parallel batches measured slower on this CPU
                        // quota and raised the peak by ~22 MB, so each
                        // output is read where it is consumed.
                        let command = e
                            .get("args")
                            .and_then(Value::as_object)
                            .and_then(|a| a.get("command"))
                            .and_then(Value::as_str);
                        let path = export::py_str_always(result.get("output"), "None");
                        let file_output =
                            agent::bash_output_clipped_at(&path, command, 65_536, OUTPUT_MAX);
                        // The terminal trace contains the provider-visible result;
                        // use it when the archived output cannot be read.
                        let output = if file_output.is_empty() {
                            trace_output
                                .and_then(Value::as_str)
                                .map(|text| bash_parts(text).0)
                                .unwrap_or(file_output)
                        } else {
                            file_output
                        };
                        if output.is_empty()
                            && trace_output.is_none()
                            && matches!(
                                e.get("tool_state").and_then(Value::as_str),
                                Some("cancelled" | "unknown")
                            )
                        {
                            entry.insert("output".into(), Value::Null);
                        } else {
                            entry.insert("output".into(), json!(clip(&output, OUTPUT_MAX)));
                        }
                        let ok = tool_ok(entry.get("tool_state"), ok);
                        entry.insert("ok".into(), json!(ok));
                        entry.insert(
                            "status".into(),
                            json!(if truthy(result.get("killed")) {
                                format!("killed after {took}")
                            } else if ok {
                                took
                            } else {
                                format!("exit {} · {took}", py_str(result.get("exit_code")))
                            }),
                        );
                    }
                } else if kind == "spawn_subagent" {
                    if let Some(result) = result_map {
                        if trace_output.is_none() {
                            if let Some(output) =
                                result.get("output").filter(|value| !value.is_null())
                            {
                                entry.insert(
                                    "output".into(),
                                    json!(clip(&py_str(Some(output)), OUTPUT_MAX)),
                                );
                            }
                        }
                        entry.insert(
                            "status".into(),
                            json!(format!("{:.1}s", py_float(result.get("duration_s")))),
                        );
                        entry.insert("ok".into(), json!(tool_ok(entry.get("tool_state"), true)));
                    } else if e.get("ended_at_ms").is_none() {
                        entry.insert("ok".into(), json!(false));
                        entry.insert(
                            "status".into(),
                            json!(if truthy(e.get("stopped")) {
                                "stopped"
                            } else {
                                "no result"
                            }),
                        );
                    }
                } else if result_map.is_none() && e.get("ended_at_ms").is_none() {
                    entry.insert("ok".into(), json!(false));
                    entry.insert(
                        "status".into(),
                        json!(if truthy(e.get("stopped")) {
                            "stopped"
                        } else {
                            "no result"
                        }),
                    );
                }
                if terminal {
                    if let Some(state) = e.get("tool_state").and_then(Value::as_str) {
                        entry.insert("status".into(), json!(state));
                    }
                    entry.insert(
                        "ok".into(),
                        json!(tool_ok(
                            e.get("tool_state"),
                            entry.get("ok").and_then(Value::as_bool).unwrap_or(false)
                        )),
                    );
                }
                if result_map.is_some() && kind != "bash" && kind != "spawn_subagent" {
                    if !matches!(kind, "apply_patch" | "view_image")
                        && entry.get("output").is_none()
                    {
                        if let Some(output) = result_map.and_then(|r| r.get("output")) {
                            entry.insert(
                                "output".into(),
                                json!(clip(&py_str(Some(output)), OUTPUT_MAX)),
                            );
                        }
                    }
                    let fallback_ok = !result_map
                        .and_then(|r| r.get("output"))
                        .map(|value| py_str(Some(value)))
                        .unwrap_or_default()
                        .starts_with(&format!("unknown tool {}", kind));
                    entry.insert(
                        "ok".into(),
                        json!(tool_ok(entry.get("tool_state"), fallback_ok)),
                    );
                }
                push!(entry);
            }
            _ => {}
        }
    }
    if let Some(prev) = pending.take() {
        emit(prev);
    }
}

#[derive(Clone)]
struct TurnStart {
    offset: u64,
    line: i64,
    images: i64,
    preview: String,
    at: Value,
}

impl TurnStart {
    fn at(offset: u64, line: i64, images: i64) -> Self {
        TurnStart {
            offset,
            line,
            images,
            preview: String::new(),
            at: json!(0),
        }
    }
}

/// (device, inode, size, mtime nanos): whether the journal is the file the
/// index last read, and whether it only grew since.
type JournalStamp = (u64, u64, u64, i128);

fn journal_stamp(meta: &std::fs::Metadata) -> JournalStamp {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0, 0);
    (dev, ino, meta.len(), mtime)
}

struct HistoryIndexState {
    stamp: Option<JournalStamp>,
    turns: Vec<TurnStart>,
    tail: VecDeque<(u64, Value)>,
    lines: i64,
    images: i64,
}

/// Keep turn boundaries and a small parsed tail, never the (much larger)
/// command outputs (upstream 3a712af). Journal writes append, even a rewind.
/// Image files from withdrawn messages still occupy their original slots.
/// Older pages end at the next visible question, so a queued message and its
/// work always travel together.
pub struct HistoryIndex {
    state: Mutex<HistoryIndexState>,
}

impl Default for HistoryIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl HistoryIndex {
    pub const LINES: i64 = 420;
    pub const BYTES: u64 = 512 * 1024;
    pub const TURNS: usize = 32;

    pub fn new() -> Self {
        HistoryIndex {
            state: Mutex::new(HistoryIndexState {
                stamp: None,
                turns: Vec::new(),
                tail: VecDeque::new(),
                lines: 0,
                images: 0,
            }),
        }
    }

    /// Read whatever was appended since the last look (the whole journal the
    /// first time, or after it was replaced or shrank).
    fn extend(state: &mut HistoryIndexState, stream: &mut std::fs::File, stamp: JournalStamp) {
        use std::io::{BufRead, BufReader, Seek, SeekFrom};
        let mut start = 0u64;
        if let Some(prev) = state.stamp {
            if prev.0 == stamp.0 && prev.1 == stamp.1 {
                if prev.2 == stamp.2 && prev.3 == stamp.3 {
                    return;
                }
                if prev.2 < stamp.2 {
                    start = prev.2;
                }
            }
        }
        if start == 0 {
            state.turns.clear();
            state.tail.clear();
            state.lines = 0;
            state.images = 0;
        }
        state.stamp = None;
        if stream.seek(SeekFrom::Start(start)).is_err() {
            return;
        }
        let mut reader = BufReader::new(stream);
        let mut offset = start;
        let mut complete = true;
        while offset < stamp.2 {
            let mut raw = Vec::new();
            let read = {
                let mut limited = std::io::Read::take(&mut reader, stamp.2 - offset);
                limited.read_until(b'\n', &mut raw)
            };
            match read {
                Ok(0) | Err(_) => return,
                Ok(n) => offset += n as u64,
            }
            if !raw.ends_with(b"\n") {
                // A writer can still be finishing a record. Never cache that boundary.
                complete = false;
            }
            let Ok(ev) = serde_json::from_slice::<Value>(&raw) else {
                continue;
            };
            match ev.get("kind").and_then(Value::as_str) {
                Some("user") => {
                    if !truthy(ev.get("queued")) && !truthy(ev.get("context_only")) {
                        let text = match ev.get("text") {
                            None => String::new(),
                            Some(v) => export::py_str_always(Some(v), ""),
                        };
                        state.turns.push(TurnStart {
                            offset: offset - raw.len() as u64,
                            line: state.lines,
                            images: state.images,
                            preview: export::user_text(&text).chars().take(240).collect(),
                            at: ev
                                .get("ts")
                                .filter(|ts| truthy(Some(ts)))
                                .cloned()
                                .unwrap_or_else(|| json!(0)),
                        });
                    }
                    state.images += py_int(ev.get("images"));
                }
                Some("rewind") => {
                    let keep = py_int(ev.get("users")).max(0) as usize;
                    state.turns.truncate(keep);
                }
                _ => {}
            }
            state.lines += 1;
            state.tail.push_back((offset - raw.len() as u64, ev));
            while state.tail.len() as i64 > Self::LINES {
                state.tail.pop_front();
            }
            while state
                .tail
                .front()
                .is_some_and(|(pos, _)| offset - pos > Self::BYTES)
            {
                state.tail.pop_front();
            }
        }
        if complete {
            state.stamp = Some(stamp);
        }
    }

    /// One page of history: the newest turns, or the page ending where the
    /// `before` cursor (`"{turn}:{offset}"`) points. None when the cursor no
    /// longer names a turn (it was rewound, not merely followed by more).
    /// `sent_only` returns just the person's messages in the page, queued
    /// ones included, for the composer's input history.
    pub fn page(&self, d: &Path, before: &str, sent_only: bool) -> Option<Map<String, Value>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut stream = match std::fs::File::open(d.join("log").join("journal.jsonl")) {
            Ok(stream) => stream,
            Err(_) => {
                return if before.is_empty() {
                    Some(obj(json!({"history": [], "older": Value::Null})))
                } else {
                    None
                };
            }
        };
        let (records, first, start_images, previews, older) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let stamp = journal_stamp(&stream.metadata().ok()?);
            Self::extend(&mut state, &mut stream, stamp);
            let mut end = state.turns.len();
            let mut stop = TurnStart::at(stamp.2, state.lines, state.images);
            if !before.is_empty() {
                end = before.split(':').next()?.parse().ok()?;
                if end == 0
                    || end >= state.turns.len()
                    || before != format!("{end}:{}", state.turns[end].offset)
                {
                    return None;
                }
                stop = state.turns[end].clone();
            }
            let mut first = end.saturating_sub(1);
            while first > end.saturating_sub(Self::TURNS) {
                let prev = &state.turns[first - 1];
                if stop.line - prev.line > Self::LINES || stop.offset - prev.offset > Self::BYTES {
                    break;
                }
                first -= 1;
            }
            let start = if first > 0 {
                state.turns[first].clone()
            } else {
                TurnStart::at(0, 0, 0)
            };
            let previews: Vec<Value> = if before.is_empty() {
                state.turns[..first]
                    .iter()
                    .map(|turn| json!({"text": turn.preview, "at": turn.at}))
                    .collect()
            } else {
                Vec::new()
            };
            let records: Vec<Value> = if state
                .tail
                .front()
                .is_some_and(|(pos, _)| start.offset >= *pos)
            {
                state
                    .tail
                    .iter()
                    .filter(|(pos, _)| start.offset <= *pos && *pos < stop.offset)
                    .map(|(_, ev)| ev.clone())
                    .collect()
            } else {
                let mut raw = vec![0u8; (stop.offset - start.offset) as usize];
                if stream.seek(SeekFrom::Start(start.offset)).is_err()
                    || stream.read_exact(&mut raw).is_err()
                {
                    return None;
                }
                raw.split(|b| *b == b'\n')
                    .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
                    .collect()
            };
            let older = if first > 0 {
                json!(format!("{first}:{}", start.offset))
            } else {
                Value::Null
            };
            (records, first, start.images, previews, older)
        };
        if sent_only {
            // The composer needs full messages, including queued ones, but not the work between them.
            let inputs: Vec<Value> = records
                .into_iter()
                .filter(|ev| {
                    matches!(
                        ev.get("kind").and_then(Value::as_str),
                        Some("user") | Some("rewind")
                    )
                })
                .collect();
            let mut known = export::LazyKnown::new(d);
            let sent: Vec<Value> = export::timeline_events(inputs, &mut known, first as i64)
                .into_iter()
                .filter(|e| e.get("kind").and_then(Value::as_str) == Some("user"))
                .map(|e| e.get("text").cloned().unwrap_or(Value::Null))
                .collect();
            return Some(obj(json!({"sent": sent, "older": older})));
        }
        let mut shown: Vec<Map<String, Value>> = Vec::new();
        history_each_records(d, Some(records), first as i64, start_images, &mut |entry| {
            shown.push(entry)
        });
        Some(obj(json!({
            "history": shown,
            "previews": previews,
            "older": older,
        })))
    }
}

/// What a turn is at after *event*: thinking, writing, running a command (its first line)
/// or another tool, retrying, compacting; None once it ended. Events that say nothing new
/// keep *was*.
pub fn doing(
    event: &Map<String, Value>,
    was: Option<&Map<String, Value>>,
) -> Option<Map<String, Value>> {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let label: Vec<(String, Value)> = match was.and_then(|w| w.get("label")) {
        Some(label) if truthy(Some(label)) => vec![("label".into(), label.clone())],
        _ => Vec::new(),
    };
    let make = |kind: &str, extra: Vec<(String, Value)>| {
        let mut map = Map::new();
        map.insert("kind".into(), json!(kind));
        for (k, v) in extra.into_iter().chain(label.iter().cloned()) {
            map.insert(k, v);
        }
        Some(map)
    };
    match kind {
        "model_call" | "reasoning" | "tool_end" | "retry_end" => {
            if kind == "reasoning"
                && was.is_some_and(|w| w.get("kind").and_then(Value::as_str) == Some("thinking"))
            {
                was.cloned()
            } else {
                make("thinking", Vec::new())
            }
        }
        "text" => {
            if was.is_some_and(|w| w.get("kind").and_then(Value::as_str) == Some("writing")) {
                was.cloned()
            } else {
                make("writing", Vec::new())
            }
        }
        "tool_start" => {
            let args = event.get("args").and_then(Value::as_object);
            let description = args
                .and_then(|a| a.get("description"))
                .and_then(Value::as_str)
                .map(|d| {
                    d.split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(120)
                        .collect::<String>()
                })
                .unwrap_or_default();
            let line = if !description.is_empty() {
                description.clone()
            } else {
                args.and_then(|a| a.get("command"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or_default()
                    .to_string()
            };
            let mut map = Map::new();
            if event.get("name").and_then(Value::as_str) == Some("bash") {
                map.insert("kind".into(), json!("command"));
                map.insert(
                    "text".into(),
                    json!(line.chars().take(160).collect::<String>()),
                );
            } else {
                map.insert("kind".into(), json!("tool"));
                map.insert(
                    "text".into(),
                    json!(event
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()),
                );
            }
            if !description.is_empty() {
                map.insert("label".into(), json!(description));
            } else {
                for (k, v) in label {
                    map.insert(k, v);
                }
            }
            if let Some(call_id) = event.get("call_id") {
                map.insert("call_id".into(), call_id.clone());
            }
            Some(map)
        }
        "retry" => make("retrying", Vec::new()),
        "compaction_start" => make("compacting", Vec::new()),
        "turn_end" | "idle" | "interrupt" => None,
        _ => was.cloned(),
    }
}

/// ui.bash_parts: a bash result as (output, succeeded, status such as "2.0s").
fn bash_parts(result: &str) -> (String, bool, String) {
    let (body, tail) = match result.rsplit_once('\n') {
        Some((body, tail)) if tail.starts_with('[') => (body.to_string(), tail.to_string()),
        None if result.starts_with('[') && result.ends_with(']') => {
            (String::new(), result.to_string())
        }
        _ => (result.to_string(), String::new()),
    };
    let ok = tail.starts_with("[exit 0");
    let parts: Vec<&str> = if tail.is_empty() {
        vec!["not run"]
    } else {
        tail.trim_matches(['[', ']']).split(", ").collect()
    };
    let status = if ok && parts.len() > 1 {
        parts[1..].join(" · ")
    } else {
        parts.join(" · ")
    };
    (body, ok, status)
}

/// ui.said_item: what the model had written of a reply when it was stopped, as an item of
/// its transcript in *provider*'s format.
fn said_item(provider: &str, text: &str) -> Option<Value> {
    match provider {
        providers::RESPONSES => Some(json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}],
        })),
        providers::CHAT => Some(json!({"role": "assistant", "content": text})),
        providers::ANTHROPIC => Some(json!({
            "role": "assistant", "content": [{"type": "text", "text": text}],
        })),
        _ => None,
    }
}

type Listener = Box<dyn Fn(&Map<String, Value>) + Send + Sync>;

/// Images as (name, bytes), as control.py passes them around.
pub type Images = Vec<(String, Vec<u8>)>;

/// The Web lifecycle fence around a turn and a model handoff (P2):
/// `Running` while a turn runs, `ApplyingPending` while the finisher
/// applies queued configuration at the boundary (still busy, so a send
/// queues and a configure lands in the next boundary's pending), and
/// `RecoveryRequired` after a switch whose HEAD committed but whose
/// mirrors did not refresh (sends refuse until a recovery switch).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lifecycle {
    Idle,
    Running,
    ApplyingPending,
    RecoveryRequired,
}

impl Lifecycle {
    fn as_str(self) -> &'static str {
        match self {
            Lifecycle::Idle => "idle",
            Lifecycle::Running => "running",
            Lifecycle::ApplyingPending => "applying-pending",
            Lifecycle::RecoveryRequired => "recovery-required",
        }
    }

    fn busy(self) -> bool {
        matches!(self, Lifecycle::Running | Lifecycle::ApplyingPending)
    }
}

/// What a configure call did to the model handoff, for the interface:
/// `handoff` is `{status: "applied"|"pending"|"recovery-required"|
/// "refused", applied_model, pending_model, problem: null|{message},
/// protocol_only?, omissions?, ...}` — the same shape `state_map`
/// carries under `"handoff"` (with `"lifecycle"` beside it).
#[derive(Debug, Clone)]
pub struct ConfigureOutcome {
    pub handoff: Value,
}

/// One boundary apply's outcome: the problem to report (if any) and
/// whether a committed switch now needs recovery.
#[derive(Default)]
struct ApplyResult {
    problem: Option<String>,
    recovery: bool,
}

struct State {
    busy: bool,
    lifecycle: Lifecycle,
    /// The last handoff outcome shape (see ConfigureOutcome); Null until
    /// the first configure/apply, when state_map synthesizes one.
    handoff: Value,
    stopping: bool,
    closed: bool,
    fresh: bool,
    mcp_names: Option<Vec<String>>,
    mcp_refresh: Option<String>,
    queued: Vec<String>,
    waiting: Vec<Map<String, Value>>,
    deferred: Vec<(String, Images)>,
    pending: Map<String, Value>,
    tail: Option<Arc<AtomicBool>>,
    last_snap: Option<SnapshotEvent>,
    retry: Option<Map<String, Value>>,
    doing: Option<Map<String, Value>>,
    phase_since: Option<f64>,
    last_progress_at: Option<f64>,
    progress_source: Option<String>,
    active_tools: HashMap<String, Map<String, Value>>,
    jobs: Vec<Map<String, Value>>,
    jobs_revision: u64,
    last_turn_result: Option<Map<String, Value>>,
    /// Live tool output keyed by call_id, retained until tool_end so a cancelled
    /// end event can carry the output already shown to the interface.
    tool_output: HashMap<String, String>,
    /// Current attempt's thought text and metadata, captured with the SSE seq.
    /// Whitespace-only entries let a reconnect retain an unfinished prefix.
    thought_traces: Vec<Map<String, Value>>,
    pending_turn_summary: Option<Value>,
    // Offset and message number of a live user echo awaiting its journal ID.
    pending_turn_identity: Option<(u64, i64)>,
    transport_notice: Option<Map<String, Value>>,
    plan: Map<String, Value>,
    seq: i64,
    /// Event envelope: the last model-call turn seen, stamped onto events
    /// that carry no turn of their own (text/tool/turn_end/...).
    last_turn: Option<i64>,
    buffer: VecDeque<Map<String, Value>>,
    titling: bool,
    asked_at: f64,
    said: String,
    said_at: i64,
    /// Journal offset before the current model call (upstream 4eab151).
    reply_start: u64,
    elsewhere: bool,
    elsewhere_since: Option<f64>,
    journal_size: u64,
    suggestion_turn: Option<String>,
    interrupted_event: Option<Map<String, Value>>,
    shell_proc: Option<Vec<inputs::ShellProcess>>,
    shell_cancel: Option<Arc<AtomicBool>>,
}

fn load_jobs(session_dir: &Path) -> Vec<Map<String, Value>> {
    let path = session_dir.join(".state").join("jobs.json");
    let Ok(text) = crate::osutil::read_text(&path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(items) = value.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let stored_revision = value.get("revision").and_then(Value::as_u64).unwrap_or(0);
    let mut changed = false;
    let session_id = session_dir
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let mut recovered = items
        .iter()
        .filter_map(|item| item.as_object().cloned())
        .map(|mut job| {
            const PUBLIC_JOB_KEYS: &[&str] = &[
                "job_id",
                "session_id",
                "kind",
                "label",
                "state",
                "started_at",
                "ended_at",
                "stop_capability",
                "revision",
            ];
            let before = job.len();
            job.retain(|key, _| PUBLIC_JOB_KEYS.contains(&key.as_str()));
            changed |= job.len() != before;
            if !job.contains_key("session_id") {
                job.insert("session_id".into(), json!(session_id));
                changed = true;
            }
            if !job.contains_key("kind") {
                job.insert("kind".into(), json!("controlled_command"));
                changed = true;
            }
            if !job.contains_key("label") {
                job.insert("label".into(), json!("Background job"));
                changed = true;
            }
            if !job.contains_key("started_at") {
                job.insert("started_at".into(), json!(now_s()));
                changed = true;
            }
            if !job.contains_key("stop_capability") {
                job.insert("stop_capability".into(), json!(false));
                changed = true;
            }
            if matches!(
                job.get("state").and_then(Value::as_str),
                Some("queued" | "running" | "stopping")
            ) {
                job.insert("state".into(), json!("unknown"));
                job.insert("stop_capability".into(), json!(false));
                job.insert("ended_at".into(), json!(now_s()));
                changed = true;
            }
            job
        })
        .collect::<Vec<_>>();
    if changed {
        let revision = stored_revision.saturating_add(1).max(1);
        for job in &mut recovered {
            job.insert("revision".into(), json!(revision));
        }
        save_jobs(session_dir, revision, &recovered);
    }
    recovered
}

fn jobs_revision(session_dir: &Path) -> u64 {
    crate::osutil::read_text(&session_dir.join(".state").join("jobs.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("revision").and_then(Value::as_u64))
        .unwrap_or(0)
}

fn save_jobs(session_dir: &Path, revision: u64, jobs: &[Map<String, Value>]) {
    let _ = session::_atomic_write_json(
        &session_dir.join(".state").join("jobs.json"),
        &json!({"revision": revision, "items": jobs}),
    );
}

fn command_may_detach_process(command: &str) -> bool {
    command
        .split(|character: char| {
            character.is_whitespace()
                || matches!(character, ';' | '&' | '|' | '(' | ')' | '<' | '>')
        })
        .any(|word| matches!(word.trim_matches(['\'', '"']), "nohup" | "setsid"))
}

fn progress_source(event: &Map<String, Value>) -> Option<&'static str> {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "model_call" => Some("model_call"),
        "text"
            if event
                .get("delta")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()) =>
        {
            Some("text_delta")
        }
        "reasoning"
            if event
                .get("delta")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()) =>
        {
            Some("reasoning_delta")
        }
        "tool_start" => Some("tool_start"),
        "tool_output"
            if event
                .get("delta")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()) =>
        {
            Some("tool_output")
        }
        "tool_end" => Some("tool_end"),
        "retry" => Some("retry"),
        "compaction_start" | "compaction" => Some("compaction"),
        "turn_end" => Some("turn_end"),
        _ => None,
    }
}

fn update_activity(state: &mut State, event: &Map<String, Value>, at: f64) {
    let previous_phase = state
        .doing
        .as_ref()
        .and_then(|doing| doing.get("kind"))
        .and_then(Value::as_str)
        .map(str::to_string);
    state.doing = doing(event, state.doing.as_ref());
    let phase = state
        .doing
        .as_ref()
        .and_then(|doing| doing.get("kind"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if phase != previous_phase {
        state.phase_since = Some(at);
    }
    if let Some(source) = progress_source(event) {
        state.last_progress_at = Some(at);
        state.progress_source = Some(source.to_string());
    }
    match event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "tool_start" => {
            if let Some(id) = event
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let mut tool = obj(json!({"call_id":id, "name":event.get("name"),
                    "started_at":event.get("started_at_ms").and_then(Value::as_f64).map(|ms| ms / 1000.0)}));
                if tool.get("started_at") == Some(&Value::Null) {
                    tool.shift_remove("started_at");
                }
                state.active_tools.insert(id.to_string(), tool);
            }
        }
        "tool_end" => {
            if let Some(id) = event.get("call_id").and_then(Value::as_str) {
                state.active_tools.remove(id);
            }
        }
        "turn_end" | "idle" => state.active_tools.clear(),
        _ => {}
    }
    if event.get("type").and_then(Value::as_str) == Some("turn_end") {
        state.last_turn_result = Some(obj(json!({
            "turn_id":event.get("turn").filter(|turn| !turn.is_null()).cloned()
                .or_else(|| state.last_turn.map(|turn| json!(turn))).unwrap_or(Value::Null),
            "status":event.get("status").cloned().unwrap_or(Value::Null),
            "ended_at":at,
        })));
    }
}

impl State {
    /// The one place lifecycle and its derived `busy` move together, so
    /// existing busy readers keep their meaning (Running/ApplyingPending).
    fn set_lifecycle(&mut self, lifecycle: Lifecycle) {
        self.lifecycle = lifecycle;
        self.busy = lifecycle.busy();
    }

    fn pending_model(&self) -> Option<String> {
        self.pending
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
    }
}

struct OpeningSnapshot {
    said: String,
    seq: i64,
    thoughts: Vec<Map<String, Value>>,
    pending_user: Option<Map<String, Value>>,
    plan: Map<String, Value>,
}

struct Inner {
    dir: PathBuf,
    cwd: PathBuf,
    agent: Mutex<Agent>,
    shared: Arc<Shared>,
    snaps: Snapshots,
    listeners: Mutex<Vec<(u64, Arc<Listener>)>>,
    dispatch: Mutex<DispatchState>,
    self_weak: Mutex<Option<Weak<Inner>>>,
    next_listener: Mutex<u64>,
    state: Mutex<State>,
    suggestions: Suggestions,
    runtime: tokio::runtime::Runtime,
    history_index: HistoryIndex,
    /// The turn/finisher thread, whoever spawned it (a send, or an idle
    /// configure whose reservation collected queued work to drain).
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

type Subscription = (
    u64,
    Option<Vec<Map<String, Value>>>,
    i64,
    Map<String, Value>,
);

struct QueuedDispatch {
    event: Map<String, Value>,
    listeners: Vec<Arc<Listener>>,
}

struct DispatchState {
    queue: VecDeque<QueuedDispatch>,
    running: bool,
}

pub struct Controller {
    inner: Arc<Inner>,
}

impl Inner {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, event: Map<String, Value>) {
        self.emit_with_plan_authority(event, false);
    }

    fn emit_with_plan_authority(&self, mut event: Map<String, Value>, reconcile: bool) {
        // Serialize state mutation, sequence assignment, and listener enqueueing.
        // Listener callbacks run outside this lock; a callback that emits again only
        // appends to the queue and cannot deadlock or overtake the current event.
        let mut dispatch = self.dispatch.lock().unwrap_or_else(|e| e.into_inner());
        let pending_identity = if event.get("type").and_then(Value::as_str) == Some("user")
            && !truthy(event.get("queued"))
        {
            event
                .get("n")
                .and_then(Value::as_i64)
                .map(|n| (self.journal_size(), n))
        } else {
            None
        };
        if event.get("type").and_then(Value::as_str) == Some("turn_end") {
            let summary = { self.state().pending_turn_summary.take() };
            if let Some(summary) = summary {
                event.insert("turn_summary".into(), summary);
                if let Some(snapshot) = event
                    .get("turn_summary")
                    .and_then(|value| value.get("context_snapshot"))
                {
                    event.insert("context_snapshot".into(), snapshot.clone());
                }
            }
            // Even a rejected submit has a terminal event; restore the previous
            // completed-turn sum instead of leaving a live partial caption behind.
            if let Some(elapsed) = session_elapsed(&self.dir) {
                event.insert("session_elapsed".into(), elapsed);
            }
            let status = event
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let turn = if matches!(status, "replied" | "done") {
                Some(uuid_hex())
            } else {
                None
            };
            self.state().suggestion_turn = turn.clone();
            // An optional inbox marker must not make an otherwise completed turn fail.
            let _ = session::_atomic_write_json(
                &self.dir.join(".state").join("workbench.json"),
                &json!({
                    "outcome": event.get("status").cloned().unwrap_or(Value::Null),
                    "time": now_s(),
                    "turn_id": turn,
                    "last_turn": {
                        "turn_id": event.get("turn").filter(|turn| !turn.is_null()).cloned()
                            .or_else(|| self.state().last_turn.map(|turn| json!(turn))).unwrap_or(Value::Null),
                        "status": event.get("status").cloned().unwrap_or(Value::Null),
                        "ended_at": now_s(),
                    },
                    "summary": event.get("summary").and_then(Value::as_str)
                        .unwrap_or_default().chars().take(300).collect::<String>(),
                }),
            );
        }
        let listeners: Vec<Arc<Listener>> = {
            let mut state = self.state();
            let kind = event
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if kind == "plan_updated" {
                let incoming = event
                    .get("plan_revision")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let current = state
                    .plan
                    .get("plan_revision")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let force = reconcile;
                if !force && incoming <= current {
                    if incoming == current && event.get("plan") != state.plan.get("plan") {
                        eprintln!("Conflicting plan revision {incoming}; retaining first accepted snapshot");
                    }
                    return;
                }
                state.plan.clear();
                if force && event.get("plan_touched") == Some(&Value::Bool(false)) {
                    // Untouched is represented by absent fields in state/opening.
                } else {
                    for key in ["plan", "plan_revision", "plan_touched"] {
                        if let Some(value) = event.get(key) {
                            state.plan.insert(key.into(), value.clone());
                        }
                    }
                }
            }
            if kind == "user" && !truthy(event.get("queued")) {
                state.pending_turn_summary = None;
                state.pending_turn_identity = pending_identity;
            }
            if kind == "retry" {
                state.retry = Some(event.clone());
            } else if matches!(
                kind.as_str(),
                "model_call"
                    | "text"
                    | "reasoning"
                    | "tool_start"
                    | "retry_end"
                    | "turn_end"
                    | "transport_fallback"
            ) {
                state.retry = None;
            }
            update_activity(&mut state, &event, now_s());
            // Keep the metadata snapshot and its event cursor under the same lock.
            // A failed/retried attempt is discarded before its replacement arrives.
            if matches!(
                kind.as_str(),
                "model_call" | "retry" | "transport_fallback" | "turn_end"
            ) {
                state.thought_traces.clear();
            } else if matches!(kind.as_str(), "reasoning" | "block_end") {
                if let Some(id) = event
                    .get("thought_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    let found = state.thought_traces.iter().position(|entry| {
                        entry.get("thought_id").and_then(Value::as_str) == Some(id)
                    });
                    // Retain even an all-whitespace prefix at the snapshot cursor;
                    // clients buffer it without creating a visible thought row.
                    let has_delta = kind == "reasoning"
                        && event
                            .get("delta")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty());
                    if found.is_some() || has_delta {
                        let index = found.unwrap_or_else(|| {
                            state.thought_traces.push(obj(json!({"thought_id": id})));
                            state.thought_traces.len() - 1
                        });
                        copy_optional_fields(
                            &event,
                            &mut state.thought_traces[index],
                            &["started_at_ms", "ended_at_ms", "thought_done"],
                        );
                        if kind == "reasoning" {
                            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                                let entry = &mut state.thought_traces[index];
                                let mut text = entry
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                text.push_str(delta);
                                entry.insert("text".into(), Value::String(text));
                            }
                        }
                        if event.get("thought_done") == Some(&Value::Bool(true))
                            && state.thought_traces[index]
                                .get("text")
                                .and_then(Value::as_str)
                                .is_none_or(|text| text.trim().is_empty())
                        {
                            state.thought_traces.remove(index);
                        }
                    }
                }
            }
            if kind == "tool_output" {
                if let (Some(call_id), Some(delta)) = (
                    event.get("call_id").and_then(Value::as_str),
                    event.get("delta").and_then(Value::as_str),
                ) {
                    let output = state.tool_output.entry(call_id.to_string()).or_default();
                    output.push_str(delta);
                    if output.chars().count() > OUTPUT_MAX {
                        *output = output
                            .chars()
                            .rev()
                            .take(OUTPUT_MAX)
                            .collect::<String>()
                            .chars()
                            .rev()
                            .collect();
                    }
                }
            }
            if kind == "transport_fallback" {
                state.transport_notice = Some(event.clone());
            } else if matches!(kind.as_str(), "model_call" | "turn_end") {
                state.transport_notice = None;
            }
            if kind == "text" {
                // With its number, for a page that opens between two of them.
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    state.said.push_str(delta);
                }
            } else if kind == "turn_end" {
                state.said = String::new();
            }
            // Event envelope: turn/session/boot beside the untouched seq
            // replay cursor. An event's own turn wins; otherwise the last
            // model-call turn is stamped (none before the first call).
            if let Some(turn) = event.get("turn").and_then(Value::as_i64) {
                state.last_turn = Some(turn);
            } else if !event.contains_key("turn") {
                if let Some(turn) = state.last_turn {
                    event.insert("turn".into(), json!(turn));
                }
            }
            event.insert(
                "session".into(),
                json!(self
                    .dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()),
            );
            event.insert("boot".into(), json!(self.shared.boot()));
            state.seq += 1;
            event.insert("seq".into(), json!(state.seq));
            state.buffer.push_back(event.clone());
            while state.buffer.len() > 500 {
                state.buffer.pop_front();
            }
            self.listeners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(_, listener)| Arc::clone(listener))
                .collect()
        };
        dispatch
            .queue
            .push_back(QueuedDispatch { event, listeners });
        if dispatch.running {
            return;
        }
        dispatch.running = true;
        drop(dispatch);
        loop {
            let item = {
                let mut dispatch = self.dispatch.lock().unwrap_or_else(|e| e.into_inner());
                match dispatch.queue.pop_front() {
                    Some(item) => Some(item),
                    None => {
                        dispatch.running = false;
                        None
                    }
                }
            };
            let Some(queued) = item else {
                break;
            };
            // Listeners are called outside all controller locks; one that went away
            // must not stop the turn, and a reentrant emit is safely queued.
            for listener in queued.listeners {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    listener(&queued.event)
                }));
            }
        }
    }

    fn journal_size(&self) -> u64 {
        std::fs::metadata(self.dir.join("log").join("journal.jsonl"))
            .map(|m| m.len())
            .unwrap_or(0)
    }

    fn reply_written(&self, start: u64, size: u64) -> bool {
        // The agent appends to items before writing the assistant record.
        // Only the latter is visible to history.
        use std::io::{BufRead, BufReader, Seek, SeekFrom};
        if size <= start {
            return false;
        }
        let Ok(mut stream) = std::fs::File::open(self.dir.join("log").join("journal.jsonl")) else {
            return false;
        };
        if stream.seek(SeekFrom::Start(start)).is_err() {
            return false;
        }
        let mut reader = BufReader::new(stream);
        let mut offset = start;
        while offset < size {
            let mut raw = Vec::new();
            let read = {
                let mut limited = std::io::Read::take(&mut reader, size - offset);
                limited.read_until(b'\n', &mut raw)
            };
            match read {
                Ok(0) | Err(_) => break,
                Ok(n) => offset += n as u64,
            }
            // A partial record is not visible to history either.
            if let Ok(ev) = serde_json::from_slice::<Value>(&raw) {
                if ev.get("kind").and_then(Value::as_str) == Some("assistant") {
                    return true;
                }
            }
        }
        false
    }

    fn user_written(&self, start: u64, size: u64) -> bool {
        use std::io::{BufRead, BufReader, Seek, SeekFrom};
        if size <= start {
            return false;
        }
        let Ok(mut file) = std::fs::File::open(self.dir.join("log").join("journal.jsonl")) else {
            return false;
        };
        if file.seek(SeekFrom::Start(start)).is_err() {
            return false;
        }
        let mut reader = BufReader::new(file.take(size - start));
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => return false,
                Ok(_) if line.last() != Some(&b'\n') => return false,
                Ok(_) => {}
            }
            if let Ok(record) = serde_json::from_slice::<Value>(&line) {
                if record.get("kind").and_then(Value::as_str) == Some("user")
                    && !truthy(record.get("queued"))
                    && !truthy(record.get("context_only"))
                {
                    return true;
                }
            }
        }
    }

    /// The (said, seq) to open with, once the journal stood still while the
    /// history was read: a reply that moved from the live buffer into the
    /// journal during the read is in the history, not repeated in `said`.
    fn opening_said(&self, size: u64) -> Option<OpeningSnapshot> {
        let (mut said, start, seq, thoughts, pending_user, plan) = {
            let state = self.state();
            let pending_user = state.pending_turn_identity.and_then(|(offset, n)| {
                state
                    .buffer
                    .iter()
                    .rev()
                    .find(|event| {
                        event.get("type").and_then(Value::as_str) == Some("user")
                            && !truthy(event.get("queued"))
                            && event.get("n").and_then(Value::as_i64) == Some(n)
                    })
                    .cloned()
                    .map(|user| (offset, user))
            });
            (
                state.said.clone(),
                state.reply_start,
                state.seq,
                state.thought_traces.clone(),
                pending_user,
                state.plan.clone(),
            )
        };
        if !said.is_empty() && self.reply_written(start, size) {
            said = String::new();
        }
        // Other journal records may precede the user record (for example,
        // notes flushed by the agent). Only omit the echo once the user itself
        // is present in the history represented by this snapshot.
        let pending_user = pending_user
            .and_then(|(offset, user)| (!self.user_written(offset, size)).then_some(user));
        (size == self.journal_size()).then_some(OpeningSnapshot {
            said,
            seq,
            thoughts,
            pending_user,
            plan,
        })
    }

    /// Whether another Freehand process runs a turn of this session now: it holds the
    /// session's lock. Looked at with a shared lock let go at once, and only when there
    /// is reason to (see watch), since the other process could not take the lock in the
    /// moment this one holds it.
    fn locked_elsewhere(&self) -> bool {
        self.locked_elsewhere_inner(false)
    }

    /// `own_reservation`: the caller just reserved Running from Idle, so
    /// busy is its own fence, not a turn holding the session lock yet.
    fn locked_elsewhere_inner(&self, own_reservation: bool) -> bool {
        if (!own_reservation && self.state().busy) || !crate::osutil::can_lock() {
            return false;
        }
        let Ok(file) = std::fs::File::open(session::session_lock_path(&self.dir)) else {
            return false;
        };
        if matches!(
            crate::osutil::lock_file(&file, false, false),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock
        ) {
            return true;
        }
        crate::osutil::unlock_file(&file);
        false
    }

    fn mine(&self) {
        // What this process wrote to the journal is not another's work.
        self.state().journal_size = self.journal_size();
    }

    fn invalidate_suggestion(&self, persist: bool) {
        self.suggestions.cancel(None);
        self.state().suggestion_turn = None;
        if !persist {
            return;
        }
        let path = self.dir.join(".state").join("workbench.json");
        if let Ok(text) = crate::osutil::read_text(&path) {
            if let Ok(Value::Object(mut marker)) = serde_json::from_str::<Value>(&text) {
                marker.shift_remove("turn_id");
                let _ = session::_atomic_write_json(&path, &Value::Object(marker));
            }
        }
    }

    fn publish_suggestion(&self, result: Value) {
        let state = self.state();
        let turn = result.get("turn").and_then(Value::as_str);
        if !state.closed
            && !state.busy
            && turn.is_some()
            && turn == state.suggestion_turn.as_deref()
        {
            drop(state);
            let cfg = self.agent_cfg();
            if cfg.get("next_question") == Some(&Value::Bool(true)) {
                let mut event = obj(json!({"type": "suggestion"}));
                if let Value::Object(result) = result {
                    event.extend(result);
                }
                self.emit(event);
            }
        }
    }

    fn agent_cfg(&self) -> Map<String, Value> {
        // Mid-turn the worker holds the agent; the config does not change under it, so a
        // contended read falls back to the file the agent loaded.
        match self.agent.try_lock() {
            Ok(agent) => agent.cfg.clone(),
            Err(_) => crate::osutil::read_text(&self.dir.join("config.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
        }
    }

    // The immediate user echo precedes Agent::submit, which assigns the real
    // turn ID in the journal. Resolve only the first user record written after
    // that echo, never from a late judge's ID or the latest visible turn.
    fn publish_turn_identity(&self) {
        use std::io::{BufRead, BufReader, Seek, SeekFrom};
        let Some(pending @ (offset, n)) = self.state().pending_turn_identity else {
            return;
        };
        let Ok(mut file) = std::fs::File::open(self.dir.join("log").join("journal.jsonl")) else {
            return;
        };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return;
        }
        let id = BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
            .find(|record| {
                record.get("kind").and_then(Value::as_str) == Some("user")
                    && !truthy(record.get("queued"))
                    && !truthy(record.get("context_only"))
            })
            .and_then(|record| {
                record
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            });
        let Some(id) = id else { return };
        {
            let mut state = self.state();
            if state.pending_turn_identity != Some(pending) {
                return;
            }
            state.pending_turn_identity = None;
        }
        self.emit(obj(json!({"type": "turn_identity", "n": n, "turn_id": id})));
    }

    fn reconcile_plan(&self) {
        let path = self.dir.join("log").join("journal.jsonl");
        // Serialize the scan and publish with journal commits. Otherwise a watcher
        // can read N, race a local N+1 commit and force the stale N snapshot back.
        let Ok(_journal_lock) = agent::JournalLock::acquire(&path) else {
            return;
        };
        match agent::plan_projection(&path) {
            Ok(plan) if plan != self.state().plan => {
                let mut event = plan;
                event.insert("type".into(), json!("plan_updated"));
                if !event.contains_key("plan_touched") {
                    event.insert("plan".into(), Value::Null);
                    event.insert("plan_revision".into(), json!(0));
                    event.insert("plan_touched".into(), json!(false));
                }
                self.emit_with_plan_authority(event, true);
            }
            Err(error) => eprintln!("Could not reconcile plan journal: {error}"),
            _ => {}
        }
    }

    fn update_job(&self, data: &Map<String, Value>, terminal: bool) {
        let Some(id) = data.get("job_id").and_then(Value::as_str) else {
            return;
        };
        let (revision, job) = {
            let mut state = self.state();
            if let Some(job) = state
                .jobs
                .iter_mut()
                .find(|job| job.get("job_id").and_then(Value::as_str) == Some(id))
            {
                let old_state = job
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let incoming_state = data
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or(old_state);
                if matches!(old_state, "completed" | "failed" | "cancelled" | "unknown") {
                    return;
                }
                if terminal
                    && !matches!(
                        incoming_state,
                        "completed" | "failed" | "cancelled" | "unknown"
                    )
                {
                    return;
                }
                for key in ["state", "ended_at", "stop_capability"] {
                    if let Some(value) = data.get(key) {
                        job.insert(key.into(), value.clone());
                    }
                }
            } else {
                let mut job = obj(json!({
                    "job_id": id, "session_id": self.dir.file_name().unwrap_or_default().to_string_lossy(),
                    "kind": data.get("kind").cloned().unwrap_or(json!("subtask")),
                    "label": data.get("label").cloned().unwrap_or(json!("Subtask")),
                    "state": data.get("state").cloned().unwrap_or(json!("queued")),
                    "started_at": data.get("started_at").cloned().unwrap_or(json!(now_s())),
                    "stop_capability": data.get("stop_capability").cloned().unwrap_or(json!(false)),
                }));
                if let Some(value) = data.get("ended_at") {
                    job.insert("ended_at".into(), value.clone());
                }
                state.jobs.push(job);
            }
            state.jobs_revision = state.jobs_revision.saturating_add(1);
            let revision = state.jobs_revision;
            if let Some(job) = state
                .jobs
                .iter_mut()
                .find(|job| job.get("job_id").and_then(Value::as_str) == Some(id))
            {
                job.insert("revision".into(), json!(revision));
            }
            let job = state
                .jobs
                .iter()
                .find(|job| job.get("job_id").and_then(Value::as_str) == Some(id))
                .cloned()
                .unwrap_or_default();
            save_jobs(&self.dir, revision, &state.jobs);
            (revision, job)
        };
        self.emit(obj(
            json!({"type":"jobs_updated","revision":revision,"upsert":[job],"remove":[]}),
        ));
    }

    fn observe(&self, kind: &str, data: &Value) {
        if matches!(kind, "judge_decision" | "model_call" | "turn_summary") {
            self.publish_turn_identity();
        }
        let data = data.as_object().cloned().unwrap_or_default();
        match kind {
            "plan_updated" => {
                let mut event = data;
                event.insert("type".into(), json!("plan_updated"));
                self.emit(event);
            }
            "judge_decision" => {
                let mut event = data;
                event.insert("type".into(), json!("judge_decision"));
                self.emit(event);
            }
            "turn_summary" => {
                self.state().pending_turn_summary = data.get("turn_summary").cloned();
            }
            "model_call" => {
                let start = self.journal_size();
                {
                    let mut state = self.state();
                    state.said = String::new();
                    state.said_at = py_int(data.get("items"));
                    state.reply_start = start;
                }
                self.emit(obj(json!({
                    "type": "model_call",
                    "turn": data.get("turn").cloned().unwrap_or(Value::Null),
                })));
            }
            "stream" => {
                if self.state().retry.is_some() {
                    self.emit(obj(json!({"type": "retry_end"})));
                }
                let event = data
                    .get("event")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let delta = data
                    .get("data")
                    .and_then(|d| d.get("delta"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                match event {
                    "response.output_text.delta" => {
                        self.emit(obj(json!({"type": "text", "delta": delta})));
                    }
                    "response.reasoning_summary_text.delta" => {
                        let mut out = obj(json!({"type": "reasoning", "delta": delta}));
                        copy_trace_wire_fields(&data, &mut out);
                        if let Some(stream_data) = data.get("data").and_then(Value::as_object) {
                            copy_trace_wire_fields(stream_data, &mut out);
                        }
                        self.emit(out);
                    }
                    "response.reasoning_summary_part.done" => {
                        // Keep the existing event type and publish completion metadata only
                        // when the provider supplied a real summary-part boundary.
                        let mut out = obj(json!({"type": "block_end"}));
                        copy_trace_wire_fields(&data, &mut out);
                        self.emit(out);
                    }
                    "response.output_item.done" | "response.completed" => {
                        self.emit(obj(json!({"type": "block_end"})));
                    }
                    _ => {}
                }
            }
            "job_start" | "job_end" => {
                self.update_job(&data, kind == "job_end");
            }
            "tool_start" => {
                let name = data.get("name").cloned().unwrap_or(Value::Null);
                if data.get("name").and_then(Value::as_str) == Some("bash") {
                    if let (Some(id), Some(started)) = (
                        data.get("call_id").and_then(Value::as_str),
                        data.get("started_at_ms").and_then(Value::as_i64),
                    ) {
                        let detachable = data
                            .get("args")
                            .and_then(|args| args.get("command"))
                            .and_then(Value::as_str)
                            .is_some_and(command_may_detach_process);
                        self.update_job(&obj(json!({"job_id":id,"kind":"controlled_command",
                            "label":"Background command","state":"running","started_at":started as f64 / 1000.0,
                            "stop_capability":!detachable && (cfg!(unix) || cfg!(windows))})), false);
                    }
                }

                let mut event = obj(json!({
                    "type": "tool_start", "name": name,
                    "args": data.get("args").cloned().unwrap_or(Value::Null),
                }));
                copy_trace_wire_fields(&data, &mut event);
                self.emit(event);
                if data.get("name").and_then(Value::as_str) == Some("bash") {
                    self.follow_output(data.get("call_id").cloned());
                }
            }
            "tool_end" => {
                if let Some(tail) = self.state().tail.clone() {
                    tail.store(true, Ordering::SeqCst);
                }
                let has_result = data.get("result").is_some_and(|value| !value.is_null());
                let result = py_str(data.get("result"));
                let result_empty = result.is_empty();
                let call_id = data
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let prior_output = call_id
                    .as_deref()
                    .and_then(|id| self.state().tool_output.get(id).cloned());
                let (output, fallback_ok, status) =
                    if data.get("name").and_then(Value::as_str) == Some("bash") {
                        bash_parts(&result)
                    } else {
                        let ok = data.get("result").is_some_and(|v| !v.is_null())
                            && !result.starts_with("unknown tool ");
                        (result, ok, String::new())
                    };
                let mut event = obj(json!({
                    "type": "tool_end",
                    "name": data.get("name").cloned().unwrap_or(Value::Null),
                    "output": if has_result {
                        Some(clip(
                            if result_empty { prior_output.as_deref().unwrap_or(&output) } else { &output },
                            OUTPUT_MAX,
                        ))
                    } else {
                        prior_output.as_deref().map(|text| clip(text, OUTPUT_MAX))
                    },
                    "ok": tool_ok(data.get("tool_state"), fallback_ok),
                    "status": if data.get("tool_state").and_then(Value::as_str) == Some("cancelled") {
                        "cancelled".to_string()
                    } else if status == "not run" && data.get("tool_state").and_then(Value::as_str) == Some("unknown") {
                        String::new()
                    } else { status },
                }));
                copy_trace_wire_fields(&data, &mut event);
                if data.get("name").and_then(Value::as_str) == Some("bash") {
                    if let Some(id) = data.get("call_id").and_then(Value::as_str) {
                        let may_have_detached = data
                            .get("args")
                            .and_then(|args| args.get("command"))
                            .and_then(Value::as_str)
                            .is_some_and(command_may_detach_process);
                        let state = if may_have_detached {
                            "unknown"
                        } else {
                            match data.get("tool_state").and_then(Value::as_str).unwrap_or("") {
                                "cancelled" => "cancelled",
                                "success" => "completed",
                                "failed" | "timed_out" => "failed",
                                _ => "unknown",
                            }
                        };
                        self.update_job(&obj(json!({"job_id":id,"state":state,"ended_at":now_s(),"stop_capability":false})), true);
                    }
                }
                self.emit(event);
                if let Some(call_id) = call_id {
                    self.state().tool_output.remove(&call_id);
                }
            }
            "compaction_start" => self.emit(obj(json!({"type": "compaction_start"}))),
            "compaction" | "compaction_failed" => {
                let mut event = obj(json!({
                    "type": "compaction", "note": present::compaction_note(&data),
                }));
                event.insert("state".into(), Value::Object(self.state_map()));
                self.emit(event);
            }
            "transcript_edit" => {
                let mut event = edit_event(
                    &data,
                    data.get("when").and_then(Value::as_str) == Some("between turns"),
                );
                event.insert("state".into(), Value::Object(self.state_map()));
                self.emit(event);
            }
            "delivered" => {
                let text = data
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let entry = self.forget_waiting(&text, "steer", false);
                let pictures: Vec<String> = data
                    .get("images")
                    .and_then(Value::as_array)
                    .map(|images| {
                        images
                            .iter()
                            .filter_map(|p| {
                                let url = p.get("image_url")?.as_str()?;
                                let encoded = url.split_once(',')?.1;
                                use base64::Engine;
                                let bytes = base64::engine::general_purpose::STANDARD
                                    .decode(encoded)
                                    .ok()?;
                                export::store_image(&self.dir, &bytes)
                                    .ok()?
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.emit(obj(json!({
                    "type": "user", "text": text, "queued": true,
                    "queue_id": entry.as_ref()
                        .and_then(|e| e.get("id").cloned()).unwrap_or(Value::Null),
                    "images": pictures.len(), "pictures": pictures,
                })));
            }
            "retry" => {
                self.state().said = String::new(); // the call streams the whole reply again
                let mut event = obj(json!({"type": "retry"}));
                event.extend(data);
                self.emit(event);
            }
            "transport_fallback" => {
                self.state().said = String::new();
                let mut event = obj(json!({"type": "transport_fallback"}));
                event.extend(data);
                self.emit(event);
            }
            _ => {}
        }
    }

    fn follow_output(&self, call_id: Option<Value>) {
        // While a command runs, pass on what it prints. The runtime writes a command's
        // output to a file of its own as it comes; that file is read here, so the runtime
        // does not have to know anybody is watching.
        let out_dir = self.dir.join("log").join("outputs");
        let before: std::collections::HashSet<String> = match std::fs::read_dir(&out_dir) {
            Ok(entries) => entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect(),
            Err(_) => return,
        };
        let stop = Arc::new(AtomicBool::new(false));
        self.state().tail = Some(Arc::clone(&stop));
        let weak = self.weak();
        std::thread::Builder::new()
            .name("freehand-tail".into())
            .spawn(move || {
                let Some(inner) = weak.upgrade() else { return };
                let mut path: Option<PathBuf> = None;
                let mut sent = 0usize;
                let mut skipped = false;
                let mut pos = 0u64;
                let mut carry: Vec<u8> = Vec::new();
                while sent < OUTPUT_MAX {
                    let done = {
                        let deadline =
                            std::time::Instant::now() + Duration::from_secs_f64(TAIL_EVERY_S);
                        while !stop.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        stop.load(Ordering::SeqCst)
                    };
                    if path.is_none() {
                        let mut new: Vec<String> = std::fs::read_dir(&out_dir)
                            .map(|entries| {
                                entries
                                    .flatten()
                                    .map(|e| e.file_name().to_string_lossy().into_owned())
                                    .filter(|name| !before.contains(name))
                                    .collect()
                            })
                            .unwrap_or_default();
                        new.sort();
                        path = new.last().map(|name| out_dir.join(name));
                    }
                    if let Some(path) = &path {
                        let mut raw = Vec::new();
                        if let Ok(mut file) = std::fs::File::open(path) {
                            use std::io::{Seek, SeekFrom};
                            let _ = file.seek(SeekFrom::Start(pos));
                            let _ = file
                                .by_ref()
                                .take((OUTPUT_MAX * 4) as u64)
                                .read_to_end(&mut raw);
                        }
                        pos += raw.len() as u64;
                        carry.extend_from_slice(&raw);
                        // Incremental UTF-8 with replacement, keeping a split sequence.
                        let valid = match std::str::from_utf8(&carry) {
                            Ok(_) => carry.len(),
                            Err(e) => e.valid_up_to(),
                        };
                        let mut text = String::from_utf8_lossy(&carry[..valid]).into_owned();
                        carry.drain(..valid);
                        if !skipped {
                            // the file's first line is the command itself
                            match text.find('\n') {
                                Some(at) => {
                                    text = text[at + 1..].to_string();
                                    skipped = true;
                                }
                                None => text = String::new(),
                            }
                        }
                        if !text.is_empty() && !done {
                            sent += text.chars().count();
                            let mut event = obj(json!({"type": "tool_output", "delta": text}));
                            if let Some(call_id) = &call_id {
                                event.insert("call_id".into(), call_id.clone());
                            }
                            inner.emit(event);
                        }
                    }
                    if done {
                        return;
                    }
                }
            })
            .ok();
    }

    fn weak(&self) -> Weak<Inner> {
        // Inner is always held through Arc<Inner> by Controller and its threads; the
        // observer/watch/tail threads capture a Weak made at construction. This helper
        // is only reached from those, via the stored weak below.
        self.self_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("controller weak set at construction")
    }

    fn forget_waiting(&self, text: &str, mode: &str, latest: bool) -> Option<Map<String, Value>> {
        let mut state = self.state();
        let indices: Vec<usize> = if latest {
            (0..state.waiting.len()).rev().collect()
        } else {
            (0..state.waiting.len()).collect()
        };
        for i in indices {
            let entry = &state.waiting[i];
            if entry.get("text").and_then(Value::as_str) == Some(text)
                && entry.get("mode").and_then(Value::as_str) == Some(mode)
            {
                return Some(state.waiting.remove(i));
            }
        }
        None
    }

    fn asked(&self) -> Vec<Map<String, Value>> {
        export::timeline(&self.dir)
            .into_iter()
            .filter_map(|e| e.as_object().cloned())
            .filter(|e| {
                e.get("kind").and_then(Value::as_str) == Some("user") && !truthy(e.get("queued"))
            })
            .collect()
    }

    /// How many messages the person sent as turns, without rebuilding the timeline.
    fn asked_count(&self) -> i64 {
        export::asked_count(&self.dir)
    }

    fn messages(&self) -> Vec<Value> {
        crate::osutil::read_text(&self.dir.join("messages.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    fn save_messages(&self, records: &[Value]) {
        let _ = session::_atomic_write_json(
            &self.dir.join("messages.json"),
            &Value::Array(records.to_vec()),
        );
    }

    fn report_changes(&self, commit: Option<&str>) {
        let Some(commit) = commit else { return };
        if self.snaps.disabled().is_some() {
            return;
        }
        let Ok(found) = self.snaps.diff(commit, None, 0, "", None) else {
            return;
        };
        let Some(to) = found.get("to").and_then(Value::as_str) else {
            return;
        };
        self.snaps.finish(commit, to);
        let files = found.get("files").cloned().unwrap_or(json!([]));
        if files.as_array().is_some_and(|f| !f.is_empty()) {
            let files: Vec<Value> = files
                .as_array()
                .map(|f| f.iter().take(200).cloned().collect())
                .unwrap_or_default();
            if let Ok(agent) = self.agent.try_lock() {
                let mut fields = Map::new();
                fields.insert("files".into(), json!(files));
                fields.insert("commit".into(), json!(commit));
                fields.insert("to".into(), json!(to));
                agent.journal("changes", fields);
            }
            self.emit(obj(json!({
                "type": "changes", "files": files, "commit": commit, "to": to,
            })));
        }
    }
}

fn uuid_hex() -> String {
    // uuid4 hex, as the original's uuid.uuid4().hex
    let mut bytes = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        let _ = file.read_exact(&mut bytes);
    } else {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        bytes.copy_from_slice(&seed.to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    crate::osutil::hex_lower(&bytes)
}

impl Controller {
    pub fn new(session_dir: &Path, cwd: &Path) -> Result<Self, String> {
        Self::open(session_dir, cwd, false)
    }

    /// The web interface's open: the transcript is counted and hashed but
    /// not parsed until a message, rewind, context view or the like needs
    /// the items (P6). ACP and the terminal keep the eager `new`.
    pub fn new_lazy(session_dir: &Path, cwd: &Path) -> Result<Self, String> {
        Self::open(session_dir, cwd, true)
    }

    fn open(session_dir: &Path, cwd: &Path, lazy: bool) -> Result<Self, String> {
        let mut agent = Agent::new(session_dir.to_path_buf());
        agent.log_to_stderr = false;
        agent.steerable = true; // someone types here: a message can steer a running response
        hooks::attach(&mut agent, session_dir, cwd);
        let resumed = if lazy {
            agent.start_lazy()?
        } else {
            agent.start()?
        };
        let fresh = !resumed || agent.items_len() == 0;
        let workdir = agent
            .cfg
            .get("workdir")
            .and_then(Value::as_str)
            .filter(|w| !w.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| cwd.to_path_buf());
        let snaps = Snapshots::new(session_dir, &workdir);
        let shared = Arc::clone(&agent.shared);
        let marker: Map<String, Value> =
            crate::osutil::read_text(&session_dir.join(".state").join("workbench.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
        let suggestion_turn = if matches!(
            marker.get("outcome").and_then(Value::as_str),
            Some("replied" | "done")
        ) {
            marker
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        } else {
            None
        };
        // Suggestions publish through the controller; the weak is filled in below, once
        // the Inner exists.
        let publish_weak: Arc<Mutex<Option<Weak<Inner>>>> = Arc::new(Mutex::new(None));
        let suggestions = {
            let publish_weak = Arc::clone(&publish_weak);
            Suggestions::with_runner(
                session_dir.join(".state").join("suggestion.json"),
                move |result: Value| {
                    if let Some(inner) = publish_weak
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        .and_then(Weak::upgrade)
                    {
                        inner.publish_suggestion(result);
                    }
                },
                Some(crate::suggestions::agent_runner()),
            )
        };
        // A switch that committed HEAD but not its mirrors, found on
        // open: sends refuse until a recovery switch completes.
        let recovery = agent
            .handoff_error
            .as_deref()
            .filter(|error| error.contains("committed:"))
            .map(str::to_string);
        let inner = Arc::new(Inner {
            dir: session_dir.to_path_buf(),
            cwd: cwd.to_path_buf(),
            agent: Mutex::new(agent),
            shared,
            snaps,
            listeners: Mutex::new(Vec::new()),
            dispatch: Mutex::new(DispatchState {
                queue: VecDeque::new(),
                running: false,
            }),
            next_listener: Mutex::new(0),
            self_weak: Mutex::new(None),
            state: Mutex::new(State {
                busy: false,
                lifecycle: if recovery.is_some() {
                    Lifecycle::RecoveryRequired
                } else {
                    Lifecycle::Idle
                },
                handoff: match &recovery {
                    Some(error) => json!({
                        "status": "recovery-required",
                        "applied_model": Value::Null,
                        "pending_model": Value::Null,
                        "problem": {"message": format!(
                            "recovery-required: {error}; recover the committed switch before the next turn"
                        )},
                    }),
                    None => Value::Null,
                },
                stopping: false,
                closed: false,
                fresh,
                mcp_names: None,
                mcp_refresh: None,
                queued: Vec::new(),
                waiting: Vec::new(),
                deferred: Vec::new(),
                pending: Map::new(),
                tail: None,
                last_snap: None,
                retry: None,
                doing: None,
                phase_since: None,
                last_progress_at: None,
                progress_source: None,
                active_tools: HashMap::new(),
                jobs: load_jobs(session_dir),
                jobs_revision: jobs_revision(session_dir),
                last_turn_result: marker
                    .get("last_turn")
                    .and_then(Value::as_object)
                    .cloned()
                    .or_else(|| {
                        marker.get("outcome").and_then(Value::as_str).map(|status| {
                            obj(json!({"turn_id": marker.get("turn_id"), "status": status,
                                "ended_at": marker.get("time")}))
                        })
                    }),
                tool_output: HashMap::new(),
                thought_traces: Vec::new(),
                pending_turn_summary: None,
                pending_turn_identity: None,
                transport_notice: None,
                plan: agent::plan_projection(&session_dir.join("log").join("journal.jsonl"))
                    .map_err(|e| format!("Cannot read plan journal: {e}"))?,
                seq: 0,
                last_turn: None,
                buffer: VecDeque::new(),
                titling: false,
                asked_at: 0.0,
                said: String::new(),
                said_at: -1,
                reply_start: 0,
                elsewhere: false,
                elsewhere_since: None,
                journal_size: 0,
                suggestion_turn,
                interrupted_event: None,
                shell_proc: None,
                shell_cancel: None,
            }),
            suggestions,
            worker: Mutex::new(None),
            history_index: HistoryIndex::new(),
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?,
        });
        *inner.self_weak.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&inner));
        *publish_weak.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&inner));
        {
            let weak = Arc::downgrade(&inner);
            inner
                .agent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_observer(Some(Box::new(move |kind: &str, data: &Value| {
                    if let Some(inner) = weak.upgrade() {
                        inner.observe(kind, data);
                    }
                })));
        }
        // Another Freehand process (the terminal, a second server) may run a turn of this
        // session: it holds the session's lock, and what it does goes into the journal.
        // A watcher follows it for the page.
        let elsewhere = inner.locked_elsewhere();
        {
            let mut state = inner.state();
            state.elsewhere = elsewhere;
            state.journal_size = inner.journal_size();
        }
        {
            let weak = Arc::downgrade(&inner);
            std::thread::Builder::new()
                .name("freehand-watch".into())
                .spawn(move || watch(weak))
                .ok();
        }
        Ok(Controller { inner })
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn agent_cfg(&self) -> Map<String, Value> {
        self.inner.agent_cfg()
    }

    pub fn fresh(&self) -> bool {
        self.inner.state().fresh
    }

    pub fn busy(&self) -> bool {
        self.inner.state().busy
    }

    pub fn set_mcp_names(&self, names: Vec<String>) {
        self.inner.state().mcp_names = Some(names);
    }

    pub fn set_mcp_refresh(&self, refresh: String) {
        self.inner.state().mcp_refresh = Some(refresh);
    }

    pub fn set_closed(&self) {
        self.inner.state().closed = true;
    }

    pub fn suggestions_cancel(&self) {
        self.inner.suggestions.cancel(None);
    }

    pub fn stop_tail(&self) {
        if let Some(tail) = self.inner.state().tail.clone() {
            tail.store(true, Ordering::SeqCst);
        }
    }

    pub fn add_listener(&self, listener: Listener) -> u64 {
        let _dispatch = self
            .inner
            .dispatch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut next = self
            .inner
            .next_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *next += 1;
        let id = *next;
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, Arc::new(listener)));
        id
    }

    pub fn remove_listener(&self, id: u64) {
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(existing, _)| *existing != id);
    }

    pub fn locked_elsewhere(&self) -> bool {
        self.inner.locked_elsewhere()
    }

    pub fn wait_snapshot(&self) {
        self.inner.wait_snapshot();
    }

    pub fn join_worker(&self, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let done = match self
                .inner
                .worker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                Some(worker) => worker.is_finished(),
                None => true,
            };
            if done || std::time::Instant::now() >= deadline {
                if done {
                    if let Some(worker) = self
                        .inner
                        .worker
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        let _ = worker.join();
                    }
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Start a turn, steer the running one, or defer a separate turn until it finishes.
    /// Returns "started" or "queued". Raises ControlError when there is nothing to sign a
    /// request with.
    pub fn send(&self, text: &str, images: Vec<(String, Vec<u8>)>) -> Result<String, ControlError> {
        self.send_mode(text, images, "steer")
    }

    pub fn send_mode(
        &self,
        text: &str,
        images: Images,
        mode: &str,
    ) -> Result<String, ControlError> {
        if mode != "steer" && mode != "queue" {
            return Err(ControlError::new("Message mode must be steer or queue."));
        }
        let text = text.trim().to_string();
        if text.is_empty() && images.is_empty() {
            return Err(ControlError::new("The message is empty."));
        }
        let text = if text.is_empty() {
            "(see the image)".to_string()
        } else {
            text
        };
        // One critical section decides queue-vs-start and, when starting,
        // reserves Running: a concurrent send queues, a concurrent
        // configure goes to pending, and no second worker can start.
        // RecoveryRequired refuses outright — the committed switch must
        // be recovered (a model configure attempts it) before any turn.
        {
            let mut state = self.inner.state();
            match state.lifecycle {
                Lifecycle::RecoveryRequired => {
                    let problem = state
                        .handoff
                        .get("problem")
                        .and_then(|p| p.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            "recovery-required: recover the committed model switch                              before the next turn"
                                .to_string()
                        });
                    return Err(ControlError::new(problem));
                }
                Lifecycle::Running | Lifecycle::ApplyingPending => {
                    // Busy (a turn, or the finisher applying pending): queue
                    // through the steer/deferred mechanisms; the worker's
                    // boundary loop runs it after the current work and the
                    // pending apply, so it is never orphaned by busy=false.
                    let parts: Vec<Value> = images
                        .iter()
                        .filter_map(|(_, data)| agent::image_part(data))
                        .collect();
                    let attachments: Vec<Value> = images
                        .iter()
                        .map(|(name, data)| {
                            let picture = export::store_image(
                                &self.inner.dir.join(".state").join("queue"),
                                data,
                            )
                            .ok()
                            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                            .unwrap_or_default();
                            json!({"name": name, "picture": picture})
                        })
                        .collect();
                    state.queued.push(text.clone());
                    state.waiting.push(obj(json!({
                        "id": uuid_hex(), "text": text, "mode": mode,
                        "images": attachments,
                    })));
                    if mode == "queue" {
                        state.deferred.push((text, images));
                    } else {
                        self.inner.shared.queue_message(&text, parts);
                    }
                    drop(state);
                    let mut event = obj(json!({"type": "queue_changed"}));
                    event.insert("state".into(), Value::Object(self.inner.state_map()));
                    self.inner.emit(event);
                    return Ok("queued".into());
                }
                Lifecycle::Idle => {
                    state.stopping = false;
                    state.asked_at = now_s();
                    state.set_lifecycle(Lifecycle::Running);
                    // Inside the reservation, so a stop pressed from here
                    // on cancels this turn instead of being reset away.
                    self.inner.shared.reset_cancel();
                }
            }
        }
        // Reserved. The checks that can still refuse roll the reservation
        // back to Idle; anything queued meanwhile stays queued (visible
        // in waiting/pending) for the next started turn's boundary loop.
        let rollback = |inner: &Inner| {
            let mut state = inner.state();
            if state.lifecycle == Lifecycle::Running {
                state.set_lifecycle(Lifecycle::Idle);
            }
        };
        if self.inner.locked_elsewhere_inner(true) {
            rollback(&self.inner);
            self.inner.state().elsewhere = true;
            return Err(ControlError::new(
                "The model is working on this session in another Freehand window or \
                 terminal. Your message stays in the input: send it once that turn is done.",
            ));
        }
        let problem = session::credentials_problem(&self.inner.agent_cfg())
            .ok()
            .flatten();
        if let Some(problem) = problem {
            rollback(&self.inner);
            return Err(ControlError::new(problem));
        }
        self.inner.invalidate_suggestion(true);
        let images_len = images.len();
        self.inner.emit(obj(json!({
            "type": "user", "text": text, "images": images_len,
            "n": self.inner.asked_count(),
        })));
        let inner = Arc::clone(&self.inner);
        let worker = match std::thread::Builder::new()
            .name("freehand-turn".into())
            .spawn(move || work(&inner, Some((text, images))))
        {
            Ok(worker) => worker,
            Err(e) => {
                rollback(&self.inner);
                return Err(ControlError::new(e.to_string()));
            }
        };
        *self.inner.worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(worker);
        Ok("started".into())
    }

    fn record_stop_audit(&self, job_id: &str, result: &str) -> Result<(), ApiError> {
        let audit = json!({
            "job_id": job_id,
            "session_id": self.inner.dir.file_name().unwrap_or_default().to_string_lossy(),
            "at": now_s(),
            "action": "stop_requested",
            "result": result,
        });
        let result = (|| -> std::io::Result<()> {
            use std::io::Write;
            std::fs::create_dir_all(self.inner.dir.join(".state"))?;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.inner.dir.join(".state").join("jobs.audit.jsonl"))?;
            let line = serde_json::to_string(&audit).map_err(std::io::Error::other)?;
            writeln!(file, "{line}")?;
            file.sync_data()
        })();
        result
            .map_err(|error| ApiError::new(500, format!("Could not record stop request: {error}")))
    }

    pub(crate) fn stop_job(&self, job_id: &str) -> Result<Map<String, Value>, ApiError> {
        let initial = {
            let state = self.inner.state();
            let Some(job) = state
                .jobs
                .iter()
                .find(|job| job.get("job_id").and_then(Value::as_str) == Some(job_id))
            else {
                return Err(ApiError::new(404, "No such job in this session."));
            };
            job.clone()
        };
        let current = initial
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if matches!(current, "completed" | "failed" | "cancelled" | "unknown") {
            self.record_stop_audit(job_id, "already_terminal")?;
            return Ok(initial);
        }
        if initial.get("stop_capability") != Some(&Value::Bool(true)) {
            self.record_stop_audit(job_id, "rejected_not_stoppable")?;
            return Err(ApiError::new(409, "This job cannot be stopped safely."));
        }
        let initial_stop = current == "stopping";
        self.record_stop_audit(
            job_id,
            if initial_stop {
                "already_stopping"
            } else {
                "requested"
            },
        )?;

        let (revision, job, should_cancel) = {
            let mut state = self.inner.state();
            let Some(index) = state
                .jobs
                .iter()
                .position(|job| job.get("job_id").and_then(Value::as_str) == Some(job_id))
            else {
                return Err(ApiError::new(404, "No such job in this session."));
            };
            let job = &mut state.jobs[index];
            let current = job
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if matches!(current, "completed" | "failed" | "cancelled" | "unknown") {
                return Ok(job.clone());
            }
            if job.get("stop_capability") != Some(&Value::Bool(true)) {
                return Err(ApiError::new(409, "This job cannot be stopped safely."));
            }
            let already_stopping = current == "stopping";
            if already_stopping {
                return Ok(job.clone());
            }
            job.insert("state".into(), json!("stopping"));
            let job = job.clone();
            state.jobs_revision = state.jobs_revision.saturating_add(1);
            let revision = state.jobs_revision;
            if let Some(job) = state
                .jobs
                .iter_mut()
                .find(|entry| entry.get("job_id").and_then(Value::as_str) == Some(job_id))
            {
                job.insert("revision".into(), json!(revision));
            }
            let job = state
                .jobs
                .iter()
                .find(|entry| entry.get("job_id").and_then(Value::as_str) == Some(job_id))
                .cloned()
                .unwrap_or(job);
            save_jobs(&self.inner.dir, revision, &state.jobs);
            (revision, job, !already_stopping)
        };
        self.inner.emit(obj(
            json!({"type":"jobs_updated","revision":revision,"upsert":[job],"remove":[]}),
        ));
        if should_cancel && !self.inner.shared.cancel_call(job_id) {
            // The tool may have completed between projection and cancellation. Preserve
            // a terminal event that already won the race; otherwise state is unknown.
            if let Some(job) = self
                .inner
                .state()
                .jobs
                .iter()
                .find(|entry| entry.get("job_id").and_then(Value::as_str) == Some(job_id))
                .filter(|entry| {
                    matches!(
                        entry.get("state").and_then(Value::as_str),
                        Some("completed" | "failed" | "cancelled" | "unknown")
                    )
                })
                .cloned()
            {
                return Ok(job);
            }
            let (revision, unknown) =
                {
                    let mut state = self.inner.state();
                    let Some(index) = state.jobs.iter().position(|entry| {
                        entry.get("job_id").and_then(Value::as_str) == Some(job_id)
                    }) else {
                        return Err(ApiError::new(404, "No such job in this session."));
                    };
                    state.jobs[index].insert("state".into(), json!("unknown"));
                    state.jobs[index].insert("stop_capability".into(), json!(false));
                    state.jobs[index].insert("ended_at".into(), json!(now_s()));
                    state.jobs_revision = state.jobs_revision.saturating_add(1);
                    let revision = state.jobs_revision;
                    state.jobs[index].insert("revision".into(), json!(revision));
                    let unknown = state.jobs[index].clone();
                    save_jobs(&self.inner.dir, revision, &state.jobs);
                    (revision, unknown)
                };
            self.inner.emit(obj(
                json!({"type":"jobs_updated","revision":revision,"upsert":[unknown],"remove":[]}),
            ));
            return Err(ApiError::code(
                409,
                "The job owner no longer confirms a stoppable call; its state is unknown.",
                "job_owner_lost",
            ));
        }
        Ok(job)
    }

    pub fn interrupt(&self) {
        {
            let (shell, cancel) = {
                let state = self.inner.state();
                (state.shell_proc.clone(), state.shell_cancel.clone())
            };
            if let Some(cancel) = &cancel {
                cancel.store(true, Ordering::SeqCst);
            }
            if let Some(shell) = shell {
                if let Some(proc) = shell.first() {
                    inputs::stop_shell(proc);
                }
                return;
            }
        }
        let first = {
            let mut state = self.inner.state();
            if !state.busy {
                return;
            }
            let first = !state.stopping;
            state.stopping = true;
            first
        };
        if first {
            self.inner.emit(obj(json!({"type": "stopping"})));
        }
        self.inner.shared.cancel();
    }

    /// An image the model shows in a reply (`![...](path)`): read for the page, but only
    /// an image (by its bytes), and only from the working directory, its Git worktrees,
    /// the session or the temp directories, so a reply cannot put an unrelated file of
    /// the machine on the page.
    pub fn image_file(&self, raw: &str) -> Result<(Vec<u8>, String), ApiError> {
        const IMAGE_FILE_MAX: u64 = 20_000_000;
        let cfg = self.inner.agent_cfg();
        let workdir = cfg
            .get("workdir")
            .and_then(Value::as_str)
            .filter(|w| !w.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.inner.cwd.clone());
        let workdir = resolve(&expand_user(&workdir));
        let path = expand_user(Path::new(raw.strip_prefix("file://").unwrap_or(raw)));
        let path = resolve(&if path.is_absolute() {
            path
        } else {
            workdir.join(path)
        });
        let roots = [
            workdir,
            resolve(&self.inner.dir),
            resolve(&std::env::temp_dir()),
            resolve(Path::new("/tmp")),
        ];
        if !path.is_file()
            || (!roots.iter().any(|root| path.starts_with(root))
                && !crate::repo_ops::in_related_worktree(&roots[0], &path))
        {
            return Err(ApiError::new(404, "No such image here."));
        }
        if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > IMAGE_FILE_MAX {
            return Err(ApiError::new(413, "The image is too large to show."));
        }
        let data = std::fs::read(&path).map_err(|_| ApiError::new(404, "No such image here."))?;
        let kind = providers::image_mime(&data);
        if kind.is_empty() {
            return Err(ApiError::new(404, "That is not an image."));
        }
        Ok((data, kind.to_string()))
    }
}

// ---- the web interface's surface (state/configure/undo/rewind/shell/context) -------------- //

/// One item of the transcript for the context view: what it is, how big, and how it starts.
/// The three APIs keep different shapes; this reads all of them.
pub fn item_summary(item: &Value) -> Map<String, Value> {
    // len(json.dumps(item, ensure_ascii=False))
    let size = py_json_len(item);
    let mut kind = "note";
    let mut texts: Vec<String> = Vec::new();
    if let Some(item) = item.as_object() {
        let role = item.get("role").and_then(Value::as_str).unwrap_or_default();
        let typ = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let content = item.get("content");
        let blocks: Vec<&Map<String, Value>> = content
            .and_then(Value::as_array)
            .map(|blocks| blocks.iter().filter_map(Value::as_object).collect())
            .unwrap_or_default();
        let types: Vec<&str> = blocks
            .iter()
            .filter_map(|b| b.get("type").and_then(Value::as_str))
            .collect();
        if typ == "reasoning"
            || (types
                .iter()
                .any(|t| matches!(*t, "thinking" | "redacted_thinking"))
                && !types.iter().any(|t| matches!(*t, "text" | "tool_use")))
        {
            kind = "reasoning";
        } else if typ == "function_call"
            || (role == "assistant"
                && (truthy(item.get("tool_calls")) || types.contains(&"tool_use")))
        {
            kind = "call";
        } else if typ == "function_call_output" || role == "tool" || types.contains(&"tool_result")
        {
            kind = "result";
        } else if role == "user" {
            kind = "user";
        } else if role == "assistant" {
            kind = "assistant";
        }
        if let Some(Value::String(text)) = content {
            texts.push(text.clone());
        }
        for block in &blocks {
            let command = block
                .get("input")
                .and_then(Value::as_object)
                .and_then(|input| input.get("command"));
            let text = [block.get("text"), block.get("content"), command]
                .into_iter()
                .flatten()
                .find(|v| truthy(Some(v)));
            texts.push(py_str(text));
        }
        texts.push(py_str(item.get("output")));
        if let Some(summary) = item.get("summary").and_then(Value::as_array) {
            for part in summary.iter().filter_map(Value::as_object) {
                texts.push(py_str(part.get("text")));
            }
        }
        if typ == "function_call" {
            let arguments = py_str(item.get("arguments"));
            let arguments = if arguments.is_empty() {
                "{}".to_string()
            } else {
                arguments
            };
            match serde_json::from_str::<Value>(&arguments) {
                Ok(parsed) => {
                    let command = parsed
                        .as_object()
                        .and_then(|o| o.get("command"))
                        .filter(|v| truthy(Some(v)));
                    texts.push(match command {
                        Some(command) => py_str(Some(command)),
                        None => py_str(item.get("arguments")),
                    });
                }
                Err(_) => texts.push(py_str(item.get("arguments"))),
            }
        }
        if let Some(calls) = item.get("tool_calls").and_then(Value::as_array) {
            for call in calls.iter().filter_map(Value::as_object) {
                texts.push(py_str(
                    call.get("function")
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("arguments")),
                ));
            }
        }
    }
    let dumped = item.to_string();
    let images = if size < 5_000_000 {
        dumped.matches("\"input_image\"").count() + dumped.matches("\"image\"").count()
    } else {
        0
    };
    let preview: String = texts
        .iter()
        .filter(|t| !t.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect();
    if kind == "user" && preview.starts_with("[harness]") {
        kind = "note";
    }
    obj(json!({
        "kind": kind, "chars": size, "preview": preview, "images": images,
    }))
}

fn py_json_len(value: &Value) -> usize {
    // json.dumps(value, ensure_ascii=False) with default separators, counted in characters.
    match value {
        Value::Null => 4,
        Value::Bool(b) => b.to_string().len(),
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => serde_json::to_string(s)
            .map(|text| text.chars().count())
            .unwrap_or(0),
        Value::Array(items) => {
            2 + items.iter().map(py_json_len).sum::<usize>() + items.len().saturating_sub(1) * 2
        }
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| py_json_len(&Value::String(k.clone())) + 2 + py_json_len(v))
                .sum::<usize>()
                + map.len().saturating_sub(1) * 2
        }
    }
}

impl Inner {
    fn agent_meta(&self) -> Map<String, Value> {
        match self.agent.try_lock() {
            Ok(agent) => agent.meta.clone(),
            Err(_) => crate::osutil::read_text(&self.dir.join(".state").join("meta.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
        }
    }

    fn items_len(&self) -> usize {
        match self.agent.try_lock() {
            Ok(agent) => agent.items_len(),
            // Busy: count by streaming instead of parsing the whole
            // transcript into a value tree on every state poll.
            Err(_) => session::transcript_items_len(&self.dir),
        }
    }

    /// The handoff shape interfaces read: the last recorded outcome,
    /// with pending_model always reflecting the live pending map (a
    /// next-boundary choice made during an apply) and a synthesized
    /// applied/pending status before the first configure.
    fn handoff_view(&self, cfg: &Map<String, Value>) -> Value {
        let (stored, pending_model) = {
            let state = self.state();
            (state.handoff.clone(), state.pending_model())
        };
        let mut handoff = match stored {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        let problem = handoff.get("problem").cloned().unwrap_or(Value::Null);
        let status = handoff
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let status = match (status.as_str(), pending_model.is_some()) {
            ("recovery-required" | "refused", _) => status,
            (_, true) => "pending".to_string(),
            ("pending", false) if problem.is_null() => "applied".to_string(),
            ("", false) => "applied".to_string(),
            _ => status,
        };
        handoff.insert("status".into(), json!(status));
        if handoff.get("applied_model").is_none_or(|v| v.is_null()) {
            handoff.insert(
                "applied_model".into(),
                cfg.get("model").cloned().unwrap_or(Value::Null),
            );
        }
        handoff.insert("pending_model".into(), json!(pending_model));
        handoff.entry("problem".to_string()).or_insert(Value::Null);
        Value::Object(handoff)
    }

    /// What an interface shows around the conversation: the model, the context, the cost.
    fn state_map(&self) -> Map<String, Value> {
        let cfg = self.agent_cfg();
        let meta = self.agent_meta();
        let info = session::info(&self.dir);
        let (
            queued,
            waiting,
            busy,
            stopping,
            retry,
            transport_notice,
            elsewhere,
            asked_at,
            elsewhere_since,
            suggestion_turn,
            pending,
            lifecycle,
            plan,
            phase_since,
            last_progress_at,
            progress_source,
            active_tools,
            jobs,
            jobs_revision,
            last_turn_result,
            doing,
        ) = {
            let state = self.state();
            (
                state.queued.clone(),
                state.waiting.clone(),
                state.busy,
                state.stopping,
                state.retry.clone(),
                state.transport_notice.clone(),
                state.elsewhere,
                state.asked_at,
                state.elsewhere_since,
                state.suggestion_turn.clone(),
                state.pending.clone(),
                state.lifecycle,
                state.plan.clone(),
                state.phase_since,
                state.last_progress_at,
                state.progress_source.clone(),
                state.active_tools.values().cloned().collect::<Vec<_>>(),
                state.jobs.clone(),
                state.jobs_revision,
                state.last_turn_result.clone(),
                state.doing.clone(),
            )
        };
        let phase = if busy {
            doing
                .as_ref()
                .and_then(|d| d.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("thinking")
        } else {
            "idle"
        };
        let phase_since = if busy {
            phase_since.or_else(|| (asked_at > 0.0).then_some(asked_at))
        } else {
            None
        };
        let activity = json!({"phase":phase, "phase_since":phase_since,
            "last_progress_at":last_progress_at, "progress_source":progress_source,
            "active_tools":active_tools,
            "retry": retry.as_ref().map(|r| Value::Object(r.clone())).unwrap_or(Value::Null)});
        let provider = {
            let name = py_str(cfg.get("provider"));
            if name.is_empty() {
                providers::RESPONSES.to_string()
            } else {
                name
            }
        };
        let handoff = self.handoff_view(&cfg);
        let mut result = obj(json!({
            "id": self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            "title": info.get("title").cloned().filter(|v| truthy(Some(v))).unwrap_or(json!("")),
            "cwd": self.cwd.to_string_lossy(),
            "busy": busy,
            "lifecycle": lifecycle.as_str(),
            "handoff": handoff,
            "project": session::project_path(&info).unwrap_or(Value::Null),
            "stopping": stopping,
            "retry": retry.map(Value::Object).unwrap_or(Value::Null),
            "activity": activity,
            "jobs": {"revision": jobs_revision, "items": jobs},
            "last_turn": last_turn_result.map(Value::Object).unwrap_or(Value::Null),
            "transport_notice": transport_notice.map(Value::Object).unwrap_or(Value::Null),
            "elsewhere": elsewhere && !busy,
            "pinned": truthy(info.get("pinned")),
            "archived": truthy(info.get("archived")),
            "image_max_bytes": attachments::budget(&cfg),
            "model": cfg.get("model").cloned().unwrap_or(Value::Null),
            "reasoning_effort": cfg.get("reasoning_effort").cloned().unwrap_or(Value::Null),
            // Efforts of the model in effect, not the pending one: the
            // pending choice is not applied until the boundary.
            "efforts": session::model_efforts(&cfg, cfg.get("model").and_then(Value::as_str)),
            "compaction": cfg.get("compaction").cloned().unwrap_or(Value::Null),
            "judge": cfg.get("judge").cloned().unwrap_or(Value::Null),
            "memory": cfg.get("memory").cloned().unwrap_or(Value::Null),
            "progress_updates": cfg.get("progress_updates") == Some(&Value::Bool(true)),
            "next_question": cfg.get("next_question") == Some(&Value::Bool(true)),
            "suggestion_turn": suggestion_turn,
            "provider": provider,
            "models_scope": present::models_scope(&cfg),
            // Which saved connection it runs on: the picker keeps recent and favorite
            // models per connection.
            "connection": cfg.get("connection_id").cloned()
                .filter(|v| truthy(Some(v))).unwrap_or(json!("current")),
            "account": self.account(&cfg, &meta),
            "service": present::service_text(&cfg, &py_str(meta.get("auth"))),
            "context_tokens": meta.get("last_context_tokens").cloned()
                .filter(|v| truthy(Some(v))).unwrap_or(json!(0)),
            "context_window": cfg.get("context_window").cloned().unwrap_or(Value::Null),
            "context_snapshot": projected_context_snapshot(&meta, &cfg),
            "context_share": present::context_share(&cfg, &meta),
            "cost": present::cost_text_meta(&meta, false),
            "model_calls": meta.get("model_calls").cloned().unwrap_or(json!(0)),
            "since": if busy { json!(asked_at) }
                else if elsewhere { elsewhere_since.map(|at| json!(at)).unwrap_or(Value::Null) }
                else { Value::Null },
            "steer": self.steerable(&cfg),
            "commands": meta.get("bash_calls").cloned().unwrap_or(json!(0)),
            "items": self.items_len(),
            "undo_off": self.snaps.disabled(),
            "queued": queued,
            "queued_messages": waiting,
            "pending": pending,
        }));
        result.extend(plan);
        result
    }

    fn steerable(&self, cfg: &Map<String, Value>) -> bool {
        // providers.Responses.steerable(agent), from the config when the worker holds
        // the agent.
        if let Ok(agent) = self.agent.try_lock() {
            return providers::Responses::steerable(&agent);
        }
        let setting = cfg.get("mid_turn_steering");
        if setting == Some(&Value::Bool(false)) || setting.and_then(Value::as_str) == Some("off") {
            return false;
        }
        if setting == Some(&Value::Bool(true)) || setting.and_then(Value::as_str) == Some("on") {
            return true;
        }
        let base = py_str(cfg.get("api_base"));
        let host = base
            .split("://")
            .nth(1)
            .unwrap_or_default()
            .split(['/', ':'])
            .next()
            .unwrap_or_default();
        let model = py_str(cfg.get("model"));
        let slug = model.rsplit('/').next().unwrap_or_default().to_lowercase();
        host == "api.openai.com" && slug.starts_with("gpt-6")
    }

    /// How this session signs its requests, in the page's words: the terminal's commands
    /// are not where a person in the browser signs in, and a service of its own address
    /// that needs no key is not "not signed in".
    fn account(&self, cfg: &Map<String, Value>, meta: &Map<String, Value>) -> String {
        let text = present::plan_text(cfg, meta);
        let problem = session::credentials_problem(cfg).ok().flatten();
        if problem.is_none()
            && (text.starts_with("Not signed in")
                || text.ends_with("no API key")
                || text.ends_with(present::NAME_A_KEY))
        {
            let base = py_str(cfg.get("api_base"));
            return format!(
                "Using {}",
                if base.is_empty() {
                    "the configured service".to_string()
                } else {
                    base
                }
            );
        }
        text.replace("/login, or set", "sign in under Settings, or set")
            .replace(
                "no key: freehand login anthropic",
                "no key: add one under Settings",
            )
    }

    fn idle(&self) -> Result<(), ControlError> {
        let state = self.state();
        if state.busy {
            return Err(ControlError::new("This waits until the model is done."));
        }
        if state.lifecycle == Lifecycle::RecoveryRequired {
            return Err(ControlError::new(
                "A committed model switch needs recovery first; switch the model to recover.",
            ));
        }
        Ok(())
    }

    fn wait_snapshot(&self) {
        if let Some(snap) = self.state().last_snap.clone() {
            snap.wait();
        }
    }

    fn snapshot_pending(&self) -> bool {
        self.state()
            .last_snap
            .as_ref()
            .is_some_and(|snap| !snap.is_set())
    }

    fn notes_push(&self, note: String) {
        if let Ok(mut agent) = self.agent.try_lock() {
            agent.notes.push(note);
        }
    }

    fn outcome(&self) -> ConfigureOutcome {
        ConfigureOutcome {
            handoff: self.handoff_view(&self.agent_cfg()),
        }
    }

    /// Record a refused model/effort configure in state, so the refusal
    /// is readable from state/SSE as well as from the Err text. A
    /// recovery-required state keeps its own problem: a refused effort
    /// must not mask the committed switch that needs recovery.
    fn record_refused(&self, message: &str) {
        let mut state = self.state();
        if state.lifecycle == Lifecycle::RecoveryRequired {
            return;
        }
        // applied_model stays null in storage; handoff_view fills the
        // model in effect at read time (no stale snapshot race).
        state.handoff = json!({
            "status": "refused",
            "applied_model": Value::Null,
            "pending_model": state.pending_model(),
            "problem": {"message": message},
        });
    }

    /// One non-model config key, applied now: config.json, the agent's
    /// cfg, and the saved preference, as configure always did.
    fn apply_config_key(&self, key: &str, value: Value) -> Result<(), String> {
        let mut changes = Map::new();
        changes.insert(key.to_string(), value.clone());
        let mut cfg: Map<String, Value> = crate::osutil::read_text(&self.dir.join("config.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        cfg.extend(changes.clone());
        let _ = session::_atomic_write_json(&self.dir.join("config.json"), &Value::Object(cfg));
        {
            let mut agent = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            agent.cfg.extend(changes);
            if key == "progress_updates" {
                agent.load_prompt();
            }
        }
        self.mine();
        if matches!(key, "model" | "reasoning_effort") {
            let _ = session::save_session_setting(&self.agent_cfg(), key, value);
        } else {
            let _ = session::save_setting(key, value);
        }
        Ok(())
    }

    /// Apply one batch of configuration at a boundary. Model and effort
    /// merge into a single lossless switch, model first: on refusal the
    /// target effort is dropped with the problem, never applied to the
    /// old model. Other keys apply independently — one failure is
    /// collected as a problem and the rest still apply (failed keys are
    /// not re-pended, so the finisher cannot loop on them).
    fn apply_entries(&self, mut entries: Map<String, Value>) -> ApplyResult {
        let mut problems: Vec<String> = Vec::new();
        let mut recovery = false;
        let model = entries.shift_remove("model");
        let effort = entries.shift_remove("reasoning_effort");
        if let Some(model) = model {
            let model = model.as_str().unwrap_or_default().to_string();
            let outcome = {
                let mut agent = self.agent.lock().unwrap_or_else(|e| e.into_inner());
                session::switch_session_model(&mut agent, &model, effort)
            };
            match outcome {
                Ok(outcome) => {
                    self.mine(); // a switch is journaled
                    self.state().handoff = outcome.to_json();
                }
                Err(message) => {
                    recovery = message.starts_with("recovery-required:");
                    let applied = self
                        .agent_cfg()
                        .get("model")
                        .cloned()
                        .unwrap_or(Value::Null);
                    let mut state = self.state();
                    state.handoff = json!({
                        "status": if recovery { "recovery-required" } else { "refused" },
                        "applied_model": applied,
                        "pending_model": state.pending_model(),
                        "problem": {"message": message.clone()},
                    });
                    problems.push(message);
                }
            }
        } else if let Some(effort) = effort {
            // Effort alone lands on the model in effect, fitted to it.
            let fitted =
                session::fit_effort(&effort, &session::model_efforts(&self.agent_cfg(), None));
            match self.apply_config_key("reasoning_effort", fitted) {
                Ok(()) => {
                    let applied = self
                        .agent_cfg()
                        .get("model")
                        .cloned()
                        .unwrap_or(Value::Null);
                    let mut state = self.state();
                    if state.lifecycle != Lifecycle::RecoveryRequired {
                        state.handoff = json!({
                            "status": "applied",
                            "applied_model": applied,
                            "pending_model": state.pending_model(),
                            "problem": Value::Null,
                        });
                    }
                }
                Err(message) => problems.push(message),
            }
        }
        for (key, value) in entries {
            if let Err(message) = self.apply_config_key(&key, value) {
                problems.push(message);
            }
        }
        ApplyResult {
            problem: if problems.is_empty() {
                None
            } else {
                Some(problems.join("; "))
            },
            recovery,
        }
    }

    /// The configuration chosen while the turn ran, applied at the
    /// boundary the finisher holds (ApplyingPending, still busy).
    fn apply_pending(&self) -> ApplyResult {
        let pending = std::mem::take(&mut self.state().pending);
        if pending.is_empty() {
            return ApplyResult::default();
        }
        self.apply_entries(pending)
    }

    /// After an idle configure's reservation applied its entries: hand
    /// whatever queued meanwhile (sends, next-boundary pending) to a
    /// finisher worker, or publish Idle/RecoveryRequired. The boundary
    /// check and the publish are one critical section, so nothing that
    /// queued during the apply is orphaned.
    fn drain_after_reservation(&self, recovery: bool) {
        let Some(inner) = self.weak().upgrade() else {
            let mut state = self.state();
            state.set_lifecycle(if recovery {
                Lifecycle::RecoveryRequired
            } else {
                Lifecycle::Idle
            });
            return;
        };
        match boundary(&inner, recovery, false) {
            Boundary::Finish(finish) => emit_returned(&inner, &finish),
            Boundary::Run(text, images, mode) => {
                emit_queued_user(&inner, &text, &images, mode);
                spawn_work(&inner, Some((text, images)), recovery);
            }
            Boundary::ApplyAgain => spawn_work(&inner, None, recovery),
        }
    }

    /// The model or the reasoning effort of this session (and, like /model, of new ones),
    /// or another setting. Chosen while the model works (Running) or the
    /// finisher applies (ApplyingPending), it lands in pending — same
    /// key overwriting, so choosing B then C applies only C — and is set
    /// at the next boundary: a turn does not change model halfway.
    /// Idle, it reserves ApplyingPending and applies now, merging a
    /// pending effort into a model switch (or a pending model into an
    /// effort choice) as one switch. In RecoveryRequired a model choice
    /// attempts the recovery switch; an effort alone refuses.
    fn configure(&self, key: &str, value: Value) -> Result<ConfigureOutcome, String> {
        let mut value = value;
        let refuse = |inner: &Inner, message: String| -> String {
            if matches!(key, "model" | "reasoning_effort") {
                inner.record_refused(&message);
            }
            message
        };
        if key == "reasoning_effort" {
            let model = self
                .state()
                .pending
                .get("model")
                .cloned()
                .filter(|v| truthy(Some(v)))
                .unwrap_or_else(|| {
                    self.agent_cfg()
                        .get("model")
                        .cloned()
                        .unwrap_or(Value::Null)
                });
            let offered = session::model_efforts(&self.agent_cfg(), model.as_str());
            if !offered.iter().any(|effort| json!(effort) == value) {
                return Err(refuse(
                    self,
                    if offered.is_empty() {
                        format!(
                            "The reasoning effort of {} cannot be set.",
                            py_str(Some(&model))
                        )
                    } else {
                        format!(
                            "{} takes the effort {}.",
                            py_str(Some(&model)),
                            present::efforts_text(&offered)
                        )
                    },
                ));
            }
        }
        if matches!(key, "progress_updates" | "next_question") {
            if !value.is_boolean() {
                return Err(refuse(self, format!("{key} must be true or false.")));
            }
        } else if key == "compaction" {
            value = Value::Object(compaction::validate(Some(&value)).map_err(|e| refuse(self, e))?);
        } else if key == "judge" {
            value = Value::Object(judge::validate(Some(&value)).map_err(|e| refuse(self, e))?);
        } else if key == "memory" {
            value = Value::Object(memory::validate(Some(&value)).map_err(|e| refuse(self, e))?);
        } else if !matches!(key, "model" | "reasoning_effort")
            || !value.as_str().is_some_and(|s| !s.is_empty())
        {
            return Err(refuse(self, format!("{key} cannot be set here.")));
        }
        enum Act {
            Pending,
            Apply(Map<String, Value>, bool),
        }
        let act = {
            let mut state = self.state();
            match state.lifecycle {
                Lifecycle::Running | Lifecycle::ApplyingPending => {
                    state.pending.insert(key.to_string(), value);
                    state.handoff = json!({
                        "status": "pending",
                        "applied_model": Value::Null,
                        "pending_model": state.pending_model(),
                        "problem": Value::Null,
                    });
                    Act::Pending
                }
                Lifecycle::RecoveryRequired if key == "reasoning_effort" => {
                    return Err(state
                        .handoff
                        .get("problem")
                        .and_then(|p| p.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            "recovery-required: recover the committed model switch \
                             before setting the effort"
                                .to_string()
                        }));
                }
                Lifecycle::Idle | Lifecycle::RecoveryRequired => {
                    let was_recovery = state.lifecycle == Lifecycle::RecoveryRequired;
                    state.set_lifecycle(Lifecycle::ApplyingPending);
                    let mut entries = Map::new();
                    if key == "model" {
                        if let Some(effort) = state.pending.shift_remove("reasoning_effort") {
                            entries.insert("reasoning_effort".into(), effort);
                        }
                    }
                    if key == "reasoning_effort" {
                        if let Some(model) = state.pending.shift_remove("model") {
                            entries.insert("model".into(), model);
                        }
                    }
                    entries.insert(key.to_string(), value);
                    Act::Apply(entries, was_recovery)
                }
            }
        };
        match act {
            Act::Pending => Ok(self.outcome()),
            Act::Apply(entries, was_recovery) => {
                self.suggestions.cancel(None);
                let result = self.apply_entries(entries);
                // Only a successful model switch clears recovery; any
                // other outcome leaves the committed switch unrecovered.
                let recovery = result.recovery
                    || (was_recovery && !(key == "model" && result.problem.is_none()));
                self.drain_after_reservation(recovery);
                match result.problem {
                    Some(problem) => Err(problem),
                    None => Ok(self.outcome()),
                }
            }
        }
    }
}

impl Controller {
    pub fn dir_name(&self) -> String {
        self.inner
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn cwd(&self) -> &Path {
        &self.inner.cwd
    }

    pub fn elsewhere(&self) -> bool {
        self.inner.state().elsewhere
    }

    /// How many messages the person sent as turns, without rebuilding the timeline.
    pub fn asked_count(&self) -> i64 {
        self.inner.asked_count()
    }

    /// One page of this session's history (see HistoryIndex::page).
    pub fn history_page(&self, before: &str, sent_only: bool) -> Option<Map<String, Value>> {
        self.inner
            .history_index
            .page(&self.inner.dir, before, sent_only)
    }

    pub fn asked_at(&self) -> f64 {
        self.inner.state().asked_at
    }

    pub fn elsewhere_since(&self) -> Option<f64> {
        self.inner.state().elsewhere_since
    }

    pub fn doing(&self) -> Option<Map<String, Value>> {
        self.inner.state().doing.clone()
    }

    pub fn agent_meta(&self) -> Map<String, Value> {
        self.inner.agent_meta()
    }

    pub fn listeners_count(&self) -> usize {
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn seq(&self) -> i64 {
        self.inner.state().seq
    }

    pub fn emit(&self, event: Map<String, Value>) {
        self.inner.emit(event);
    }

    /// Events emitted after *last_seq* when still in the ring buffer, or None if the gap
    /// is too old.
    /// The history a page opens with, plus the reply being streamed (`said`)
    /// and the event cursor (`seq`) it pairs with (upstream 4eab151). A reply
    /// can move from the live buffer to the journal while the page is being
    /// read; retry that handoff, not every text delta, and never hold the
    /// stream lock during disk I/O. None after three moving reads.
    pub fn opening_history(&self, recent: bool) -> Option<Map<String, Value>> {
        for _ in 0..3 {
            let size = self.inner.journal_size();
            let mut page = if recent {
                self.history_page("", false)?
            } else {
                obj(json!({"history": history(&self.inner.dir)}))
            };
            let elapsed = session_elapsed(&self.inner.dir);
            if let Some(snapshot) = self.inner.opening_said(size) {
                if let Some(user) = snapshot.pending_user {
                    if let Some(rows) = page.get_mut("history").and_then(Value::as_array_mut) {
                        rows.push(Value::Object(user));
                    }
                }
                page.extend(snapshot.plan);
                page.insert("said".into(), json!(snapshot.said));
                page.insert("seq".into(), json!(snapshot.seq));
                page.insert("boot".into(), json!(self.inner.shared.boot()));
                if let Some(elapsed) = elapsed {
                    page.insert("session_elapsed".into(), elapsed);
                }
                page.insert("thought_traces".into(), json!(snapshot.thoughts));
                return Some(page);
            }
        }
        None
    }

    /// `opening_history` for the streamed full-history reply: *write* renders
    /// the history (into the caller's buffer, which it truncates first on a
    /// retry) and the (said, seq) to append comes back.
    pub fn opening_streamed(
        &self,
        write: &mut dyn FnMut(&Path),
    ) -> Option<(String, i64, Map<String, Value>)> {
        for _ in 0..3 {
            let size = self.inner.journal_size();
            write(&self.inner.dir);
            if let Some(snapshot) = self.inner.opening_said(size) {
                return Some((snapshot.said, snapshot.seq, snapshot.plan));
            }
        }
        None
    }

    fn replay_locked(state: &State, last_seq: i64) -> Option<Vec<Map<String, Value>>> {
        if last_seq < 0 || last_seq > state.seq {
            return None;
        }
        if last_seq == state.seq {
            return Some(Vec::new());
        }
        if state
            .buffer
            .front()
            .is_none_or(|first| py_int(first.get("seq")) > last_seq + 1)
        {
            return None;
        }
        Some(
            state
                .buffer
                .iter()
                .filter(|event| py_int(event.get("seq")) > last_seq)
                .cloned()
                .collect(),
        )
    }

    pub fn replay_after(&self, last_seq: i64) -> Option<Vec<Map<String, Value>>> {
        Self::replay_locked(&self.inner.state(), last_seq)
    }

    /// Subscribe and replay atomically (upstream 4eab151): the missed events
    /// after *after*, the listener id, and the seq at subscription, with no
    /// event able to slip between the replay and the subscription.
    pub fn subscribe(&self, after: Option<i64>, listener: Listener) -> Subscription {
        let _dispatch = self
            .inner
            .dispatch
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let state = self.inner.state();
        let missed = after.and_then(|after| Self::replay_locked(&state, after));
        let seq = state.seq;
        let mut next = self
            .inner
            .next_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *next += 1;
        let id = *next;
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, Arc::new(listener)));
        (id, missed, seq, state.plan.clone())
    }

    pub(crate) fn boot(&self) -> &str {
        self.inner.shared.boot()
    }

    pub fn state(&self) -> Map<String, Value> {
        self.inner.state_map()
    }

    pub fn idle(&self) -> Result<(), ControlError> {
        self.inner.idle()
    }

    pub fn suggest(&self, turn: &str, cancel: bool) -> Map<String, Value> {
        let inner = &self.inner;
        let (suggestion_turn, closed, busy, elsewhere) = {
            let state = inner.state();
            (
                state.suggestion_turn.clone(),
                state.closed,
                state.busy,
                state.elsewhere,
            )
        };
        if turn.is_empty() || suggestion_turn.as_deref() != Some(turn) {
            return obj(json!({"turn": turn, "status": "stale", "text": ""}));
        }
        if cancel {
            inner.suggestions.cancel(Some(turn));
            return obj(json!({"turn": turn, "status": "cancelled", "text": ""}));
        }
        if closed
            || busy
            || elsewhere
            || inner.agent_cfg().get("next_question") != Some(&Value::Bool(true))
        {
            return obj(json!({"turn": turn, "status": "disabled", "text": ""}));
        }
        let entries: Vec<Value> = history(&inner.dir).into_iter().map(Value::Object).collect();
        inner
            .suggestions
            .request(turn, &inner.agent_cfg(), &entries)
            .unwrap_or_else(|_| obj(json!({"turn": turn, "status": "failed", "text": ""})))
    }

    pub fn unqueue(&self, text: &str, queue_id: &str) -> Result<(), ControlError> {
        let inner = &self.inner;
        let mut text = text.to_string();
        let entry = {
            let state = inner.state();
            if queue_id.is_empty() {
                None
            } else {
                state
                    .waiting
                    .iter()
                    .find(|e| e.get("id").and_then(Value::as_str) == Some(queue_id))
                    .cloned()
            }
        };
        if !queue_id.is_empty() && entry.is_none() {
            return Err(ControlError::new("The model has read it already."));
        }
        if let Some(entry) = &entry {
            text = py_str(entry.get("text"));
        }
        if entry.is_none()
            || entry
                .as_ref()
                .is_some_and(|e| e.get("mode").and_then(Value::as_str) == Some("queue"))
        {
            let removed = {
                let mut state = inner.state();
                let deferred: Vec<Map<String, Value>> = state
                    .waiting
                    .iter()
                    .filter(|e| e.get("mode").and_then(Value::as_str) == Some("queue"))
                    .cloned()
                    .collect();
                let index = (0..state.deferred.len()).rev().find(|&i| {
                    if queue_id.is_empty() {
                        state.deferred[i].0 == text
                    } else {
                        deferred
                            .get(i)
                            .and_then(|e| e.get("id"))
                            .and_then(Value::as_str)
                            == Some(queue_id)
                    }
                });
                index.map(|index| {
                    state.deferred.remove(index);
                    let removed = deferred.get(index).cloned();
                    if let Some(removed) = &removed {
                        state.waiting.retain(|e| e != removed);
                    }
                    if let Some(at) = state.queued.iter().position(|q| q == &text) {
                        state.queued.remove(at);
                    }
                    removed
                })
            };
            if let Some(removed) = removed {
                let mut event = obj(json!({
                    "type": "unqueued", "text": text,
                    "queue_id": removed.as_ref()
                        .and_then(|e| e.get("id").cloned()).unwrap_or(Value::Null),
                }));
                event.insert("state".into(), Value::Object(inner.state_map()));
                inner.emit(event);
                return Ok(());
            }
        }
        if let Some(entry) = &entry {
            let matches: Vec<Map<String, Value>> = inner
                .state()
                .waiting
                .iter()
                .filter(|e| {
                    e.get("mode").and_then(Value::as_str) == Some("steer")
                        && e.get("text").and_then(Value::as_str) == Some(text.as_str())
                })
                .cloned()
                .collect();
            if matches.last() != Some(entry) {
                return Err(ControlError::new(
                    "Take back the newest matching message first.",
                ));
            }
        }
        if !inner.state().queued.contains(&text) || !inner.shared.unqueue(&text) {
            return Err(ControlError::new("The model has read it already."));
        }
        // Delivery and withdrawal must not consume an identical message queued in the
        // other mode: forget_waiting also drops it from `queued`.
        let removed = {
            let mut state = inner.state();
            let index = (0..state.waiting.len()).rev().find(|&i| {
                state.waiting[i].get("text").and_then(Value::as_str) == Some(text.as_str())
                    && state.waiting[i].get("mode").and_then(Value::as_str) == Some("steer")
            });
            let removed = index.map(|i| state.waiting.remove(i));
            if removed.is_some() {
                if let Some(at) = state.queued.iter().position(|q| q == &text) {
                    state.queued.remove(at);
                }
            }
            removed
        };
        let mut event = obj(json!({
            "type": "unqueued", "text": text,
            "queue_id": removed.as_ref()
                .and_then(|e| e.get("id").cloned()).unwrap_or(Value::Null),
        }));
        event.insert("state".into(), Value::Object(inner.state_map()));
        inner.emit(event);
        Ok(())
    }

    /// `!command`: run in the person's shell, in the working directory; the model gets the
    /// output with the next message unless *share* is off. The words the model reads are
    /// the terminal interface's.
    pub fn shell(&self, command: &str, share: bool) -> Result<Map<String, Value>, ControlError> {
        let inner = &self.inner;
        let command = command.trim().to_string();
        if command.is_empty() {
            return Err(ControlError::new("There is no command."));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let state = inner.state();
            if state.shell_proc.is_some() {
                return Err(ControlError::new(
                    "A shell command is already running. Stop it before starting another.",
                ));
            }
            drop(state);
            inner.invalidate_suggestion(true);
            let mut state = inner.state();
            state.shell_proc = Some(Vec::new());
            state.shell_cancel = Some(Arc::clone(&cancel));
        }
        let started = {
            let weak = inner.weak();
            let cancel = Arc::clone(&cancel);
            move |proc: inputs::ShellProcess| {
                if let Some(inner) = weak.upgrade() {
                    if let Some(box_) = inner.state().shell_proc.as_mut() {
                        box_.push(proc.clone());
                    }
                }
                if cancel.load(Ordering::SeqCst) {
                    inputs::stop_shell(&proc);
                }
            }
        };
        inner.emit(obj(json!({"type": "shell_start", "command": command})));
        let max_chars = {
            let value = py_int(inner.agent_cfg().get("tool_output_max_chars"));
            if value == 0 {
                40000
            } else {
                value.max(0) as usize
            }
        };
        let result = inputs::run_shell(&command, &inner.cwd, max_chars, Some(&started), None);
        let stopped = {
            let mut state = inner.state();
            let box_ = state.shell_proc.take().unwrap_or_default();
            state.shell_cancel = None;
            box_.iter().any(inputs::stopped)
        };
        let (rc, mut output) = result.map_err(|e| ControlError::new(e.to_string()))?;
        if stopped && (rc < 0 || crate::osutil::WINDOWS) {
            output.push_str("\n[stopped]");
        }
        let mut share = share;
        if share {
            let shared = format!(
                "I ran this command myself:\n$ {command}\n{}\n[exit {rc}]",
                output.trim_end()
            );
            if inner.state().busy {
                inner.shared.queue_message(&shared, Vec::new());
            } else {
                let mut agent = inner.agent.lock().unwrap_or_else(|e| e.into_inner());
                match agent.add_user_context(&shared) {
                    Ok(()) => {
                        drop(agent);
                        inner.mine();
                    }
                    Err(AgentError::SessionBusy(_)) => {
                        // Another window runs a turn of this session: its transcript is
                        // not this one's to write now.
                        share = false;
                        inner.state().elsewhere = true;
                    }
                    Err(exc) => return Err(ControlError::new(exc.to_string())),
                }
            }
        }
        let event = obj(json!({
            "type": "shell", "command": command, "rc": rc,
            "output": clip(output.trim_end_matches('\n'), OUTPUT_MAX), "shared": share,
        }));
        inner.emit(event.clone());
        Ok(event)
    }

    /// A diff of the working directory: between two checkpoints of a turn, or (with
    /// neither) since the person's last message, which is what undo() would put back.
    pub fn changes(
        &self,
        commit: Option<&str>,
        to: Option<&str>,
    ) -> Result<Map<String, Value>, ControlError> {
        let inner = &self.inner;
        inner.wait_snapshot();
        if let Some(disabled) = inner.snaps.disabled() {
            return Ok(obj(json!({
                "off": disabled, "files": [], "patch": "", "label": "",
            })));
        }
        let mut label = String::new();
        let commit = match commit {
            Some(commit) => commit.to_string(),
            None => {
                let entries = inner.snaps.entries();
                let Some(last) = entries.last() else {
                    return Ok(obj(json!({"files": [], "patch": "", "label": ""})));
                };
                label = py_str(last.get("label"));
                py_str(last.get("commit"))
            }
        };
        match inner.snaps.diff(&commit, to, 400_000, "", None) {
            Ok(mut found) => {
                found.insert("label".into(), json!(label));
                Ok(found)
            }
            Err(exc) => Err(ControlError {
                message: "The saved checkpoint for these changes could not be read, so they \
                          cannot be shown here. The Git panel still shows the folder's \
                          uncommitted changes."
                    .to_string(),
                detail: exc.to_string(),
            }),
        }
    }

    /// Put the files back as they were before the person's last message; the model is told
    /// with the next one.
    pub fn undo(&self) -> Result<Map<String, Value>, ControlError> {
        let inner = &self.inner;
        inner.idle()?;
        inner.invalidate_suggestion(true);
        inner.wait_snapshot();
        if let Some(disabled) = inner.snaps.disabled() {
            return Err(ControlError::new(disabled));
        }
        let entries = inner.snaps.entries();
        if entries.is_empty() {
            return Err(ControlError::new("Nothing to undo in this session."));
        }
        let (last, done) = match inner.snaps.undo(true, false) {
            Ok(Some(done)) => done,
            Ok(None) => (entries[entries.len() - 1].clone(), Vec::new()),
            Err(exc) => {
                return Err(ControlError::new(format!(
                    "The files could not be restored: {exc}"
                )))
            }
        };
        if !done.is_empty() {
            inner.notes_push(format!(
                "[harness] the user undid the file changes made since their message “{}”; \
                 these files are back to their earlier state: {}.",
                py_str(last.get("label")),
                listing(&done)
            ));
        }
        Ok(obj(json!({
            "label": last.get("label").cloned().unwrap_or(Value::Null),
            "files": done.iter().map(|(status, path)| json!({"status": status, "path": path}))
                .collect::<Vec<_>>(),
        })))
    }

    /// Put some of the files back as they were before the person's last message (a part of
    /// undo()); the model is told with the next message, in the words undo uses.
    pub fn revert_files(&self, paths: &[String]) -> Result<Map<String, Value>, ControlError> {
        let inner = &self.inner;
        inner.idle()?;
        inner.invalidate_suggestion(true);
        inner.wait_snapshot();
        if let Some(disabled) = inner.snaps.disabled() {
            return Err(ControlError::new(disabled));
        }
        let entries = inner.snaps.entries();
        if entries.is_empty() {
            return Err(ControlError::new(
                "There is no checkpoint to put these files back to.",
            ));
        }
        let last = entries[entries.len() - 1].clone();
        let done = inner
            .snaps
            .restore_paths(&py_str(last.get("commit")), paths)
            .map_err(|exc| ControlError::new(format!("The files could not be restored: {exc}")))?;
        if !done.is_empty() {
            inner.notes_push(format!(
                "[harness] the user undid the file changes made since their message “{}”; \
                 these files are back to their earlier state: {}.",
                py_str(last.get("label")),
                listing(&done)
            ));
        }
        Ok(obj(json!({
            "label": last.get("label").cloned().unwrap_or(Value::Null),
            "files": done.iter().map(|(status, path)| json!({"status": status, "path": path}))
                .collect::<Vec<_>>(),
        })))
    }

    fn cut_point(
        &self,
        record: Option<&Map<String, Value>>,
        text: &str,
        nth: usize,
    ) -> Result<Option<usize>, ControlError> {
        // Where the transcript goes back to: before the message's item. None when a
        // context edit took it out. A record carrying a handoff anchor
        // resolves through the authoritative history only: if the anchor
        // no longer resolves, refuse rather than guess by snippet (the
        // projection may have been re-rendered by a model switch).
        // Anchorless records keep the snippet/items location.
        if let Some(anchor) = record
            .and_then(|r| r.get("anchor"))
            .filter(|a| !a.is_null())
        {
            let cut = {
                let mut agent = self.inner.agent.lock().unwrap_or_else(|e| e.into_inner());
                agent.ensure_items();
                agent.anchor_cut(anchor)
            };
            return match cut {
                Some(cut) => Ok(Some(cut)),
                None => Err(ControlError::new(
                    "This message's place in the migrated history cannot be resolved, \
                     so the conversation cannot be cut there.",
                )),
            };
        }
        let items = {
            let mut agent = self.inner.agent.lock().unwrap_or_else(|e| e.into_inner());
            agent.ensure_items();
            agent.items.clone()
        };
        let snippet: String = text.trim().chars().take(200).collect();
        let found: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                !snippet.is_empty() && present::user_item_text(item).contains(&snippet)
            })
            .map(|(i, _)| i)
            .collect();
        if let Some(record) = record {
            let at = py_int(record.get("items")).max(0) as usize;
            if found.iter().any(|i| at <= *i && *i <= at + 2) {
                return Ok(Some(at));
            }
        }
        if found.is_empty() {
            Ok(None)
        } else {
            Ok(Some(found[nth.min(found.len() - 1)]))
        }
    }

    pub fn rewind_preview(&self, n: i64) -> Result<Map<String, Value>, ControlError> {
        let inner = &self.inner;
        inner.idle()?;
        let count = inner.asked_count();
        let records = inner.messages();
        if n < 0 || n >= count {
            return Err(ControlError::new("There is no such message to go back to."));
        }
        let at = n - (count - records.len() as i64);
        let record = if at >= 0 && (at as usize) < records.len() {
            records[at as usize].as_object().cloned()
        } else {
            None
        };
        if inner.snapshot_pending() {
            return Ok(obj(json!({
                "files": [],
                "off": "The file checkpoint is still being saved. Only the conversation will be undone.",
            })));
        }
        let commit = record
            .as_ref()
            .and_then(|r| r.get("commit"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty() && inner.snaps.has_checkpoint(c));
        if inner.snaps.disabled().is_some() || commit.is_none() {
            return Ok(obj(json!({
                "files": [],
                "off": inner.snaps.disabled()
                    .unwrap_or_else(|| "No saved file checkpoint for this message.".to_string()),
            })));
        }
        match inner
            .snaps
            .preview_restore_to(commit.expect("checked above"))
        {
            Ok(files) => Ok(obj(json!({"files": files}))),
            Err(exc) => Ok(obj(json!({"files": [], "off": exc.to_string()}))),
        }
    }

    /// Back to before the person's message number *n*: the "conversation", the "code", or
    /// "both". Returns the message's text, for the input, and the files whose changes by
    /// someone else *force* overwrote (put_back() restores them).
    pub fn rewind(
        &self,
        n: i64,
        what: &str,
        force: bool,
    ) -> Result<Map<String, Value>, ControlError> {
        let inner = &self.inner;
        inner.idle()?;
        inner.invalidate_suggestion(true);
        inner.wait_snapshot();
        let shown = inner.asked();
        if n < 0 || n as usize >= shown.len() || !matches!(what, "conversation" | "code" | "both") {
            return Err(ControlError::new("There is no such message to go back to."));
        }
        let n = n as usize;
        let records = inner.messages();
        let offset = shown.len() as i64 - records.len() as i64; // records line up with the newest
        let record = {
            let at = n as i64 - offset;
            if at >= 0 && (at as usize) < records.len() {
                records[at as usize].as_object().cloned()
            } else {
                None
            }
        };
        let firsts: Vec<String> = shown
            .iter()
            .map(|e| {
                py_str(e.get("text"))
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        let text = py_str(shown[n].get("text"));
        let nth = firsts[..n].iter().filter(|f| *f == &firsts[n]).count();
        let cut = self.cut_point(record.as_ref(), &text, nth)?;
        let mut changes: Vec<(String, String)> = Vec::new();
        if let Some(commit) = record
            .as_ref()
            .and_then(|r| r.get("commit"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
        {
            if inner.snaps.disabled().is_none() && inner.snaps.has_checkpoint(commit) {
                changes = inner.snaps.changes_since(commit).unwrap_or_default();
            }
        }
        let (code, talk) = (
            matches!(what, "code" | "both"),
            matches!(what, "conversation" | "both"),
        );
        if talk && cut.is_none() {
            return Err(ControlError::new(
                "A context edit took this message out of the transcript; only the files can go back.",
            ));
        }
        if code && !talk && changes.is_empty() {
            return Err(ControlError::new(
                "The files have not changed since this message.",
            ));
        }
        let mut overwritten: Vec<String> = Vec::new();
        if code && record.is_some() && !changes.is_empty() {
            let commit = py_str(record.as_ref().and_then(|r| r.get("commit")));
            changes = inner
                .snaps
                .restore_to(&commit, true, force)
                .map_err(|exc| {
                    ControlError::new(format!("The files could not be restored: {exc}"))
                })?;
            overwritten = inner
                .snaps
                .overwritten()
                .map(|(_, paths)| paths)
                .unwrap_or_default();
        }
        if talk {
            if let Some(cut) = cut {
                {
                    let mut agent = inner.agent.lock().unwrap_or_else(|e| e.into_inner());
                    agent.items.truncate(cut);
                    agent.save_transcript(true);
                    let mut fields = Map::new();
                    fields.insert("users".into(), json!(n));
                    agent.journal("rewind", fields);
                    agent.save_meta();
                }
                inner.reconcile_plan();
                inner.mine();
                let keep = (n as i64 - offset).max(0) as usize;
                inner.save_messages(&records[..keep.min(records.len())]);
                let mut state = inner.state();
                state.fresh = state.fresh || cut == 0;
                drop(state);
                if !code && !changes.is_empty() {
                    inner.notes_push(format!(
                        "[harness] the user rewound the conversation to before one of their \
                         messages; the files kept the changes made after it: {}.",
                        listing(&changes)
                    ));
                }
            }
        } else if code && !changes.is_empty() {
            inner.notes_push(format!(
                "[harness] the user put the files back as they were before their message \
                 “{}”: {}.",
                firsts[n].chars().take(80).collect::<String>(),
                listing(&changes)
            ));
        }
        Ok(obj(json!({
            "text": if talk { text } else { String::new() },
            "files": if code { changes.len() } else { 0 },
            "conversation": talk,
            "overwritten": overwritten,
        })))
    }

    /// Put back the person's own changes that a forced rewind overwrote; the model is told
    /// with the next message.
    pub fn put_back(&self) -> Result<Map<String, Value>, ControlError> {
        let inner = &self.inner;
        inner.idle()?;
        inner.invalidate_suggestion(true);
        inner.wait_snapshot();
        let Some((before, paths)) = inner.snaps.overwritten() else {
            return Err(ControlError::new(
                "There are no overwritten changes to put back.",
            ));
        };
        let done = inner
            .snaps
            .restore_paths(&before, &paths)
            .map_err(|exc| ControlError::new(format!("The files could not be restored: {exc}")))?;
        inner.snaps.clear_overwritten();
        if !done.is_empty() {
            inner.notes_push(format!(
                "[harness] the user put back their own changes to these files: {}.",
                listing(&done)
            ));
        }
        Ok(obj(json!({
            "files": done.iter().map(|(status, path)| json!({"status": status, "path": path}))
                .collect::<Vec<_>>(),
        })))
    }

    /// A new session holding this one up to the end of the turn the person's message
    /// number *n* started: the transcript, the journal it is shown from, the images and
    /// the file snapshots. This session is left as it is, and so are the files in the
    /// folder: both sessions work on them.
    pub fn branch(&self, n: i64) -> Result<PathBuf, ControlError> {
        let inner = &self.inner;
        inner.idle()?;
        inner.wait_snapshot();
        let shown = inner.asked();
        if n < 0 || n as usize >= shown.len() {
            return Err(ControlError::new("There is no such reply to branch from."));
        }
        let n = n as usize;
        let records = inner.messages();
        let offset = shown.len() as i64 - records.len() as i64;
        let mut items = {
            let mut agent = inner.agent.lock().unwrap_or_else(|e| e.into_inner());
            agent.ensure_items();
            agent.items.clone()
        };
        let keep = (n as i64 + 1 - offset).max(0) as usize;
        let kept: Vec<Value> = records[..keep.min(records.len())].to_vec();
        if n + 1 < shown.len() {
            // A reply before the last: cut before the next message.
            let nxt = n + 1;
            let record = {
                let at = nxt as i64 - offset;
                if at >= 0 && (at as usize) < records.len() {
                    records[at as usize].as_object().cloned()
                } else {
                    None
                }
            };
            let firsts: Vec<String> = shown
                .iter()
                .map(|e| {
                    py_str(e.get("text"))
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string()
                })
                .collect();
            let nth = firsts[..nxt].iter().filter(|f| *f == &firsts[nxt]).count();
            let cut = self
                .cut_point(record.as_ref(), &py_str(shown[nxt].get("text")), nth)?
                .ok_or_else(|| {
                    ControlError::new(
                        "A context edit took the next message out of the transcript, so the \
                         conversation cannot be cut after this reply.",
                    )
                })?;
            items.truncate(cut);
        }
        let project =
            session::project_path(&session::info(&inner.dir)).is_some_and(|v| !v.is_null());
        let d = session::create(Some(&inner.cwd), true, None, project, None, false)
            .map_err(ControlError::new)?;
        for name in ["config.json", "prompt.md", "snapshots.json"] {
            if inner.dir.join(name).exists() {
                let _ = std::fs::copy(inner.dir.join(name), d.join(name));
            }
        }
        for name in ["images", crate::imagefiles::DIRECTORY, "snapshots.git"] {
            if inner.dir.join(name).is_dir() {
                copy_tree(&inner.dir.join(name), &d.join(name));
            }
        }
        let _ = std::fs::create_dir_all(d.join("log"));
        let journal = inner.dir.join("log").join("journal.jsonl");
        if journal.exists() {
            let _ = std::fs::copy(&journal, d.join("log").join("journal.jsonl"));
        }
        if n + 1 < shown.len() {
            // What came after, taken back as a rewind takes it back.
            use std::io::Write as _;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(d.join("log").join("journal.jsonl"))
            {
                let turn = inner.agent_meta().get("turn").cloned().unwrap_or(json!(0));
                let _ = writeln!(
                    file,
                    "{}",
                    json!({
                        "ts": (now_s() * 1000.0).round() / 1000.0,
                        "turn": turn, "kind": "rewind", "users": n + 1,
                    })
                );
            }
        }
        let _ = session::_atomic_write_json(&d.join("messages.json"), &Value::Array(kept));
        let _ = std::fs::create_dir_all(d.join(".state"));
        let mut meta = inner.agent_meta();
        meta.insert("status".into(), json!("idle"));
        meta.insert("finish_summary".into(), Value::Null);
        let _ =
            session::_atomic_write_json(&d.join(".state").join("meta.json"), &Value::Object(meta));
        // Writes the transcript with its hash and last good copy.
        let mut copy = Agent::new(d.clone());
        copy.log_to_stderr = false;
        let _ = copy.start();
        copy.items = items;
        copy.save_transcript(true);
        copy.save_meta();
        // A migrated parent branches its authoritative history, not
        // just the working view; unmigrated parents seed nothing.
        Agent::seed_fork_handoff(&inner.dir, &d, &copy.items).map_err(ControlError::new)?;
        let title = session::info(&inner.dir)
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .unwrap_or("Untitled")
            .to_string();
        let _ = session::set_title(
            &d,
            &if title.ends_with("(branch)") {
                title
            } else {
                format!("{title} (branch)")
            },
        );
        Ok(d)
    }

    /// The transcript the model edits, item by item, for looking at: nothing here changes
    /// it.
    pub fn context(&self) -> Map<String, Value> {
        let inner = &self.inner;
        let items = {
            let mut agent = inner.agent.lock().unwrap_or_else(|e| e.into_inner());
            agent.ensure_items();
            agent.items.clone()
        };
        let mut rows: Vec<Map<String, Value>> = items.iter().map(item_summary).collect();
        let total: i64 = rows
            .iter()
            .map(|r| py_int(r.get("chars")))
            .sum::<i64>()
            .max(1);
        let meta = inner.agent_meta();
        let cfg = inner.agent_cfg();
        let snapshot = projected_context_snapshot(&meta, &cfg);
        let tokens = snapshot.get("tokens").and_then(Value::as_i64);
        let item_source = if snapshot.get("precision").and_then(Value::as_str) == Some("exact") {
            "allocated_estimate"
        } else {
            "character_estimate"
        };
        for row in &mut rows {
            // Providers report a request total, not item-level tokens; this split stays labeled estimated.
            let chars = py_int(row.get("chars"));
            let share = tokens
                .map(|tokens| (tokens as f64 * chars as f64 / total as f64).round() as i64)
                .unwrap_or_else(|| (chars as f64 / 4.0).round() as i64);
            row.insert("tokens".into(), json!(share));
            row.insert("tokens_source".into(), json!(item_source));
            row.insert("tokens_precision".into(), json!("estimated"));
        }
        obj(json!({
            "items": rows,
            "tokens": snapshot.get("tokens").cloned().unwrap_or(Value::Null),
            "window": snapshot.get("window").cloned().unwrap_or(Value::Null),
            "context_snapshot": snapshot,
            "path": inner.dir.join("transcript.json").to_string_lossy(),
        }))
    }

    pub fn configure(&self, key: &str, value: Value) -> Result<ConfigureOutcome, String> {
        self.inner.configure(key, value)
    }
}

fn listing(changes: &[(String, String)]) -> String {
    let mut text = changes
        .iter()
        .take(20)
        .map(|(_, path)| path.clone())
        .collect::<Vec<_>>()
        .join(", ");
    if changes.len() > 20 {
        text.push_str(&format!(" and {} more", changes.len() - 20));
    }
    text
}

fn copy_tree(source: &Path, target: &Path) {
    let _ = std::fs::create_dir_all(target);
    if let Ok(entries) = std::fs::read_dir(source) {
        for entry in entries.flatten() {
            let from = entry.path();
            let to = target.join(entry.file_name());
            if from.is_dir() && !crate::osutil::is_link(&from) {
                copy_tree(&from, &to);
            } else {
                let _ = std::fs::copy(&from, &to);
            }
        }
    }
}

fn expand_user(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    path.to_path_buf()
}

fn resolve(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Follow another process's turn: when the journal grows while nothing runs here, the
/// page gets the session again as it now is ("external"), with whether that turn still
/// runs; once it ends, this agent takes up its transcript, so the next message here goes
/// on from it.
fn watch(weak: Weak<Inner>) {
    loop {
        std::thread::sleep(Duration::from_secs_f64(WATCH_EVERY_S));
        let Some(inner) = weak.upgrade() else { return };
        if inner.state().closed {
            return;
        }
        if inner.state().busy {
            continue;
        }
        let size = inner.journal_size();
        let (journal_size, elsewhere) = {
            let state = inner.state();
            (state.journal_size, state.elsewhere)
        };
        if size == journal_size && !elsewhere {
            continue;
        }
        let was = elsewhere;
        let now = inner.locked_elsewhere();
        if size == journal_size && now == was {
            continue;
        }
        {
            let state = inner.state();
            if state.busy || state.closed {
                continue;
            }
        }
        inner.reconcile_plan();
        let shown = history(&inner.dir);
        inner.invalidate_suggestion(false);
        {
            let mut state = inner.state();
            state.journal_size = size;
            state.elsewhere = now;
        }
        if !now {
            if let Ok(mut agent) = inner.agent.try_lock() {
                agent.sync();
                let items_empty = agent.items_len() == 0;
                let mut state = inner.state();
                state.fresh = state.fresh && items_empty;
            }
        }
        let asks: Vec<&Map<String, Value>> = shown
            .iter()
            .filter(|e| {
                e.get("type").and_then(Value::as_str) == Some("user") && !truthy(e.get("queued"))
            })
            .collect();
        inner.state().elsewhere_since = if now {
            Some(
                asks.last()
                    .and_then(|e| e.get("at"))
                    .and_then(Value::as_f64)
                    .unwrap_or_else(now_s),
            )
        } else {
            None
        };
        let mut event = obj(json!({
            "type": "external", "history": shown, "done": was && !now,
        }));
        event.insert("state".into(), Value::Object(inner.state_map()));
        inner.emit(event);
    }
}

fn images_from_parts(parts: &[Value]) -> Images {
    parts
        .iter()
        .filter_map(|p| {
            use base64::Engine;
            let url = p.get("image_url")?.as_str()?;
            let encoded = url.split_once(',')?.1;
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()
                .map(|data| ("image".to_string(), data))
        })
        .collect()
}

fn emit_queued_user(inner: &Arc<Inner>, text: &str, images: &Images, mode: &str) {
    let entry = inner.forget_waiting(text, mode, false);
    let pics: Vec<Value> = images
        .iter()
        .filter_map(|(_, data)| agent::image_part(data))
        .filter_map(|p| p.get("image_url").cloned())
        .collect();
    inner.emit(obj(json!({
        "type": "user", "text": text, "images": images.len(),
        "queue_id": entry.as_ref()
            .and_then(|e| e.get("id").cloned()).unwrap_or(Value::Null),
        "pics": pics, "n": inner.asked_count(),
    })));
}

/// The next queued message: a steer leftover the turn never consumed,
/// else the oldest deferred turn.
fn next_queued(inner: &Arc<Inner>) -> Option<(String, Images, &'static str)> {
    if let Some((text, parts)) = inner.shared.take_pending(Some(1)).into_iter().next() {
        return Some((text, images_from_parts(&parts), "steer"));
    }
    let mut state = inner.state();
    if state.deferred.is_empty() {
        None
    } else {
        let (text, images) = state.deferred.remove(0);
        Some((text, images, "queue"))
    }
}

/// What a finisher publishes when it stops: follow-ups it never started
/// (returned to the input, never silently discarded) and the stopped
/// receipt, if any.
struct Finish {
    deferred: Vec<(String, Images)>,
    steer: Vec<(String, Vec<Value>)>,
    interrupted: Option<Map<String, Value>>,
}

enum Boundary {
    Run(String, Images, &'static str),
    ApplyAgain,
    Finish(Finish),
}

/// The finisher's boundary decision, atomic with the publish: under the
/// state lock (the same lock send/configure queue under), either take
/// the next queued message / next pending batch and stay busy, or
/// publish Idle/RecoveryRequired with busy=false. Nothing queued
/// during ApplyingPending can slip between the check and the publish.
/// `return_deferred` (a failed turn) and a stop/recovery finish return
/// queued follow-ups instead of running them.
fn boundary(inner: &Arc<Inner>, recovery: bool, return_deferred: bool) -> Boundary {
    let mut state = inner.state();
    let stopping = state.stopping;
    if !recovery && !return_deferred && !stopping {
        if let Some((text, parts)) = inner.shared.take_pending(Some(1)).into_iter().next() {
            state.set_lifecycle(Lifecycle::Running);
            return Boundary::Run(text, images_from_parts(&parts), "steer");
        }
        if !state.deferred.is_empty() {
            let (text, images) = state.deferred.remove(0);
            state.set_lifecycle(Lifecycle::Running);
            return Boundary::Run(text, images, "queue");
        }
        if !state.pending.is_empty() {
            state.set_lifecycle(Lifecycle::ApplyingPending);
            return Boundary::ApplyAgain;
        }
    }
    state.journal_size = inner.journal_size();
    state.stopping = false;
    state.set_lifecycle(if recovery {
        Lifecycle::RecoveryRequired
    } else {
        Lifecycle::Idle
    });
    let deferred = if return_deferred || recovery || stopping {
        std::mem::take(&mut state.deferred)
    } else {
        Vec::new()
    };
    let steer = if recovery || stopping {
        inner.shared.take_pending(None)
    } else {
        Vec::new()
    };
    state.queued.clear();
    state.waiting.clear();
    Boundary::Finish(Finish {
        deferred,
        steer,
        interrupted: state.interrupted_event.take(),
    })
}

fn emit_returned(inner: &Arc<Inner>, finish: &Finish) {
    let texts: Vec<String> = finish
        .deferred
        .iter()
        .map(|(text, _)| text.clone())
        .chain(finish.steer.iter().map(|(text, _)| text.clone()))
        .collect();
    if texts.is_empty() {
        return;
    }
    // A failed/stopped/recovery finish must not silently discard the
    // follow-ups it never started.
    let mut images: Vec<Value> = finish
        .deferred
        .iter()
        .flat_map(|(_, images)| images.iter())
        .map(|(name, data)| {
            use base64::Engine;
            json!({
                "name": name,
                "data": base64::engine::general_purpose::STANDARD.encode(data),
                "url": agent::image_part(data)
                    .and_then(|p| p.get("image_url").cloned())
                    .unwrap_or(Value::Null),
            })
        })
        .collect();
    images.extend(
        finish
            .steer
            .iter()
            .flat_map(|(_, parts)| parts.iter())
            .filter_map(|p| {
                let url = p
                    .get("image_url")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                (!url.is_empty()).then(|| {
                    json!({
                        "name": "image",
                        "data": url.split_once(',').map(|(_, d)| d).unwrap_or_default(),
                        "url": url,
                    })
                })
            }),
    );
    inner.emit(obj(json!({
        "type": "returned",
        "texts": texts,
        "images": images,
    })));
}

/// Spawn the finisher for work an idle configure's reservation
/// collected. On spawn failure the message goes back to deferred and
/// the fence publishes, so nothing is lost.
fn spawn_work(inner: &Arc<Inner>, first: Option<(String, Images)>, recovery: bool) {
    // The slot lets a failed spawn hand the message back for requeueing
    // instead of dropping it with the closure.
    let slot = Arc::new(Mutex::new(first));
    let spawned = {
        let inner = Arc::clone(inner);
        let slot = Arc::clone(&slot);
        std::thread::Builder::new()
            .name("freehand-turn".into())
            .spawn(move || {
                let first = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                work(&inner, first)
            })
    };
    match spawned {
        Ok(worker) => {
            *inner.worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(worker);
        }
        Err(e) => {
            let first = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            let mut state = inner.state();
            if let Some(message) = first {
                state.deferred.insert(0, message);
            }
            state.set_lifecycle(if recovery {
                Lifecycle::RecoveryRequired
            } else {
                Lifecycle::Idle
            });
            drop(state);
            let mut idle = obj(json!({"type": "idle", "state": inner.state_map()}));
            idle.insert("problem".into(), json!(e.to_string()));
            inner.emit(idle);
        }
    }
}

/// The worker: run queued turns to completion, then apply pending at
/// the ApplyingPending boundary (busy throughout — no busy=false window
/// before the apply), then re-check: messages or pending that arrived
/// during the apply run/apply in the next round before Idle publishes.
fn work(inner: &Arc<Inner>, first: Option<(String, Images)>) {
    let mut next = first;
    let mut problem: Option<String> = None;
    loop {
        let mut failed = false;
        while let Some((text, images)) = next.take() {
            if !turn(inner, &text, &images) {
                failed = true;
                break;
            }
            if let Some((text, images, mode)) = next_queued(inner) {
                emit_queued_user(inner, &text, &images, mode);
                next = Some((text, images));
            }
        }
        if let Some(tail) = inner.state().tail.clone() {
            tail.store(true, Ordering::SeqCst);
        }
        inner.state().set_lifecycle(Lifecycle::ApplyingPending);
        let result = inner.apply_pending();
        if let Some(found) = result.problem {
            problem = Some(match problem {
                Some(earlier) => format!("{earlier}; {found}"),
                None => found,
            });
        }
        match boundary(inner, result.recovery, failed) {
            Boundary::Run(text, images, mode) => {
                emit_queued_user(inner, &text, &images, mode);
                next = Some((text, images));
            }
            Boundary::ApplyAgain => {}
            Boundary::Finish(finish) => {
                emit_returned(inner, &finish);
                let state = inner.state_map();
                // A visible "Stopped" receipt must mean rewind is safe,
                // not that cleanup is still busy.
                if let Some(mut stopped) = finish.interrupted {
                    stopped.insert("state".into(), Value::Object(state.clone()));
                    inner.emit(stopped);
                }
                let mut idle = obj(json!({"type": "idle", "state": state}));
                if let Some(problem) = problem {
                    idle.insert("problem".into(), json!(problem));
                }
                inner.emit(idle);
                return;
            }
        }
    }
}

fn tools_used(inner: &Arc<Inner>, tools_before: i64) -> bool {
    let agent = inner.agent.lock().unwrap_or_else(|e| e.into_inner());
    py_int(agent.meta.get("tool_calls")) > tools_before
}

fn turn(inner: &Arc<Inner>, text: &str, images: &[(String, Vec<u8>)]) -> bool {
    let asked = text.to_string();
    let (at, tools_before, mut text, anchor) = {
        let mut agent = inner.agent.lock().unwrap_or_else(|e| e.into_inner());
        agent.ensure_items(); // first message: load and repair the transcript
        agent.sync(); // turns run meanwhile by another Freehand on this session come first
        let at = agent.items.len();
        // Migrated sessions anchor the record in the authoritative
        // history, so a later rewind/branch cut survives re-projection
        // by a model switch; unmigrated records stay anchorless.
        let anchor = agent.turn_anchor(at);
        (
            at,
            py_int(agent.meta.get("tool_calls")),
            text.to_string(),
            anchor,
        )
    };
    let sent = now_s();
    let mut entry = json!({
        "items": at, "commit": Value::Null,
        "text": asked.chars().take(4000).collect::<String>(),
        "time": sent,
    });
    if let Some(anchor) = anchor {
        entry["anchor"] = anchor;
    }
    // The checkpoint callback (record) and a text-only reply finishing first
    // (finish_text) race: whichever runs second fills in the placeholder the first
    // left, so message records stay in order without delaying the next model call.
    struct TurnSnap {
        commit: Option<Option<String>>,
        slot: Option<usize>,
    }
    let snap: Arc<Mutex<TurnSnap>> = Arc::new(Mutex::new(TurnSnap {
        commit: None,
        slot: None,
    }));
    let finish_text = {
        let snap = Arc::clone(&snap);
        let entry = entry.clone();
        let weak = inner.weak();
        move || {
            let commit = {
                let mut state = snap.lock().unwrap_or_else(|e| e.into_inner());
                if state.commit.is_none() {
                    // Session ordering and rewind need this message as soon as the
                    // reply goes idle.
                    if let Some(inner) = weak.upgrade() {
                        let mut records = inner.messages();
                        state.slot = Some(records.len());
                        records.push(entry.clone());
                        inner.save_messages(&records);
                    }
                }
                state.commit.clone().flatten()
            };
            // Whichever finishes last closes the checkpoint. No command ran, so later
            // edits are never this turn's.
            if let (Some(inner), Some(commit)) = (weak.upgrade(), commit) {
                inner.snaps.finish(&commit, &commit);
            }
        }
    };
    // the snapshot of the files is taken while the model is first called: commands wait
    // for it, the model does not. Consecutive replies may finish before their
    // checkpoints; `after` keeps the records in message order.
    let after = inner.state().last_snap.clone();
    let ready = {
        let snap = Arc::clone(&snap);
        let weak = inner.weak();
        match inner.snaps.checkpoint_async(
            &asked
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(80)
                .collect::<String>(),
            move |commit| {
                {
                    let mut state = snap.lock().unwrap_or_else(|e| e.into_inner());
                    state.commit = Some(commit.clone());
                    if let Some(inner) = weak.upgrade() {
                        let mut records = inner.messages();
                        match state.slot {
                            None => {
                                let mut record = entry.clone();
                                record["commit"] = json!(commit);
                                records.push(record);
                                inner.save_messages(&records);
                            }
                            // The reply finished first. Only fill in its own
                            // placeholder, never a later message's.
                            Some(slot)
                                if commit.is_some()
                                    && slot < records.len()
                                    && records[slot] == entry =>
                            {
                                records[slot]["commit"] = json!(commit);
                                inner.save_messages(&records);
                            }
                            Some(_) => {}
                        }
                    }
                }
                if let (Some(inner), Some(commit)) = (weak.upgrade(), commit) {
                    inner.snaps.finish(&commit, &commit);
                }
            },
            None,
            after,
        ) {
            Ok(ready) => ready,
            Err(exc) => {
                inner.emit(obj(json!({
                    "type": "turn_end", "status": "error", "summary": exc,
                })));
                return false;
            }
        }
    };
    inner.state().last_snap = Some(ready.clone());
    let gate = Arc::new(AtomicBool::new(false));
    {
        let gate = Arc::clone(&gate);
        let ready = ready.clone();
        std::thread::spawn(move || {
            ready.wait();
            gate.store(true, Ordering::SeqCst);
        });
    }
    let mut parts: Vec<Value> = Vec::new();
    for (_, data) in images {
        let _ = export::store_image(&inner.dir, data);
        if let Some(part) = agent::image_part(data) {
            parts.push(part);
        }
    }
    {
        let mut state = inner.state();
        if state.fresh {
            let cfg = inner.agent_cfg();
            let trusted = cfg.get("project_instructions") != Some(&Value::Bool(false));
            text = format!(
                "{}{text}",
                session::context_block(&inner.cwd, 40000, trusted, state.mcp_names.as_deref(),)
            );
            state.fresh = false;
        } else if let Some(refresh) = state.mcp_refresh.take() {
            text = format!("{refresh}\n\n{text}");
        }
        state.mcp_refresh = None;
    }
    let t0 = std::time::Instant::now();
    let kept: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    let outcome = {
        let mut agent = inner.agent.lock().unwrap_or_else(|e| e.into_inner());
        agent.tools_gate = Some(gate);
        let weak = inner.weak();
        let kept = Arc::clone(&kept);
        let mut on_cancel = move |agent: &mut Agent| {
            // Run by submit() while it still holds the session lock: saved after that,
            // this could replace the turn another window had started meanwhile.
            // The part of a reply on screen when it was stopped stays in the
            // conversation, for the model too: what the person read and answers is what
            // the model goes on from. A call that had ended put its own there.
            let (said, said_at) = match weak.upgrade() {
                Some(inner) => {
                    let state = inner.state();
                    (state.said.clone(), state.said_at)
                }
                None => (String::new(), -1),
            };
            let cut = if agent.items.len() as i64 == said_at {
                said.trim().to_string()
            } else {
                String::new()
            };
            let item = if cut.is_empty() {
                None
            } else {
                said_item(agent.provider.name(), &cut)
            };
            if item.is_some() {
                let mut fields = Map::new();
                fields.insert("text".into(), json!(cut));
                agent.journal("assistant", fields);
            }
            agent.interrupted();
            if let Some(item) = item {
                agent.items.push(item);
                agent.save_transcript(true);
                agent.save_meta();
                *kept.lock().unwrap_or_else(|e| e.into_inner()) = true;
            }
        };
        let result = inner.runtime.block_on(agent.submit_on_cancel(
            &text,
            parts,
            false,
            Some(&mut on_cancel),
            true,
        ));
        agent.tools_gate = None;
        result
    };
    match outcome {
        Err(AgentError::Cancelled) => {
            inner.state().said = String::new();
            let mut pending = inner.shared.take_pending(None);
            let deferred = {
                let mut state = inner.state();
                std::mem::take(&mut state.deferred)
            };
            for (text, deferred_images) in deferred {
                let parts: Vec<Value> = deferred_images
                    .iter()
                    .filter_map(|(_, data)| agent::image_part(data))
                    .collect();
                pending.push((text, parts));
            }
            let dropped: Vec<String> = pending.iter().map(|(text, _)| text.clone()).collect();
            let returned_images: Vec<Value> = pending
                .iter()
                .flat_map(|(_, parts)| parts.iter())
                .map(|p| {
                    let url = p
                        .get("image_url")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    json!({
                        "name": "image",
                        "data": url.split_once(',').map(|(_, d)| d).unwrap_or_default(),
                        "url": url,
                    })
                })
                .collect();
            // Never block stop on an unfinished initial snapshot, and skip diffing when
            // no tool ran in this turn.
            if ready.is_set() && tools_used(inner, tools_before) {
                let commit = snap
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .commit
                    .clone()
                    .flatten();
                inner.report_changes(commit.as_deref());
            } else {
                finish_text();
            }
            // the person's own messages as typed go back to the input (not_sent also
            // holds shared `!` output)
            let give_back = inner.state().queued.clone();
            inner.state().interrupted_event = Some(obj(json!({
                "type": "turn_end", "status": "interrupted", "summary": "",
                "not_sent": dropped, "give_back": give_back,
                "returned_images": returned_images,
                "kept": *kept.lock().unwrap_or_else(|e| e.into_inner()),
            })));
            false
        }
        Err(AgentError::SessionBusy(_)) => {
            ready.wait();
            // taken by another process just now: the message was not sent, and goes back
            // to the input
            inner.state().elsewhere = true;
            inner.emit(obj(json!({
                "type": "turn_end", "status": "error",
                "not_sent": [asked.clone()], "give_back": [asked],
                "summary": "The model is working on this session in another Freehand \
                            window or terminal; your message was not sent.",
            })));
            false
        }
        Err(exc) => {
            if tools_used(inner, tools_before) {
                ready.wait();
                let commit = snap
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .commit
                    .clone()
                    .flatten();
                inner.report_changes(commit.as_deref());
            } else {
                finish_text();
            }
            inner.emit(obj(json!({
                "type": "turn_end", "status": "error",
                "summary": format!("{exc:?}"),
            })));
            false
        }
        Ok((status, summary)) => {
            if tools_used(inner, tools_before) {
                ready.wait();
                let commit = snap
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .commit
                    .clone()
                    .flatten();
                inner.report_changes(commit.as_deref());
            } else {
                finish_text();
            }
            let elapsed_s = (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            inner.emit(obj(json!({
                "type": "turn_end", "status": status,
                "summary": if status != "replied" { summary } else { String::new() },
                "elapsed_s": elapsed_s,
            })));
            hooks::run_event(
                "post_turn",
                &obj(json!({
                    "session": inner.dir.file_name()
                        .map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    "cwd": inner.cwd.to_string_lossy(),
                    "status": status, "elapsed_s": elapsed_s,
                })),
                Some(&inner.cwd),
                false,
            );
            if matches!(status.as_str(), "replied" | "done")
                && !inner.state().titling
                && session::auto_titles()
            {
                inner.state().titling = true; // one try per session opened: a failed one is not repeated
                let weak = inner.weak();
                std::thread::Builder::new()
                    .name("freehand-title".into())
                    .spawn(move || {
                        if let Some(inner) = weak.upgrade() {
                            let title = inner.runtime.block_on(session::auto_title(&inner.dir));
                            if let Some(title) = title {
                                inner.emit(obj(json!({
                                    "type": "title", "title": title,
                                })));
                            }
                        }
                    })
                    .ok();
            }
            matches!(status.as_str(), "replied" | "done")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "freehand-control-test-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn activity_tracks_progress_and_parallel_tool_ids_with_controlled_time() {
        let root = temp_root("activity");
        let ctl = open_controller(&root);
        let send = |kind: &str, fields: Value, at: f64| {
            let mut event = fields.as_object().cloned().unwrap_or_default();
            event.insert("type".into(), json!(kind));
            update_activity(&mut ctl.inner.state(), &event, at);
        };
        send("model_call", json!({}), 10.0);
        assert_eq!(ctl.inner.state().last_progress_at, Some(10.0));
        send(
            "tool_start",
            json!({"call_id":"a", "name":"bash", "started_at_ms":11000}),
            11.0,
        );
        send(
            "tool_start",
            json!({"call_id":"b", "name":"spawn_subagent", "started_at_ms":12000}),
            12.0,
        );
        assert_eq!(ctl.inner.state().active_tools.len(), 2);
        send("tool_output", json!({"call_id":"a", "delta":""}), 99.0);
        assert_eq!(ctl.inner.state().last_progress_at, Some(12.0));
        send(
            "tool_output",
            json!({"call_id":"a", "delta":"still working"}),
            100.0,
        );
        assert_eq!(ctl.inner.state().last_progress_at, Some(100.0));
        send("tool_end", json!({"call_id":"unknown"}), 101.0);
        assert_eq!(ctl.inner.state().active_tools.len(), 2);
        send("tool_end", json!({"call_id":"a"}), 102.0);
        assert_eq!(ctl.inner.state().active_tools.len(), 1);
        send("retry", json!({}), 103.0);
        assert_eq!(ctl.inner.state().progress_source.as_deref(), Some("retry"));
        send("turn_end", json!({"status":"interrupted", "turn":7}), 104.0);
        let last = ctl.inner.state().last_turn_result.clone().unwrap();
        assert_eq!(last["status"], "interrupted");
        assert_eq!(last["turn_id"], 7);
        assert!(ctl.inner.state().active_tools.is_empty());
    }

    #[test]
    fn stage5_snapshot_projection_marks_old_and_expired_samples_without_inventing_values() {
        let now = (now_s() * 1000.0).round() as i64;
        let meta = obj(json!({"context_snapshot": {
            "tokens": 50, "window": 100, "sampled_at": now - CONTEXT_SNAPSHOT_STALE_MS - 1,
            "source": "provider_report", "precision": "exact", "stale": false
        }}));
        let cfg = obj(json!({"context_window": 200}));
        let expired = projected_context_snapshot(&meta, &cfg);
        assert_eq!(expired["stale"], true);
        assert_eq!(expired["tokens"], 50);
        assert_eq!(
            expired["window"], 100,
            "sampled window is retained, not replaced by config"
        );

        let legacy = projected_context_snapshot(&obj(json!({"last_context_tokens": 0})), &cfg);
        assert_eq!(legacy["source"], "legacy_meta");
        assert_eq!(legacy["precision"], "estimated");
        assert_eq!(legacy["stale"], true);
        assert!(legacy.get("tokens").is_none(), "legacy zero is ambiguous");
        assert_eq!(legacy["window"], 200);

        let unknown = projected_context_snapshot(&Map::new(), &Map::new());
        assert!(unknown.get("tokens").is_none());
        assert!(unknown.get("window").is_none());
    }

    #[test]
    fn stage5_context_and_state_expose_snapshot_and_keep_legacy_history_unknown() {
        let root = temp_root("stage5-context-api");
        let ctl = open_controller(&root);
        {
            let mut agent = ctl.inner.agent.lock().unwrap_or_else(|e| e.into_inner());
            agent.meta.insert(
                "context_snapshot".into(),
                json!({
                    "tokens": 150, "window": 100, "sampled_at": (now_s() * 1000.0) as i64,
                    "source": "provider_report", "precision": "exact", "stale": false
                }),
            );
            agent.meta.insert("last_context_tokens".into(), json!(150));
            agent.cfg.insert("context_window".into(), json!(100));
        }
        let state = ctl.state();
        assert_eq!(state["context_snapshot"]["tokens"], 150);
        assert_eq!(state["context_snapshot"]["stale"], false);
        let context = ctl.context();
        assert_eq!(context["context_snapshot"]["tokens"], 150);
        assert_eq!(context["tokens"], 150);
        assert_eq!(context["window"], 100);
        assert!(context["items"].as_array().unwrap().iter().all(|item| {
            item["tokens_precision"] == "estimated"
                && (item["tokens_source"] == "allocated_estimate"
                    || item["tokens_source"] == "character_estimate")
        }));

        let legacy =
            projected_context_snapshot(&obj(json!({"last_context_tokens": 0})), &obj(json!({})));
        assert!(legacy.get("tokens").is_none());
        assert!(legacy.get("window").is_none());
        assert_eq!(legacy["source"], "legacy_meta");
        assert_eq!(legacy["stale"], true);
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn state_projection_starts_unknown_and_keeps_terminal_status_without_live_phase() {
        let root = temp_root("activity-projection");
        let ctl = open_controller(&root);
        let initial = ctl.state();
        assert_eq!(initial["activity"]["phase"], "idle");
        assert_eq!(initial["activity"]["phase_since"], Value::Null);
        assert_eq!(initial["activity"]["last_progress_at"], Value::Null);
        assert_eq!(initial["last_turn"], Value::Null);
        ctl.inner.state().set_lifecycle(Lifecycle::Running);
        ctl.emit(obj(json!({"type":"model_call", "turn":4})));
        let running = ctl.state();
        assert_eq!(running["activity"]["phase"], "thinking");
        assert!(running["activity"]["last_progress_at"].as_f64().is_some());
        ctl.emit(obj(json!({"type":"turn_end", "status":"context_full"})));
        ctl.inner.state().set_lifecycle(Lifecycle::Idle);
        let ended = ctl.state();
        assert_eq!(ended["activity"]["phase"], "idle");
        assert_eq!(ended["activity"]["phase_since"], Value::Null);
        assert_eq!(ended["last_turn"]["turn_id"], 4);
        assert_eq!(ended["last_turn"]["status"], "context_full");
    }

    #[test]
    fn activity_preserves_every_terminal_status_and_idle_never_invents_success() {
        let root = temp_root("activity-terminals");
        let ctl = open_controller(&root);
        for (index, status) in ["replied", "done", "error", "interrupted", "context_full"]
            .into_iter()
            .enumerate()
        {
            ctl.inner.state().set_lifecycle(Lifecycle::Running);
            ctl.emit(obj(json!({"type":"model_call", "turn":index as i64 + 1})));
            ctl.emit(obj(json!({"type":"turn_end", "status":status})));
            let mut state = ctl.inner.state();
            assert_eq!(state.last_turn_result.as_ref().unwrap()["status"], status);
            assert_eq!(
                state.last_turn_result.as_ref().unwrap()["turn_id"],
                index as i64 + 1
            );
            state.set_lifecycle(Lifecycle::Idle);
            drop(state);
            assert_eq!(ctl.state()["activity"]["phase"], "idle");
            assert_eq!(ctl.state()["last_turn"]["status"], status);
        }
        let root2 = temp_root("activity-idle");
        let idle = open_controller(&root2);
        assert_eq!(idle.state()["last_turn"], Value::Null);
    }

    #[test]
    fn activity_retry_cancel_timeout_elsewhere_and_recovery_keep_distinct_meanings() {
        let root = temp_root("activity-states");
        let ctl = open_controller(&root);
        ctl.inner.state().set_lifecycle(Lifecycle::Running);
        let mut retry = obj(json!({"type":"retry", "attempt":2}));
        {
            let mut state = ctl.inner.state();
            state.retry = Some(retry.clone());
            update_activity(&mut state, &retry, 20.0);
        }
        let retry_state = ctl.state();
        assert_eq!(retry_state["activity"]["progress_source"], "retry");
        assert_eq!(retry_state["retry"]["attempt"], 2);
        retry.insert("type".into(), json!("retry_end"));
        update_activity(&mut ctl.inner.state(), &retry, 21.0);
        assert_eq!(ctl.state()["activity"]["phase"], "thinking");
        for (status, at) in [("interrupted", 22.0), ("error", 23.0)] {
            let mut event = obj(json!({"type":"turn_end", "status":status}));
            if status == "error" {
                event.insert("summary".into(), json!("provider timeout"));
            }
            update_activity(&mut ctl.inner.state(), &event, at);
            assert_eq!(ctl.state()["last_turn"]["status"], status);
        }
        {
            let mut state = ctl.inner.state();
            state.elsewhere = true;
            state.set_lifecycle(Lifecycle::Idle);
        }
        assert_eq!(ctl.state()["elsewhere"], true);
        assert_eq!(ctl.state()["lifecycle"], "idle");
        {
            let mut state = ctl.inner.state();
            state.elsewhere = false;
            state.set_lifecycle(Lifecycle::RecoveryRequired);
            state.handoff =
                json!({"status":"recovery-required", "problem":{"message":"switch failed"}});
        }
        assert_eq!(ctl.state()["lifecycle"], "recovery-required");
        assert_eq!(ctl.state()["busy"], false);
        assert_eq!(ctl.state()["handoff"]["status"], "recovery-required");
    }

    #[test]
    fn queued_messages_are_annotations_not_session_scheduling_state() {
        let root = temp_root("activity-queue");
        let ctl = open_controller(&root);
        {
            let mut state = ctl.inner.state();
            state.set_lifecycle(Lifecycle::Running);
            state.waiting = vec![obj(json!({"id":"q1", "text":"later"}))];
        }
        let state = ctl.state();
        assert_eq!(state["busy"], true);
        assert_eq!(state["queued_messages"].as_array().unwrap().len(), 1);
        assert_eq!(state["activity"]["phase"], "thinking");
        assert_ne!(state["lifecycle"], "queued");
    }

    #[test]
    fn old_workbench_marker_recovers_only_known_terminal_fields() {
        let root = temp_root("activity-old-marker");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let dir = session::create(Some(&root), true, None, true, None, false).unwrap();
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(
            dir.join(".state/workbench.json"),
            r#"{"outcome":"context_full","time":1234.5,"turn_id":"legacy-marker"}"#,
        )
        .unwrap();
        let ctl = Controller::new(&dir, &root).unwrap();
        let state = ctl.state();
        assert_eq!(state["last_turn"]["status"], "context_full");
        assert_eq!(state["last_turn"]["ended_at"], 1234.5);
        assert_eq!(state["activity"]["active_tools"], json!([]));
        assert_eq!(state["activity"]["last_progress_at"], Value::Null);
    }

    #[test]
    fn concurrent_emits_are_delivered_to_one_listener_in_sequence_order() {
        let root = temp_root("dispatch-order");
        let ctl = Arc::new(open_controller(&root));
        let seen = Arc::new(Mutex::new(Vec::<i64>::new()));
        let seen_listener = Arc::clone(&seen);
        ctl.add_listener(Box::new(move |event| {
            seen_listener
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(event["seq"].as_i64().unwrap());
        }));
        let threads = 32;
        std::thread::scope(|scope| {
            for index in 0..threads {
                let ctl = Arc::clone(&ctl);
                scope.spawn(move || {
                    ctl.emit(obj(json!({"type":"block_end", "index":index})));
                });
            }
        });
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(seen.len(), threads);
        assert!(seen.windows(2).all(|pair| pair[0] < pair[1]), "{seen:?}");
        assert_eq!(seen, (1..=threads as i64).collect::<Vec<_>>());
    }

    #[test]
    fn listener_reentrant_emit_is_queued_after_the_current_event() {
        let root = temp_root("dispatch-reentrant");
        let ctl = Arc::new(open_controller(&root));
        let seen = Arc::new(Mutex::new(Vec::<i64>::new()));
        let nested = Arc::clone(&ctl);
        let seen_listener = Arc::clone(&seen);
        let emitted = Arc::new(AtomicBool::new(false));
        let emitted_listener = Arc::clone(&emitted);
        ctl.add_listener(Box::new(move |event| {
            seen_listener
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(event["seq"].as_i64().unwrap());
            if !emitted_listener.swap(true, Ordering::SeqCst) {
                nested.emit(obj(json!({"type":"block_end", "nested":true})));
            }
        }));
        ctl.emit(obj(json!({"type":"block_end", "outer":true})));
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
            [1, 2]
        );
    }

    #[test]
    fn plan_snapshot_and_subscription_share_event_cursor() {
        let root = temp_root("plan-snapshot");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        assert!(!ctl.state().contains_key("plan_touched"));
        let plan = json!({"plan_id":"plan-0123456789abcdef0123456789abcdef", "revision":1,
            "turn_id":null,"updated_at_ms":5,"steps":[{"id":"a","title":"A","status":"pending"}],
            "counts":{"pending":1,"in_progress":0,"completed":0,"total":1}});
        ctl.inner.observe(
            "plan_updated",
            &json!({"plan_revision":1,"plan_touched":true,"plan":plan}),
        );
        let opening = ctl.opening_history(true).unwrap();
        assert_eq!(opening["plan_revision"], 1);
        let (id, missed, seq, state_plan) = ctl.subscribe(Some(0), Box::new(|_| {}));
        assert_eq!(seq, opening["seq"].as_i64().unwrap());
        assert_eq!(state_plan["plan"], opening["plan"]);
        assert_eq!(missed.unwrap()[0]["type"], "plan_updated");
        ctl.inner.observe(
            "plan_updated",
            &json!({"plan_revision":1,"plan_touched":true,"plan":null}),
        );
        assert_eq!(ctl.state()["plan"], opening["plan"]);
        let before_conflict = ctl.state();
        ctl.inner.observe(
            "plan_updated",
            &json!({"plan_revision":1,"plan_touched":true,"plan":null}),
        );
        assert_eq!(ctl.state(), before_conflict);
        ctl.inner.observe(
            "plan_updated",
            &json!({"plan_revision":2,"plan_touched":true,"plan":null}),
        );
        assert!(ctl.state()["plan"].is_null());
        ctl.remove_listener(id);
        drop(ctl);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn clip_and_doing() {
        assert_eq!(clip("short", OUTPUT_MAX), "short");
        let long = "x".repeat(OUTPUT_MAX + 1234);
        let clipped = clip(&long, OUTPUT_MAX);
        assert!(clipped.contains("… 1,234 characters …"), "{clipped:.80}");
        assert_eq!(clipped.chars().count(), OUTPUT_MAX + 22);

        let thinking = doing(&obj(json!({"type": "model_call"})), None).unwrap();
        assert_eq!(thinking["kind"], json!("thinking"));
        let writing = doing(&obj(json!({"type": "text"})), Some(&thinking)).unwrap();
        assert_eq!(writing["kind"], json!("writing"));
        let command = doing(
            &obj(json!({
                "type": "tool_start", "name": "bash",
                "args": {"command": "ls -la\npwd", "description": "List  files"},
            })),
            Some(&writing),
        )
        .unwrap();
        assert_eq!(command["kind"], json!("command"));
        assert_eq!(command["text"], json!("List files"));
        assert_eq!(command["label"], json!("List files"));
        assert!(doing(&obj(json!({"type": "turn_end"})), Some(&command)).is_none());
        let retrying = doing(&obj(json!({"type": "retry"})), Some(&command)).unwrap();
        assert_eq!(retrying["kind"], json!("retrying"));
        assert_eq!(retrying["label"], json!("List files"));
    }

    #[test]
    fn clip_boundaries_and_bash_output_clipped_match_the_old_path() {
        assert_eq!(clip(&"é".repeat(10), 10), "é".repeat(10));
        assert_eq!(
            clip(&"é".repeat(11), 10),
            format!("{}\n… 1 characters …\n{}", "é".repeat(5), "é".repeat(5))
        );
        assert_eq!(clip("abcdefghij", 5), "ab\n… 5 characters …\nij");
        assert_eq!(clip("", 0), "");
        assert_eq!(clip("abc", 0), "\n… 3 characters …\n");
        assert_eq!(clip("abc", 2), "a\n… 1 characters …\nc");
        // The bounded reader must equal clip(trim(bash_output(entry))) at
        // every size threshold, streaming included (small = 0/7).
        let root = temp_root("bashclip");
        let file = root.join("out.txt");
        let path = file.to_string_lossy().into_owned();
        let mut random: Vec<u8> = Vec::new();
        let mut seed = 0x2545_u32;
        for _ in 0..70_000 {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            random.push(
                b"ab\n\xff\xc3\xa9\xe4\xb8\xad\xf0\x9f\x99\x82\xe2\x82"[(seed >> 16) as usize % 15],
            );
        }
        let cases: Vec<(Vec<u8>, Option<&str>)> = vec![
            (b"$ ls\nhello\nworld\n".to_vec(), Some("ls")),
            (b"first\nrest\n\n\n".to_vec(), None),
            (b"no newline at all".to_vec(), None),
            (b"no newline".to_vec(), Some("x")),
            (b"$ a\nb\nrest\n".to_vec(), Some("a\nb")),
            (b"$ a\nbX\nrest\n".to_vec(), Some("a\nb")),
            (b"$ a".to_vec(), Some("abc")),
            (b"$ abc\n".to_vec(), Some("abc")),
            (Vec::new(), Some("x")),
            (b"\n\n\n".to_vec(), None),
            (
                format!("$ c\n{}\n", "x".repeat(OUTPUT_MAX)).into_bytes(),
                Some("c"),
            ),
            (
                format!("$ c\n{}", "x".repeat(OUTPUT_MAX + 1)).into_bytes(),
                Some("c"),
            ),
            (
                format!(
                    "$ c\n{}{}{}",
                    "a".repeat(10_000),
                    "b".repeat(5_000),
                    "c".repeat(10_000)
                )
                .into_bytes(),
                Some("c"),
            ),
            (
                format!("$ c\n{}", "é".repeat(OUTPUT_MAX + 1)).into_bytes(),
                Some("c"),
            ),
            (
                format!("$ c\n{}{}", "中".repeat(10_000), "😀".repeat(10_001)).into_bytes(),
                Some("c"),
            ),
            (
                b"$ c\n\xff\xfe hello \xe2\x82 world \xf0\x9f\x99 end\n".to_vec(),
                Some("c"),
            ),
            (
                format!(
                    "$ c\n{}{}y{}",
                    "x".repeat(21_000),
                    "\n".repeat(5_000),
                    "\n".repeat(3_000)
                )
                .into_bytes(),
                Some("c"),
            ),
            ("z".repeat(30_000).into_bytes(), None),
            (format!("{}\nrest", "z".repeat(30_000)).into_bytes(), None),
            (random, Some("c")),
        ];
        for (bytes, command) in &cases {
            std::fs::write(&file, bytes).unwrap();
            let entry = json!({"args": {"command": command},
                               "result": {"output": path}});
            let expected = clip(
                export::bash_output(&entry).trim_end_matches('\n'),
                OUTPUT_MAX,
            );
            for small in [0, 7, 65_536] {
                assert_eq!(
                    agent::bash_output_clipped_at(&path, *command, small, OUTPUT_MAX),
                    expected,
                    "small={small} command={command:?} len={}",
                    bytes.len()
                );
            }
        }
        assert_eq!(
            agent::bash_output_clipped_at("/nonexistent/out.txt", Some("x"), 0, OUTPUT_MAX),
            ""
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn append_journal(root: &Path, events: &[Value]) {
        use std::io::Write;
        std::fs::create_dir_all(root.join("log")).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("log").join("journal.jsonl"))
            .unwrap();
        for event in events {
            writeln!(file, "{event}").unwrap();
        }
    }

    #[test]
    fn history_pages_match_the_full_replay() {
        // Upstream 3a712af: paged windows agree with the unpaged journal,
        // including pictures after a rewind and queued messages.
        let root = temp_root("history-pages");
        std::fs::create_dir_all(root.join("images")).unwrap();
        for i in 1..=83 {
            std::fs::write(root.join("images").join(format!("{i:04}.png")), b"x").unwrap();
        }
        for i in 0..80 {
            append_journal(
                &root,
                &[
                    json!({"kind": "user", "ts": i, "text": format!("Question {i}"), "images": 1}),
                    json!({"kind": "user", "ts": i as f64 + 0.1, "text": "Also this", "queued": true}),
                    json!({"kind": "assistant", "text": "Answer"}),
                ],
            );
        }
        append_journal(
            &root,
            &[
                json!({"kind": "rewind", "users": 74}),
                json!({"kind": "user", "ts": 81, "text": "Replacement", "images": 1}),
            ],
        );
        let index = HistoryIndex::new();
        let expected = history(&root);
        let mut page = index.page(&root, "", false).unwrap();
        let shown = page["history"].as_array().unwrap();
        assert!(!shown.is_empty() && shown.len() < expected.len());
        assert_eq!(shown.last().unwrap()["pictures"], json!(["0081.png"]));
        assert_eq!(shown.last().unwrap()["n"], json!(74));
        assert_eq!(
            page["previews"].as_array().unwrap().len() as i64,
            shown[0]["n"].as_i64().unwrap()
        );
        assert_eq!(page["previews"][0]["text"], json!("Question 0"));
        let older = page["older"].as_str().unwrap().to_string();
        let mut combined: Vec<Value> = shown.clone();
        while let Some(cursor) = page["older"].as_str().map(str::to_string) {
            assert_eq!(page["history"][0]["type"], json!("user"));
            assert!(page["history"][0].get("n").is_some());
            page = index.page(&root, &cursor, false).unwrap();
            let sent: Vec<Value> = page["history"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["type"] == json!("user"))
                .map(|e| e["text"].clone())
                .collect();
            let sent_page = index.page(&root, &cursor, true).unwrap();
            assert_eq!(sent_page["sent"], Value::Array(sent));
            assert_eq!(sent_page["older"], page["older"]);
            let mut older_entries = page["history"].as_array().unwrap().clone();
            older_entries.extend(combined);
            combined = older_entries;
        }
        assert_eq!(
            Value::Array(combined),
            serde_json::to_value(&expected).unwrap()
        );
        // Appends extend the index; a rewind past the cursor invalidates it.
        append_journal(
            &root,
            &[json!({"kind": "assistant", "text": "Newest reply"})],
        );
        let page = index.page(&root, "", false).unwrap();
        assert_eq!(
            page["history"].as_array().unwrap().last().unwrap()["text"],
            json!("Newest reply")
        );
        append_journal(
            &root,
            &[
                json!({"kind": "rewind", "users": 1}),
                json!({"kind": "user", "text": "Again", "ts": 100, "images": 1}),
            ],
        );
        assert!(index.page(&root, &older, false).is_none());
        assert!(index.page(&root, &older, true).is_none());
        let page = index.page(&root, "", false).unwrap();
        assert_eq!(
            page["history"],
            serde_json::to_value(history(&root)).unwrap()
        );
        // A replaced journal is re-read from the start.
        std::fs::write(
            root.join("log").join("journal.jsonl"),
            "{\"kind\":\"user\",\"text\":\"New file\"}\n",
        )
        .unwrap();
        let page = index.page(&root, "", false).unwrap();
        assert_eq!(
            page["history"],
            serde_json::to_value(history(&root)).unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_page_keeps_an_oversized_turn_whole_and_retries_an_incomplete_line() {
        let root = temp_root("history-oversized");
        append_journal(
            &root,
            &[
                json!({"kind": "user", "text": "Earlier"}),
                json!({"kind": "assistant", "text": "First answer"}),
                json!({"kind": "user", "text": "Long task"}),
                json!({"kind": "assistant", "text": "x".repeat(HistoryIndex::BYTES as usize)}),
                json!({"kind": "tool_call", "tool": "bash", "args": "{}"}),
            ],
        );
        let result = json!({"kind": "tool_result", "tool": "bash", "exit_code": 0}).to_string();
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(root.join("log").join("journal.jsonl"))
            .unwrap();
        write!(file, "{}", &result[..12]).unwrap();
        drop(file);
        let index = HistoryIndex::new();
        let page = index.page(&root, "", false).unwrap();
        assert!(page["older"].is_string());
        assert_eq!(page["history"][0]["n"], json!(1));
        assert_eq!(
            page["history"].as_array().unwrap().last().unwrap()["done"],
            json!(false)
        );
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(root.join("log").join("journal.jsonl"))
            .unwrap();
        writeln!(file, "{}", &result[12..]).unwrap();
        drop(file);
        let page = index.page(&root, "", false).unwrap();
        assert_eq!(
            page["history"].as_array().unwrap().last().unwrap()["done"],
            json!(true)
        );
        let older = index
            .page(&root, page["older"].as_str().unwrap(), false)
            .unwrap();
        let mut combined = older["history"].as_array().unwrap().clone();
        combined.extend(page["history"].as_array().unwrap().iter().cloned());
        assert_eq!(
            Value::Array(combined),
            serde_json::to_value(history(&root)).unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_replays_the_journal_shapes() {
        let root = temp_root("history");
        let log = root.join("log");
        std::fs::create_dir_all(&log).unwrap();
        let lines = [
            json!({"kind": "user", "text": "hello", "ts": 1.0}),
            json!({"kind": "assistant", "text": "hi there", "ts": 2.0}),
            json!({"kind": "turn_end", "status": "replied", "summary": "", "ts": 3.0}),
            json!({"kind": "user", "text": "run it", "ts": 4.0}),
            json!({"kind": "bash", "args": "{\"command\": \"ls\"}", "ts": 5.0}),
            json!({"kind": "bash_result", "exit_code": 0, "duration_s": 0.5,
                   "output": log.join("out.txt").to_string_lossy(), "ts": 6.0}),
        ];
        std::fs::write(log.join("out.txt"), "$ ls\nfile.txt\n").unwrap();
        std::fs::write(
            log.join("journal.jsonl"),
            lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let shown = history(&root);
        let kinds: Vec<&str> = shown
            .iter()
            .map(|e| e["type"].as_str().unwrap_or_default())
            .collect();
        assert!(kinds.contains(&"user"), "{kinds:?}");
        assert!(kinds.contains(&"assistant"), "{kinds:?}");
        assert!(kinds.contains(&"turn_end"), "{kinds:?}");
        let users: Vec<&Map<String, Value>> = shown
            .iter()
            .filter(|e| e["type"] == json!("user"))
            .collect();
        assert_eq!(users[0]["n"], json!(0));
        assert_eq!(users[1]["n"], json!(1));
        if let Some(tool) = shown.iter().find(|e| e["type"] == json!("tool")) {
            assert_eq!(tool["name"], json!("bash"));
        }
    }

    #[test]
    fn history_keeps_one_refusal_turn_end_with_its_summary() {
        let root = temp_root("refusal");
        let log = root.join("log");
        std::fs::create_dir_all(&log).unwrap();
        let lines = [
            json!({"kind": "user", "text": "hi", "ts": 1.0}),
            json!({"kind": "refusal", "details": {"category": "x"}, "ts": 2.0}),
            json!({"kind": "turn_end", "status": "stopped_refusal",
                   "summary": "declined (x)", "ts": 3.0}),
            json!({"kind": "user", "text": "again", "ts": 4.0}),
            json!({"kind": "turn_end", "status": "stopped_usage_limit",
                   "summary": "Usage limit reached", "ts": 5.0}),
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
        let shown = history(&root);
        let ends: Vec<&Map<String, Value>> = shown
            .iter()
            .filter(|e| e["type"] == json!("turn_end"))
            .collect();
        assert_eq!(ends.len(), 2, "{shown:?}");
        assert_eq!(ends[0]["summary"], json!("declined (x)"));
        assert_eq!(ends[1]["status"], json!("stopped_usage_limit"));
        assert_eq!(ends[1]["summary"], json!("Usage limit reached"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_restores_old_format_truncated_args_byte_exact() {
        // Before 0.1 the journal kept only the first 3000 characters of a
        // tool call's args JSON; the whole call is restored from
        // transcript.json. The serialized history must not change.
        let root = temp_root("oldargs");
        let log = root.join("log");
        std::fs::create_dir_all(&log).unwrap();
        let command = format!("echo {}", "x".repeat(4000));
        let whole_args = format!("{{\"command\": \"{command}\"}}");
        let cut_args: String = whole_args.chars().take(3000).collect();
        std::fs::write(log.join("out.txt"), format!("$ {command}\ndone\n")).unwrap();
        let lines = [
            json!({"kind": "user", "text": "run it", "ts": 1.0}),
            json!({"kind": "tool_call", "tool": "bash", "args": cut_args, "ts": 2.0}),
            json!({"kind": "tool_result", "tool": "bash", "exit_code": 0,
                   "duration_s": 0.5, "output": log.join("out.txt").to_string_lossy(),
                   "ts": 3.0}),
            json!({"kind": "assistant", "text": "done", "ts": 4.0}),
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
        std::fs::write(
            root.join("transcript.json"),
            json!({"items": [
                {"type": "function_call", "call_id": "c1", "name": "bash",
                 "arguments": whole_args}
            ]})
            .to_string(),
        )
        .unwrap();
        let shown = serde_json::to_string(&history(&root)).unwrap();
        let expected = format!(
            "[{{\"type\":\"user\",\"text\":\"run it\",\"queued\":false,\"images\":0,\
             \"at\":1.0,\"pictures\":[],\"n\":0}},\
             {{\"type\":\"tool\",\"name\":\"bash\",\"args\":{{\"command\":\"{command}\"}},\
             \"done\":true,\"ok\":true,\"status\":\"0.5s\",\"at\":3.0,\"output\":\"done\"}},\
             {{\"type\":\"assistant\",\"text\":\"done\",\"at\":4.0}}]"
        );
        assert_eq!(shown, expected);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_pictures_and_field_defaults_byte_exact() {
        // Image pairing by ts (first match wins; 1 and 1.0 are different
        // timestamps) and the defaults for missing/odd fields, serialized
        // exactly as before.
        let root = temp_root("picdefaults");
        let log = root.join("log");
        let images = root.join("images");
        std::fs::create_dir_all(&log).unwrap();
        std::fs::create_dir_all(&images).unwrap();
        for name in ["0001.png", "0002.png", "0003.png"] {
            std::fs::write(images.join(name), b"x").unwrap();
        }
        std::fs::write(log.join("out.txt"), "$ ls\nfile\n").unwrap();
        let lines = [
            json!({"kind": "user", "text": "a", "ts": 1, "images": 1}),
            json!({"kind": "user", "text": "b", "ts": 1.0, "images": 1}),
            json!({"kind": "user", "text": "c", "ts": 1, "images": 1}),
            json!({"kind": "user", "text": "d", "ts": "s", "images": 5}),
            json!({"kind": "user", "text": "e", "images": 1}),
            json!({"kind": "assistant", "text": "hi", "ts": 2}),
            json!({"kind": "interrupt", "ts": 3}),
            json!({"kind": "tool_call", "tool": "bash",
                   "args": "{\"command\": \"ls\"}"}),
            json!({"kind": "tool_result", "tool": "bash", "exit_code": "0",
                   "duration_s": "1.26",
                   "output": log.join("out.txt").to_string_lossy(), "ts": 4}),
            json!({"kind": "tool_call", "tool": "bash",
                   "args": "{\"command\": \"ec"}),
            json!({"kind": "user", "text": "again", "ts": 5}),
            json!({"kind": "tool_call", "tool": "apply_patch", "args": "{}"}),
            json!({"kind": "assistant", "text": "ok", "ts": 6}),
            json!({"kind": "tool_call", "tool": "spawn_subagent", "args": "{}"}),
            json!({"kind": "tool_result", "tool": "spawn_subagent",
                   "output": "sub out", "duration_s": 2}),
            json!({"kind": "transcript_edit", "tokens_before": 10,
                   "tokens_after_est": 5, "items_before": 3, "items_after": 2}),
            json!({"kind": "compaction", "tokens_before": 1000,
                   "estimated_tokens_after": 10}),
            json!({"kind": "refusal"}),
            json!({"kind": "changes", "files": ["f.rs"], "commit": "abc"}),
            json!({"kind": "turn_end", "status": "ok"}),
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
        let shown = serde_json::to_string(&history(&root)).unwrap();
        let expected = concat!(
            "[{\"type\":\"user\",\"text\":\"a\",\"queued\":false,\"images\":1,",
            "\"at\":1,\"pictures\":[\"0001.png\"],\"n\":0},",
            "{\"type\":\"user\",\"text\":\"b\",\"queued\":false,\"images\":1,",
            "\"at\":1.0,\"pictures\":[\"0002.png\"],\"n\":1},",
            "{\"type\":\"user\",\"text\":\"c\",\"queued\":false,\"images\":1,",
            "\"at\":1,\"pictures\":[\"0001.png\"],\"n\":2},",
            "{\"type\":\"user\",\"text\":\"d\",\"queued\":false,\"images\":5,",
            "\"at\":\"s\",\"pictures\":[],\"n\":3},",
            "{\"type\":\"user\",\"text\":\"e\",\"queued\":false,\"images\":1,",
            "\"at\":null,\"pictures\":[],\"n\":4},",
            "{\"type\":\"assistant\",\"text\":\"hi\",\"at\":2,\"cut\":true},",
            "{\"type\":\"interrupt\",\"at\":3},",
            "{\"type\":\"tool\",\"name\":\"bash\",\"args\":{\"command\":\"ls\"},",
            "\"done\":true,\"ok\":true,\"status\":\"1.3s\",\"at\":4,",
            "\"output\":\"file\"},",
            "{\"type\":\"tool\",\"name\":\"bash\",",
            "\"args\":{\"command\":\"ec\",\"_partial\":true},",
            "\"done\":false,\"ok\":true,\"status\":\"\",\"at\":null},",
            "{\"type\":\"user\",\"text\":\"again\",\"queued\":false,\"images\":0,",
            "\"at\":5,\"pictures\":[],\"n\":5},",
            "{\"type\":\"tool\",\"name\":\"apply_patch\",\"args\":{},",
            "\"done\":false,\"ok\":false,\"status\":\"no result\",\"at\":null},",
            "{\"type\":\"assistant\",\"text\":\"ok\",\"at\":6},",
            "{\"type\":\"tool\",\"name\":\"spawn_subagent\",\"args\":{},",
            "\"done\":true,\"ok\":true,\"status\":\"2.0s\",\"at\":null,",
            "\"output\":\"sub out\"},",
            "{\"type\":\"context_edit\",\"you\":false,",
            "\"note\":\"10 → ≈5 tokens (-50%)\",",
            "\"tokens_before\":10,\"tokens_after\":5},",
            "{\"type\":\"compaction\",",
            "\"note\":\"Context compacted: 1,000 → ~10 tokens; ",
            "original transcript archived\"},",
            "{\"type\":\"turn_end\",\"status\":\"stopped_refusal\",",
            "\"summary\":\"\"},",
            "{\"type\":\"changes\",\"files\":[\"f.rs\"],\"commit\":\"abc\",",
            "\"to\":null},",
            "{\"type\":\"turn_end\",\"status\":\"ok\",\"summary\":\"\",",
            "\"at\":null}]"
        );
        assert_eq!(shown, expected);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn observe_projects_trace_fields_and_reasoning_metadata() {
        let root = temp_root("observe-trace");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        ctl.inner.observe(
            "stream",
            &json!({
                "event": "response.reasoning_summary_text.delta",
                "data": {
                    "delta": "thinking",
                    "thought_id": "thought-1",
                    "started_at_ms": 10,
                    "ended_at_ms": 11,
                    "thought_done": true,
                },
            }),
        );
        ctl.inner.observe(
            "tool_start",
            &json!({
                "name": "mystery", "args": {}, "call_id": "call-1",
                "started_at_ms": 20,
            }),
        );
        ctl.inner.observe(
            "tool_end",
            &json!({
                "name": "mystery", "result": "unknown tool mystery", "call_id": "call-1",
                "tool_state": "unknown", "started_at_ms": 20, "ended_at_ms": 22,
                "duration_ms": 2,
            }),
        );
        ctl.inner.observe(
            "tool_end",
            &json!({"name": "spawn_subagent", "result": "failed to spawn",
                    "tool_state": "failed", "call_id": "call-4"}),
        );
        let events = ctl.replay_after(0).unwrap();
        assert_eq!(events[3]["ok"], json!(false));
        assert_eq!(events[3]["output"], json!("failed to spawn"));
        assert_eq!(events[0]["type"], json!("reasoning"));
        assert_eq!(events[0]["thought_id"], json!("thought-1"));
        assert_eq!(events[0]["thought_done"], json!(true));
        assert_eq!(events[1]["type"], json!("tool_start"));
        assert_eq!(events[1]["call_id"], json!("call-1"));
        assert_eq!(events[2]["type"], json!("tool_end"));
        assert_eq!(events[2]["ok"], json!(false));
        assert_eq!(events[2]["tool_state"], json!("unknown"));
        assert_eq!(events[2]["duration_ms"], json!(2));
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opening_snapshot_retains_user_echo_before_journal_write() {
        let root = temp_root("user-before-journal");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        ctl.emit(obj(json!({"type":"user", "text":"new", "n":0})));
        let opened = ctl.opening_history(true).unwrap();
        assert_eq!(
            opened["history"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["type"] == "user")
                .count(),
            1
        );
        append_journal(ctl.dir(), &[json!({"kind":"progress_reminder", "count":1})]);
        let opened = ctl.opening_history(true).unwrap();
        assert_eq!(
            opened["history"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["type"] == "user")
                .count(),
            1
        );
        append_journal(
            ctl.dir(),
            &[json!({"kind":"user", "text":"new", "turn_id":"new"})],
        );
        let opened = ctl.opening_history(true).unwrap();
        let users: Vec<_> = opened["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "user")
            .collect();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0]["turn_id"], "new");
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn live_turn_identity_uses_its_user_journal_record_not_a_late_decision() {
        let root = temp_root("judge-live-identity");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        append_journal(
            ctl.dir(),
            &[json!({"kind":"user", "text":"previous", "turn_id":"old"})],
        );
        ctl.emit(obj(json!({"type":"user", "text":"new", "n":1})));
        // A decision can arrive before the new user is journaled: it must not
        // provide or consume the identity of the new turn.
        ctl.inner.observe(
            "judge_decision",
            &json!({"judge_id":"late", "turn_id":"old", "decision":"old"}),
        );
        assert!(!ctl
            .replay_after(0)
            .unwrap()
            .iter()
            .any(|e| e["type"] == "turn_identity"));
        append_journal(
            ctl.dir(),
            &[json!({"kind":"user", "text":"new", "turn_id":"new"})],
        );
        ctl.inner.observe(
            "judge_decision",
            &json!({"judge_id":"j2", "turn_id":"new", "decision":"new"}),
        );
        let events = ctl.replay_after(0).unwrap();
        let identity = events
            .iter()
            .position(|e| e["type"] == "turn_identity")
            .unwrap();
        let decision = events
            .iter()
            .position(|e| e.get("judge_id") == Some(&json!("j2")))
            .unwrap();
        assert!(identity < decision);
        assert_eq!(events[identity]["n"], 1);
        assert_eq!(events[identity]["turn_id"], "new");
        let seq = events[identity]["seq"].as_i64().unwrap();
        assert_eq!(ctl.replay_after(seq - 1).unwrap()[0]["turn_id"], "new");
        assert_eq!(
            history(ctl.dir()).iter().find(|e| e["n"] == 1).unwrap()["turn_id"],
            "new"
        );
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn judge_decisions_survive_live_replay_history_and_pagination() {
        let root = temp_root("judge-history");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        let first = json!({"turn_id":"t1", "judge_id":"j1", "turn":1,
            "decision":"completion", "backend":"jev:model", "mode":"shadow",
            "applied":false, "probability":{"done":0.91}, "verdict":{"done":"yes"}});
        let second = json!({"turn_id":"t2", "judge_id":"j2", "turn":2,
            "decision":"continue", "backend":"jev:model", "mode":"active",
            "applied":true, "probability":{"safe":0.98}, "verdict":{"safe":"yes"}});
        ctl.inner.observe("judge_decision", &first);
        let events = ctl.replay_after(0).unwrap();
        let event = events
            .iter()
            .find(|e| e["type"] == "judge_decision")
            .unwrap();
        assert_eq!(event["probability"], first["probability"]);
        assert_eq!(event["verdict"], first["verdict"]);
        assert_eq!(event["applied"], false);
        append_journal(
            ctl.dir(),
            &[
                json!({"kind":"user", "text":"first", "turn_id":"t1"}),
                {
                    let mut e = first.clone();
                    e["kind"] = json!("judge_decision");
                    e
                },
                json!({"kind":"assistant", "text":"one"}),
                json!({"kind":"user", "text":"second", "turn_id":"t2"}),
                {
                    let mut e = second.clone();
                    e["kind"] = json!("judge_decision");
                    e
                },
                json!({"kind":"assistant", "text":"two"}),
            ],
        );
        let rows = history(ctl.dir());
        let decisions: Vec<_> = rows
            .iter()
            .filter(|e| e["type"] == "judge_decision")
            .collect();
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0]["turn_id"], "t1");
        assert_eq!(decisions[1]["probability"], second["probability"]);
        assert_eq!(decisions[1]["applied"], true);
        let snapshot = ctl.opening_history(false).unwrap();
        assert_eq!(
            snapshot["history"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["type"] == "judge_decision")
                .count(),
            2
        );
        let page = ctl.opening_history(true).unwrap();
        assert_eq!(
            page["history"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["type"] == "judge_decision")
                .count(),
            2
        );
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_keeps_tool_before_its_judge_decision_and_pairs_the_result() {
        let root = temp_root("judge-tool-order");
        let output = root.join("output.txt");
        std::fs::write(&output, "result").unwrap();
        append_journal(
            &root,
            &[
                json!({"kind":"user", "text":"go", "turn_id":"t1"}),
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"c1"}),
                json!({"kind":"judge_decision", "turn_id":"t1", "judge_id":"j1", "decision":"test_log", "mode":"shadow"}),
                json!({"kind":"tool_result", "tool":"bash", "call_id":"c1", "output":output.to_string_lossy(), "exit_code":0}),
            ],
        );
        let shown = history(&root);
        assert_eq!(
            shown
                .iter()
                .map(|row| row["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["user", "tool", "judge_decision"]
        );
        assert_eq!(shown[1]["call_id"], "c1");
        assert_eq!(shown[1]["output"], "result");
        assert_eq!(shown[1]["done"], true);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_projects_trace_fields_and_keeps_old_tool_records_compatible() {
        let root = temp_root("history-trace");
        append_journal(
            &root,
            &[
                json!({
                    "kind": "tool_call", "tool": "mystery", "args": "{}",
                    "call_id": "call-2", "started_at_ms": 20,
                }),
                json!({
                    "kind": "tool_result", "tool": "mystery", "output": "unknown tool mystery",
                    "call_id": "call-2", "tool_state": "unknown", "started_at_ms": 20,
                    "ended_at_ms": 22, "duration_ms": 2, "ts": 3,
                }),
                json!({"kind": "tool_call", "tool": "missing", "args": "{}",
                       "call_id": "call-3", "started_at_ms": 25}),
                json!({"kind": "trace_tool_end", "tool": "missing", "call_id": "call-3",
                       "tool_state": "failed", "started_at_ms": 25,
                       "ended_at_ms": 26, "duration_ms": 1}),
                json!({
                    "kind": "reasoning", "text": "thinking", "thought_id": "thought-2",
                    "started_at_ms": 30, "ended_at_ms": 31, "thought_done": true,
                }),
                json!({"kind": "tool_call", "tool": "bash", "args": "{}"}),
                json!({
                    "kind": "tool_result", "tool": "bash", "exit_code": 0,
                    "output": "", "duration_s": 0.1,
                }),
            ],
        );
        let shown = history(&root);
        let mystery = shown
            .iter()
            .find(|entry| entry["type"] == json!("tool") && entry["name"] == json!("mystery"))
            .unwrap();
        assert_eq!(mystery["call_id"], json!("call-2"));
        assert_eq!(mystery["tool_state"], json!("unknown"));
        assert_eq!(mystery["ok"], json!(false));
        assert_eq!(mystery["duration_ms"], json!(2));
        assert_eq!(mystery["output"], json!("unknown tool mystery"));
        let missing = shown
            .iter()
            .find(|entry| entry["name"] == json!("missing"))
            .unwrap();
        assert_eq!(missing["done"], json!(true));
        assert_eq!(missing["ok"], json!(false));
        assert_eq!(missing["status"], json!("failed"));
        let thought = shown
            .iter()
            .find(|entry| entry["type"] == json!("thought"))
            .unwrap();
        assert_eq!(thought["thought_id"], json!("thought-2"));
        assert_eq!(thought["thought_done"], json!(true));
        let old = shown
            .iter()
            .find(|entry| entry["type"] == json!("tool") && entry["name"] == json!("bash"))
            .unwrap();
        assert!(old.get("call_id").is_none());
        assert_eq!(old["ok"], json!(true));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn doing_keeps_active_tool_call_id() {
        let active = doing(
            &obj(json!({
                "type": "tool_start", "name": "bash", "call_id": "live-1",
                "args": {"command": "printf x"}
            })),
            None,
        )
        .unwrap();
        assert_eq!(active["call_id"], json!("live-1"));
    }

    #[test]
    fn history_reads_top_level_trace_output_and_terminal_state() {
        let root = temp_root("history-top-level-trace");
        append_journal(
            &root,
            &[
                json!({
                    "kind": "tool_call", "tool": "custom", "args": "{}",
                    "call_id": "c1", "started_at_ms": 10,
                }),
                json!({
                    "kind": "trace_tool_end", "tool": "custom", "call_id": "c1",
                    "tool_state": "cancelled", "started_at_ms": 10, "ended_at_ms": 12,
                    "duration_ms": 2, "output": "partial output",
                }),
            ],
        );
        let item = history(&root)
            .into_iter()
            .find(|e| e.get("name") == Some(&json!("custom")))
            .unwrap();
        assert_eq!(item["done"], json!(true));
        assert_eq!(item["ok"], json!(false));
        assert_eq!(item["status"], json!("cancelled"));
        assert_eq!(item["output"], json!("partial output"));
        assert_eq!(item["duration_ms"], json!(2));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn new_tool_call_without_terminal_state_is_not_success() {
        let root = temp_root("history-active-trace");
        append_journal(
            &root,
            &[
                json!({"kind": "tool_call", "tool": "custom", "args": "{}",
                    "call_id": "active", "started_at_ms": 10}),
                json!({"kind": "tool_call", "tool": "bash", "args": "{}",
                    "call_id": "active-bash", "started_at_ms": 11}),
            ],
        );
        let item = history(&root)
            .into_iter()
            .find(|e| e.get("name") == Some(&json!("custom")))
            .unwrap();
        assert_eq!(item["done"], json!(false));
        assert_eq!(item["ok"], json!(false));
        let bash = history(&root)
            .into_iter()
            .find(|e| e.get("name") == Some(&json!("bash")))
            .unwrap();
        assert_eq!(bash["done"], json!(false));
        assert_eq!(bash["ok"], json!(false));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn history_projects_colliding_tool_names_from_real_journal_records() {
        let root = temp_root("history-colliding-tools");
        let mut records = vec![json!({"kind": "user", "text": "first", "ts": 1})];
        for (i, name) in [
            "user",
            "reasoning",
            "turn_end",
            "rewind",
            "assistant",
            "finish",
        ]
        .iter()
        .enumerate()
        {
            let id = format!("call-{i}");
            records.push(json!({"kind": "tool_call", "tool": name, "args": "{}",
                "call_id": id, "started_at_ms": 10}));
            records.push(
                json!({"kind": "trace_tool_end", "tool": name, "call_id": id,
                "tool_state": "failed", "output": format!("unknown tool {name}"),
                "started_at_ms": 10, "ended_at_ms": 12, "duration_ms": 2}),
            );
        }
        records.push(json!({"kind": "user", "text": "second", "ts": 2}));
        append_journal(&root, &records);
        let shown = history(&root);
        assert_eq!(shown.len(), 8, "{shown:?}");
        assert_eq!(shown[0]["n"], json!(0));
        assert_eq!(shown[7]["n"], json!(1));
        for (entry, name) in shown[1..7].iter().zip([
            "user",
            "reasoning",
            "turn_end",
            "rewind",
            "assistant",
            "finish",
        ]) {
            assert_eq!(entry["type"], json!("tool"));
            assert_eq!(entry["name"], json!(name));
            assert_eq!(entry["done"], json!(true));
            assert_eq!(entry["ok"], json!(false));
            assert_eq!(entry["output"], json!(format!("unknown tool {name}")));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn history_uses_terminal_output_when_result_or_bash_archive_is_missing() {
        let root = temp_root("history-trace-fallback");
        let missing = root.join("missing-bash-output");
        append_journal(
            &root,
            &[
                json!({"kind":"tool_call", "tool":"custom", "args":"{}", "call_id":"a", "started_at_ms":10}),
                json!({"kind":"trace_tool_end", "tool":"custom", "call_id":"a", "tool_state":"failed",
                "output":"validation error", "started_at_ms":10, "ended_at_ms":11, "duration_ms":1}),
                json!({"kind":"tool_call", "tool":"bash", "args":"{\"command\":\"echo x\"}", "call_id":"b", "started_at_ms":20}),
                json!({"kind":"tool_result", "tool":"bash", "call_id":"b", "exit_code":2,
                "duration_s":0.1, "output":missing, "ts":1}),
                json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"b", "tool_state":"failed",
                "output":"some error\n[exit 2, 0.1s]", "started_at_ms":20, "ended_at_ms":21, "duration_ms":1}),
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"c", "started_at_ms":30}),
                json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"c", "tool_state":"failed",
                "output":"invalid command", "started_at_ms":30, "ended_at_ms":31, "duration_ms":1}),
                json!({"kind":"tool_call", "tool":"spawn_subagent", "args":"{}", "call_id":"d", "started_at_ms":40}),
                json!({"kind":"trace_tool_end", "tool":"spawn_subagent", "call_id":"d", "tool_state":"cancelled",
                "started_at_ms":40, "ended_at_ms":41, "duration_ms":1}),
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"e", "started_at_ms":50}),
                json!({"kind":"tool_result", "tool":"bash", "call_id":"e", "output":missing, "duration_s":0.1}),
                json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"e", "tool_state":"unknown",
                "started_at_ms":50, "ended_at_ms":51, "duration_ms":1}),
            ],
        );
        let shown = history(&root);
        assert_eq!(shown.len(), 5, "{shown:?}");
        assert_eq!(shown[0]["output"], json!("validation error"));
        assert_eq!(shown[1]["output"], json!("some error"));
        assert_eq!(shown[2]["output"], json!("invalid command"));
        assert!(shown[3].get("output").is_none() || shown[3]["output"].is_null());
        assert_eq!(shown[3]["status"], json!("cancelled"));
        assert_eq!(shown[4]["tool_state"], json!("unknown"));
        assert_eq!(shown[4]["output"], Value::Null);
        for entry in &shown {
            assert_eq!(entry["ok"], json!(false), "{entry:?}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn history_bash_without_exit_code_does_not_default_to_success() {
        let root = temp_root("history-bash-no-exit");
        append_journal(
            &root,
            &[
                json!({"kind":"tool_call", "tool":"bash", "args":"{}"}),
                json!({"kind":"tool_result", "tool":"bash", "duration_s":0.1, "output":""}),
            ],
        );
        let shown = history(&root);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0]["type"], json!("tool"));
        assert_eq!(shown[0]["ok"], json!(false));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn bash_result_with_only_exit_tail_has_no_output() {
        assert_eq!(
            bash_parts("[exit 0, 0.1s]"),
            (String::new(), true, "0.1s".into())
        );
        assert_eq!(
            bash_parts("[exit 1, 0.2s]"),
            (String::new(), false, "exit 1 · 0.2s".into())
        );
    }

    #[test]
    fn live_cancelled_and_unknown_tools_keep_missing_and_streamed_output() {
        let root = temp_root("live-tool-missing-output");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        ctl.inner.observe(
            "tool_end",
            &json!({"name":"bash", "result":null,
            "call_id":"cancelled", "tool_state":"cancelled", "ended_at_ms":12}),
        );
        ctl.inner.observe(
            "tool_end",
            &json!({"name":"bash", "result":null,
            "call_id":"unknown", "tool_state":"unknown", "ended_at_ms":13}),
        );
        ctl.inner.emit(obj(
            json!({"type":"tool_output", "call_id":"partial", "delta":"partial"}),
        ));
        ctl.inner.observe(
            "tool_end",
            &json!({"name":"bash", "result":null,
            "call_id":"partial", "tool_state":"cancelled", "ended_at_ms":14}),
        );
        let events = ctl.replay_after(0).unwrap();
        let tools = events
            .iter()
            .filter(|event| event["type"] == "tool_end")
            .collect::<Vec<_>>();
        assert_eq!(tools[0]["status"], json!("cancelled"));
        assert_eq!(tools[0]["output"], Value::Null);
        assert_eq!(tools[0]["ok"], json!(false));
        assert_eq!(tools[1]["output"], Value::Null);
        assert_ne!(tools[1]["status"], json!("not run"));
        assert_eq!(tools[2]["output"], json!("partial"));
        assert_eq!(tools[2]["status"], json!("cancelled"));
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn opening_history_pairs_the_streamed_reply_with_its_cursor() {
        // Upstream 4eab151: a conversation opened while the model writes has
        // the reply so far, and what follows the cursor neither repeats nor
        // loses text; once the assistant record is journaled, said is empty.
        let root = temp_root("opening");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let directory = session::create(Some(&root), true, None, true, None, false).unwrap();
        let ctl = Controller::new(&directory, &root).unwrap();
        let say = |text: &str| {
            ctl.inner.observe(
                "stream",
                &json!({"event": "response.output_text.delta", "data": {"delta": text}}),
            );
        };
        let opened = ctl.opening_history(false).unwrap();
        assert_eq!(opened["said"], json!(""));
        assert_eq!(opened["seq"], json!(ctl.seq()));
        ctl.inner.observe("model_call", &json!({"turn": 1}));
        say("Half of ");
        let opened = ctl.opening_history(true).unwrap();
        assert_eq!(opened["said"], json!("Half of "));
        let seq = opened["seq"].as_i64().unwrap();
        say("a reply");
        let replay = ctl.replay_after(seq).unwrap();
        let deltas: Vec<&str> = replay
            .iter()
            .filter(|e| e["type"] == json!("text"))
            .map(|e| e["delta"].as_str().unwrap())
            .collect();
        assert_eq!(deltas, ["a reply"]);
        assert_eq!(
            ctl.opening_history(false).unwrap()["said"],
            json!("Half of a reply")
        );
        // In memory only is not in history yet; journaled, it is history's.
        append_journal(
            &directory,
            &[json!({"kind": "assistant", "text": "Half of a reply"})],
        );
        let opened = ctl.opening_history(false).unwrap();
        assert_eq!(opened["said"], json!(""));
        assert!(opened["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == json!("assistant")));
        // A turn that ends in error is not a reply being written any more.
        ctl.inner.observe("model_call", &json!({"turn": 2}));
        say("Cut off");
        ctl.emit(obj(
            json!({"type": "turn_end", "status": "error", "summary": "no connection"}),
        ));
        assert_eq!(ctl.opening_history(true).unwrap()["said"], json!(""));
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage3_history_snapshot_and_elapsed_survive_rewind_and_torn_records() {
        let root = temp_root("stage3-history");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        let dir = ctl.inner.dir.clone();
        let summary = json!({"turn_id":"t1", "duration_ms":1234, "usage_complete":true,
            "usage":{"fresh_input":10, "output":5, "cache_read":3, "cache_write":2}});
        append_journal(
            &dir,
            &[
                json!({"kind":"user", "text":"first", "turn_id":"t1"}),
                json!({"kind":"assistant", "text":"hello"}),
                json!({"kind":"turn_summary", "turn_summary":summary}),
                json!({"kind":"user", "text":"old"}),
            ],
        );
        let snap = ctl.opening_history(true).unwrap();
        assert_eq!(
            snap["session_elapsed"],
            json!({"duration_ms":1234, "complete":false})
        );
        assert!(snap["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["turn_summary"] == summary));
        append_journal(&dir, &[json!({"kind":"rewind", "users":1})]);
        assert_eq!(
            session_elapsed(&dir),
            Some(json!({"duration_ms":1234, "complete":true}))
        );
        use std::io::Write;
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(dir.join("log/journal.jsonl"))
                .unwrap(),
            "{{torn"
        )
        .unwrap();
        assert_eq!(
            session_elapsed(&dir),
            Some(json!({"duration_ms":1234, "complete":false}))
        );
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage3_elapsed_ignores_mismatched_and_orphan_summaries() {
        let root = temp_root("stage3-orphan");
        append_journal(
            &root,
            &[
                json!({"kind":"user","text":"a","turn_id":"a"}),
                json!({"kind":"turn_summary","turn_summary":{"turn_id":"not-a","duration_ms":999}}),
                json!({"kind":"user","text":"b","turn_id":"b"}),
                json!({"kind":"turn_summary","turn_summary":{"turn_id":"b","duration_ms":10}}),
                json!({"kind":"turn_summary","turn_summary":{"turn_id":"b","duration_ms":10}}),
            ],
        );
        assert_eq!(
            session_elapsed(&root),
            Some(json!({"duration_ms":10,"complete":false}))
        );
        let rows = history(&root);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains_key("turn_summary"))
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stage3_terminal_event_contains_same_summary_as_history() {
        let root = temp_root("stage3-live");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        let dir = ctl.inner.dir.clone();
        let summary = json!({"turn_id":"live", "duration_ms":900, "usage_complete":false,
            "usage":{"output":5}});
        append_journal(
            &dir,
            &[
                json!({"kind":"user", "text":"go", "turn_id":"live"}),
                json!({"kind":"assistant", "text":"ok"}),
                json!({"kind":"turn_summary", "turn_summary":summary}),
            ],
        );
        ctl.inner
            .observe("turn_summary", &json!({"turn_summary":summary}));
        ctl.emit(obj(json!({"type":"turn_end", "status":"replied"})));
        let replay = ctl.replay_after(0).unwrap();
        assert_eq!(replay.last().unwrap()["turn_summary"], summary);
        assert_eq!(
            replay.last().unwrap()["session_elapsed"],
            json!({"duration_ms":900, "complete":true})
        );
        ctl.emit(obj(
            json!({"type":"turn_end", "status":"error", "summary":"not sent"}),
        ));
        let replay = ctl.replay_after(0).unwrap();
        assert_eq!(
            replay.last().unwrap()["session_elapsed"],
            json!({"duration_ms":900, "complete":true})
        );
        assert!(replay.last().unwrap().get("turn_summary").is_none());
        assert!(ctl.opening_history(true).unwrap()["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["turn_summary"] == summary));
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage3_paged_history_keeps_each_turn_summary() {
        let root = temp_root("stage3-pages");
        for n in 0..55 {
            append_journal(
                &root,
                &[
                    json!({"kind":"user", "text":format!("q{n}"), "turn_id":format!("t{n}")}),
                    json!({"kind":"assistant", "text":format!("a{n}")}),
                    json!({"kind":"turn_summary", "turn_summary":{"turn_id":format!("t{n}"), "duration_ms":n}}),
                ],
            );
        }
        let index = HistoryIndex::new();
        let mut page = index.page(&root, "", false).unwrap();
        let mut count = 0;
        loop {
            count += page["history"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e.get("turn_summary").is_some())
                .count();
            let Some(cursor) = page["older"].as_str().map(str::to_string) else {
                break;
            };
            page = index.page(&root, &cursor, false).unwrap();
        }
        assert_eq!(count, 55);
        assert_eq!(
            session_elapsed(&root),
            Some(json!({"duration_ms":1485, "complete":true}))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opening_history_carries_visible_thought_metadata_at_its_cursor() {
        let root = temp_root("opening-thought-trace");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        ctl.inner.observe("model_call", &json!({"turn": 1}));
        ctl.inner.observe(
            "stream",
            &json!({
                "event": "response.reasoning_summary_text.delta",
                "data": {"delta": "   "}, "thought_id": "empty", "started_at_ms": 1
            }),
        );
        let empty = ctl.opening_history(true).unwrap();
        assert_eq!(
            empty["thought_traces"],
            json!([
                {"thought_id":"empty", "started_at_ms":1, "text":"   "}
            ])
        );
        ctl.inner.observe(
            "stream",
            &json!({
                "event": "response.reasoning_summary_text.delta",
                "data": {"delta": "private text"}, "thought_id": "t1", "started_at_ms": 10
            }),
        );
        let active = ctl.opening_history(true).unwrap();
        assert_eq!(
            active["thought_traces"],
            json!([
                {"thought_id":"empty", "started_at_ms":1, "text":"   "},
                {"thought_id":"t1", "started_at_ms":10, "text":"private text"}
            ])
        );
        assert!(active["thought_traces"]
            .to_string()
            .contains("private text"));
        let cursor = active["seq"].as_i64().unwrap();
        ctl.inner.observe(
            "stream",
            &json!({
                "event": "response.reasoning_summary_part.done", "data": {}, "thought_id": "t1",
                "started_at_ms": 10, "ended_at_ms": 20, "thought_done": true
            }),
        );
        let replay = ctl.replay_after(cursor).unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0]["type"], "block_end");
        assert_eq!(replay[0]["thought_id"], "t1");
        assert_eq!(replay[0]["thought_done"], true);
        let done = ctl.opening_history(true).unwrap();
        assert_eq!(
            done["thought_traces"],
            json!([
                {"thought_id":"empty", "started_at_ms":1, "text":"   "},
                {"thought_id":"t1", "started_at_ms":10, "ended_at_ms":20, "thought_done":true, "text":"private text"}
            ])
        );
        ctl.emit(obj(json!({"type":"retry", "attempt":1})));
        assert_eq!(
            ctl.opening_history(true).unwrap()["thought_traces"],
            json!([])
        );
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn thought_prefixes_survive_snapshots_and_match_history() {
        let root = temp_root("thought-prefixes");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        ctl.inner.observe("model_call", &json!({"turn": 1}));
        let delta = |id: &str, text: &str| {
            ctl.inner.observe(
                "stream",
                &json!({
                    "event": "response.reasoning_summary_text.delta", "data": {"delta": text},
                    "thought_id": id, "started_at_ms": 10
                }),
            )
        };
        delta("a", " \n");
        delta("b", "\t");
        let before = ctl.opening_history(true).unwrap();
        assert_eq!(
            before["thought_traces"],
            json!([
                {"thought_id":"a", "started_at_ms":10, "text":" \n"},
                {"thought_id":"b", "started_at_ms":10, "text":"\t"}
            ])
        );
        let cursor = before["seq"].as_i64().unwrap();
        delta("a", "Alpha");
        delta("b", "  ");
        delta("a", " ");
        delta("b", "Beta\n");
        let replay = ctl.replay_after(cursor).unwrap();
        assert_eq!(
            replay
                .iter()
                .map(|e| e["delta"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["Alpha", "  ", " ", "Beta\n"]
        );
        let active = ctl.opening_history(true).unwrap();
        assert_eq!(
            active["thought_traces"],
            json!([
                {"thought_id":"a", "started_at_ms":10, "text":" \nAlpha "},
                {"thought_id":"b", "started_at_ms":10, "text":"\t  Beta\n"}
            ])
        );
        append_journal(
            &root,
            &[
                json!({"kind":"reasoning", "thought_id":"a", "text":" \nAlpha "}),
                json!({"kind":"reasoning", "thought_id":"b", "text":"\t  Beta\n"}),
            ],
        );
        let history = history(&root);
        for (i, expected) in [" \nAlpha ", "\t  Beta\n"].iter().enumerate() {
            assert_eq!(history[i]["text"], *expected);
            assert_eq!(active["thought_traces"][i]["text"], *expected);
        }
        delta("blank", "   ");
        ctl.inner.observe(
            "stream",
            &json!({"event":"response.reasoning_summary_part.done",
            "data":{}, "thought_id":"blank", "thought_done":true}),
        );
        assert!(ctl.opening_history(true).unwrap()["thought_traces"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["thought_id"] != "blank"));
        ctl.emit(obj(json!({"type":"retry", "attempt":1})));
        assert_eq!(
            ctl.opening_history(true).unwrap()["thought_traces"],
            json!([])
        );
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn emitted_events_carry_the_envelope_beside_seq() {
        let root = temp_root("envelope");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let directory = session::create(Some(&root), true, None, true, None, false).unwrap();
        let ctl = Controller::new(&directory, &root).unwrap();
        ctl.inner.observe("model_call", &json!({"turn": 5}));
        ctl.inner.observe(
            "stream",
            &json!({"event": "response.output_text.delta", "data": {"delta": "hi"}}),
        );
        ctl.emit(obj(
            json!({"type": "turn_end", "status": "ok", "summary": "done"}),
        ));
        let events = ctl.replay_after(0).unwrap();
        assert_eq!(events.len(), 3);
        // seq keeps its replay-cursor meaning: 1, 2, 3 from zero.
        let seqs: Vec<i64> = events.iter().map(|e| e["seq"].as_i64().unwrap()).collect();
        assert_eq!(seqs, [1, 2, 3]);
        let boot = events[0]["boot"].as_str().unwrap().to_string();
        assert!(!boot.is_empty());
        for event in &events {
            assert_eq!(event["turn"], json!(5));
            assert_eq!(event["session"], json!(ctl.dir_name()));
            assert_eq!(event["boot"], json!(boot));
        }
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn locked_elsewhere_sees_another_processs_lock() {
        let root = temp_root("lock");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let directory = session::create(Some(&root), true, None, true, None, false).unwrap();
        let ctl = Controller::new(&directory, &root).unwrap();
        assert!(!ctl.locked_elsewhere());
        let lock_path = session::session_lock_path(&directory);
        std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        crate::osutil::lock_file(&file, true, false).unwrap();
        assert!(ctl.locked_elsewhere());
        crate::osutil::unlock_file(&file);
        assert!(!ctl.locked_elsewhere());
        ctl.set_closed();
    }

    fn open_controller(root: &Path) -> Controller {
        let directory = session::create(Some(root), true, None, true, None, false).unwrap();
        Controller::new(&directory, root).unwrap()
    }

    #[test]
    fn busy_pending_model_overwrite_applies_latest() {
        // P2 fence: choosing B then C while busy applies only C, with
        // the effort chosen for the pending model merged into the one
        // switch; state shows pending (efforts still the applied
        // model's) until the ApplyingPending boundary applies it.
        let root = temp_root("pending-overwrite");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        let applied = ctl.agent_cfg()["model"].clone();
        ctl.inner.state().set_lifecycle(Lifecycle::Running);
        let outcome = ctl.configure("model", json!("gpt-6-luna")).unwrap();
        assert_eq!(outcome.handoff["status"], json!("pending"));
        assert_eq!(outcome.handoff["pending_model"], json!("gpt-6-luna"));
        let outcome = ctl.configure("model", json!("gpt-6-sol")).unwrap();
        assert_eq!(outcome.handoff["pending_model"], json!("gpt-6-sol"));
        let state = ctl.state();
        assert_eq!(state["lifecycle"], json!("running"));
        assert_eq!(state["busy"], json!(true));
        assert_eq!(state["model"], applied);
        assert_eq!(state["pending"]["model"], json!("gpt-6-sol"));
        assert_eq!(state["handoff"]["status"], json!("pending"));
        assert_eq!(
            state["efforts"],
            json!(session::model_efforts(&ctl.agent_cfg(), applied.as_str()))
        );
        let effort = session::model_efforts(&ctl.agent_cfg(), Some("gpt-6-sol"))[0].clone();
        ctl.inner.state().set_lifecycle(Lifecycle::ApplyingPending);
        // During ApplyingPending the choice lands in the next boundary's
        // pending, merged with the pending model at apply.
        let outcome = ctl.configure("reasoning_effort", json!(effort)).unwrap();
        assert_eq!(outcome.handoff["status"], json!("pending"));
        let result = ctl.inner.apply_pending();
        assert!(result.problem.is_none(), "{:?}", result.problem);
        assert!(!result.recovery);
        assert_eq!(ctl.agent_cfg()["model"], json!("gpt-6-sol"));
        assert_eq!(ctl.agent_cfg()["reasoning_effort"], json!(effort));
        assert_eq!(ctl.state()["handoff"]["status"], json!("applied"));
        assert_eq!(ctl.state()["handoff"]["applied_model"], json!("gpt-6-sol"));
        assert!(matches!(
            boundary(&ctl.inner, false, false),
            Boundary::Finish(_)
        ));
        assert_eq!(ctl.inner.state().lifecycle, Lifecycle::Idle);
        assert!(!ctl.busy());
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_failure_keeps_effort_off_old_model() {
        // A refused switch drops the target effort with the problem:
        // it is never applied to the old model, and the refusal is
        // readable from state.
        let root = temp_root("apply-failure");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        let applied = ctl.agent_cfg()["model"].clone();
        {
            let mut agent = ctl.inner.agent.lock().unwrap();
            agent.cfg.insert("reasoning_effort".into(), json!("high"));
            agent.transcript_load_error = Some("transcript unreadable".into());
        }
        ctl.inner.state().set_lifecycle(Lifecycle::Running);
        ctl.configure("model", json!("gpt-6-luna")).unwrap();
        ctl.inner
            .state()
            .pending
            .insert("reasoning_effort".into(), json!("low"));
        ctl.inner.state().set_lifecycle(Lifecycle::ApplyingPending);
        let result = ctl.inner.apply_pending();
        let problem = result.problem.expect("refusal reported");
        assert!(problem.contains("transcript unreadable"), "{problem}");
        assert!(!result.recovery);
        assert_eq!(ctl.agent_cfg()["model"], applied);
        assert_eq!(ctl.agent_cfg()["reasoning_effort"], json!("high"));
        let state = ctl.state();
        assert_eq!(state["handoff"]["status"], json!("refused"));
        assert!(
            state["handoff"]["problem"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("transcript unreadable")),
            "{state:?}"
        );
        assert!(matches!(
            boundary(&ctl.inner, false, false),
            Boundary::Finish(_)
        ));
        assert_eq!(ctl.inner.state().lifecycle, Lifecycle::Idle);
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn switch_preserves_current_effort_over_defaults_snapshot() {
        // Regression: on a connection with model_options, a switch used
        // to reset reasoning_effort to the creation-time model_defaults
        // snapshot (high), discarding the session's current effort.
        let root = temp_root("switch-effort");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        {
            let mut agent = ctl.inner.agent.lock().unwrap();
            agent.cfg.insert(
                "model_options".into(),
                json!({"gpt-6-luna": {}, "gpt-6-sol": {"reasoning_effort": "medium"}}),
            );
            agent
                .cfg
                .insert("model_defaults".into(), json!({"reasoning_effort": "high"}));
            agent.cfg.insert("reasoning_effort".into(), json!("low"));
        }
        let outcome = ctl.configure("model", json!("gpt-6-luna")).unwrap();
        assert_eq!(outcome.handoff["status"], json!("applied"));
        assert_eq!(ctl.agent_cfg()["reasoning_effort"], json!("low"));
        // An explicit per-model effort still wins over the current one.
        let outcome = ctl.configure("model", json!("gpt-6-sol")).unwrap();
        assert_eq!(outcome.handoff["status"], json!("applied"));
        assert_eq!(ctl.agent_cfg()["reasoning_effort"], json!("medium"));
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lifecycle_transitions_and_recovery_fence() {
        let root = temp_root("lifecycle");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        // Idle configure reserves, applies, and publishes Idle.
        let outcome = ctl.configure("model", json!("gpt-6-luna")).unwrap();
        assert_eq!(outcome.handoff["status"], json!("applied"));
        assert_eq!(outcome.handoff["applied_model"], json!("gpt-6-luna"));
        assert_eq!(ctl.inner.state().lifecycle, Lifecycle::Idle);
        assert!(!ctl.busy());
        assert_eq!(ctl.state()["lifecycle"], json!("idle"));
        // RecoveryRequired: send and effort refuse with the problem; a
        // model configure attempts the recovery switch and clears it.
        {
            let mut state = ctl.inner.state();
            state.set_lifecycle(Lifecycle::RecoveryRequired);
            state.handoff = json!({
                "status": "recovery-required",
                "applied_model": "gpt-6-luna",
                "pending_model": Value::Null,
                "problem": {"message": "recovery-required: mirror refresh failed"},
            });
        }
        let err = ctl.send("hello", Vec::new()).unwrap_err();
        assert!(err.message.contains("recovery-required"), "{err}");
        let effort = session::model_efforts(&ctl.agent_cfg(), Some("gpt-6-luna"))[0].clone();
        let err = ctl
            .configure("reasoning_effort", json!(effort))
            .unwrap_err();
        assert!(err.contains("recovery-required"), "{err}");
        let outcome = ctl.configure("model", json!("gpt-6-sol")).unwrap();
        assert_eq!(outcome.handoff["status"], json!("applied"));
        assert_eq!(ctl.inner.state().lifecycle, Lifecycle::Idle);
        // Idle effort with a pending model merges into one switch.
        ctl.inner
            .state()
            .pending
            .insert("model".into(), json!("gpt-6-luna"));
        let effort = session::model_efforts(&ctl.agent_cfg(), Some("gpt-6-luna"))[0].clone();
        let outcome = ctl.configure("reasoning_effort", json!(effort)).unwrap();
        assert_eq!(outcome.handoff["status"], json!("applied"));
        assert_eq!(ctl.agent_cfg()["model"], json!("gpt-6-luna"));
        assert_eq!(ctl.agent_cfg()["reasoning_effort"], json!(effort));
        // ApplyingPending: sends queue and configure pends; the
        // boundary runs the queued message before applying pending,
        // and only then publishes Idle.
        ctl.inner.state().set_lifecycle(Lifecycle::ApplyingPending);
        assert!(ctl.busy());
        assert_eq!(
            ctl.send_mode("later", Vec::new(), "queue").unwrap(),
            "queued"
        );
        ctl.configure("model", json!("gpt-6-sol")).unwrap();
        match boundary(&ctl.inner, false, false) {
            Boundary::Run(text, _, mode) => {
                assert_eq!(text, "later");
                assert_eq!(mode, "queue");
            }
            _ => panic!("queued message must run at the boundary"),
        }
        assert_eq!(ctl.inner.state().lifecycle, Lifecycle::Running);
        assert_eq!(
            ctl.inner.state().pending_model().as_deref(),
            Some("gpt-6-sol")
        );
        ctl.inner.state().set_lifecycle(Lifecycle::ApplyingPending);
        let result = ctl.inner.apply_pending();
        assert!(result.problem.is_none(), "{:?}", result.problem);
        assert_eq!(ctl.agent_cfg()["model"], json!("gpt-6-sol"));
        assert!(matches!(
            boundary(&ctl.inner, false, false),
            Boundary::Finish(_)
        ));
        assert_eq!(ctl.inner.state().lifecycle, Lifecycle::Idle);
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn anchor_cut_refuses_unresolvable_and_legacy_snippet_still_works() {
        let root = temp_root("anchor-cut");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        {
            let mut agent = ctl.inner.agent.lock().unwrap();
            agent.items = vec![
                json!({"role": "user", "content": "hello anchor"}),
                json!({"role": "assistant", "content": "hi"}),
            ];
        }
        // An anchor that cannot resolve (no migrated binding here)
        // refuses instead of guessing by snippet, even though the
        // snippet is present in the items.
        let record = obj(json!({
            "items": 0,
            "anchor": {"kind": "handoff", "revision": 1, "items": 0,
                       "next_source": {"span_id": 99, "item_index": 0}},
        }));
        assert!(ctl.cut_point(Some(&record), "hello anchor", 0).is_err());
        // Anchorless (and null-anchor) legacy records keep the
        // snippet/items location.
        let legacy = obj(json!({"items": 0}));
        assert_eq!(
            ctl.cut_point(Some(&legacy), "hello anchor", 0).unwrap(),
            Some(0)
        );
        let null_anchor = obj(json!({"items": 0, "anchor": Value::Null}));
        assert_eq!(
            ctl.cut_point(Some(&null_anchor), "hello anchor", 0)
                .unwrap(),
            Some(0)
        );
        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detached_bash_commands_are_never_projected_as_stoppable_or_terminal() {
        let root = temp_root("jobs-detached-command");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        let call_id = "detached-call";
        let command = "nohup long-job > log 2>&1 &";
        ctl.inner.observe(
            "tool_start",
            &json!({"name":"bash","call_id":call_id,"started_at_ms":1000,
                    "args":{"command":command}}),
        );
        let started = ctl.state();
        let job = &started["jobs"]["items"][0];
        assert_eq!(job["state"], "running");
        assert_eq!(job["stop_capability"], false);

        ctl.inner.observe(
            "tool_end",
            &json!({"name":"bash","call_id":call_id,"args":{"command":command},
                    "tool_state":"success","result":"[exit 0, 0.1s]"}),
        );
        let ended = ctl.state();
        let job = &ended["jobs"]["items"][0];
        assert_eq!(job["state"], "unknown");
        assert_eq!(job["stop_capability"], false);
        assert!(job["ended_at"].is_number());
        assert_eq!(ctl.stop_job(call_id).unwrap()["state"], "unknown");

        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn terminal_job_state_never_moves_backward_after_completion_or_cancellation() {
        let root = temp_root("jobs-terminal-race");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);

        ctl.inner.observe(
            "job_start",
            &json!({"job_id":"complete-first","kind":"subtask","label":"first",
                    "state":"running","started_at":1.0,"stop_capability":true}),
        );
        ctl.inner.observe(
            "job_end",
            &json!({"job_id":"complete-first","state":"completed","ended_at":2.0,
                    "stop_capability":false}),
        );
        let completed_revision = ctl.state()["jobs"]["revision"].as_u64().unwrap();
        ctl.inner.observe(
            "job_end",
            &json!({"job_id":"complete-first","state":"cancelled","ended_at":3.0,
                    "stop_capability":false}),
        );
        let state = ctl.state();
        let completed = state["jobs"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["job_id"] == "complete-first")
            .unwrap();
        assert_eq!(completed["state"], "completed");
        assert_eq!(state["jobs"]["revision"], completed_revision);

        ctl.inner.observe(
            "job_start",
            &json!({"job_id":"cancel-first","kind":"subtask","label":"second",
                    "state":"running","started_at":4.0,"stop_capability":true}),
        );
        ctl.inner.observe(
            "job_end",
            &json!({"job_id":"cancel-first","state":"cancelled","ended_at":5.0,
                    "stop_capability":false}),
        );
        let cancelled_revision = ctl.state()["jobs"]["revision"].as_u64().unwrap();
        ctl.inner.observe(
            "job_end",
            &json!({"job_id":"cancel-first","state":"completed","ended_at":6.0,
                    "stop_capability":false}),
        );
        let state = ctl.state();
        let cancelled = state["jobs"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["job_id"] == "cancel-first")
            .unwrap();
        assert_eq!(cancelled["state"], "cancelled");
        assert_eq!(state["jobs"]["revision"], cancelled_revision);

        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restart_marks_unverifiable_jobs_unknown_advances_revision_and_scrubs_private_fields() {
        let root = temp_root("jobs-restart");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let directory = session::create(Some(&root), true, None, true, None, false).unwrap();
        let dir = directory.join(".state");
        std::fs::create_dir_all(&dir).unwrap();
        let jobs = json!({"revision":7,"items":[
            {"job_id":"live","session_id":"s","kind":"controlled_command",
             "label":"Background command","state":"running","started_at":10.0,
             "stop_capability":true,"command":"COMMAND_SENTINEL","output":"OUTPUT_SENTINEL",
             "argv":["SECRET"],"cwd":"/secret"},
            {"job_id":"done","session_id":"s","kind":"controlled_command",
             "label":"Background command","state":"completed","started_at":1.0,
             "ended_at":2.0,"stop_capability":false,"command":"DONE_COMMAND_SENTINEL",
             "output":"DONE_OUTPUT_SENTINEL"}
        ]});
        session::_atomic_write_json(&dir.join("jobs.json"), &jobs).unwrap();

        let ctl = Controller::new(&directory, &root).unwrap();
        let state = ctl.state();
        assert_eq!(state["jobs"]["revision"], 8);
        let items = state["jobs"]["items"].as_array().unwrap();
        assert_eq!(items[0]["state"], "unknown");
        assert_eq!(items[0]["stop_capability"], false);
        assert_eq!(items[0]["revision"], 8);
        assert_eq!(items[1]["state"], "completed");
        for job in items {
            for private in ["command", "output", "argv", "cwd"] {
                assert!(
                    job.get(private).is_none(),
                    "private key {private} leaked: {job}"
                );
            }
        }

        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("jobs.json")).unwrap()).unwrap();
        assert_eq!(saved["revision"], 8);
        let serialized = saved.to_string();
        for sentinel in [
            "COMMAND_SENTINEL",
            "OUTPUT_SENTINEL",
            "DONE_COMMAND_SENTINEL",
            "DONE_OUTPUT_SENTINEL",
            "SECRET",
            "/secret",
        ] {
            assert!(
                !serialized.contains(sentinel),
                "persisted private sentinel leaked: {sentinel}"
            );
        }

        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn repeated_stop_while_actually_stopping_is_revision_idempotent() {
        let root = temp_root("jobs-stop-idempotent");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        {
            let mut state = ctl.inner.state();
            state.jobs_revision = 10;
            state.jobs.push(obj(json!({
                "job_id":"owned","session_id":"s","kind":"controlled_command",
                "label":"Background command","state":"running","started_at":1.0,
                "stop_capability":true,"revision":10
            })));
        }
        let owner = ctl.inner.shared.register_test_call("owned");
        let first = ctl.stop_job("owned").unwrap();
        assert_eq!(first["state"], "stopping");
        assert!(owner.is_cancelled());
        let after_first = ctl.state()["jobs"]["revision"].as_u64().unwrap();
        assert_eq!(after_first, 11);

        let second = ctl.stop_job("owned").unwrap();
        assert_eq!(second["state"], "stopping");
        assert_eq!(ctl.state()["jobs"]["revision"], after_first);
        assert_eq!(second["revision"], first["revision"]);
        ctl.inner.shared.finish_test_call("owned");

        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stop_audit_is_strict_metadata_only_and_unowned_jobs_become_unknown() {
        use std::collections::BTreeSet;

        let root = temp_root("jobs-stop-audit");
        let _guard = crate::session::test_env_guard(&root.join("home"));
        let ctl = open_controller(&root);
        {
            let mut state = ctl.inner.state();
            state.jobs.push(obj(json!({
                "job_id":"live","session_id":"s","kind":"controlled_command",
                "label":"Background command","state":"running","started_at":1.0,
                "stop_capability":true,"command":"COMMAND_SENTINEL","output":"OUTPUT_SENTINEL"
            })));
            state.jobs.push(obj(json!({
                "job_id":"not-stoppable","session_id":"s","kind":"subtask",
                "label":"Subtask","state":"running","started_at":1.0,
                "stop_capability":false,"command":"SECOND_COMMAND_SENTINEL",
                "output":"SECOND_OUTPUT_SENTINEL"
            })));
        }

        let first = ctl.stop_job("live").unwrap_err();
        assert_eq!(first.status, 409);
        assert_eq!(first.payload.get("code"), Some(&json!("job_owner_lost")));
        let state = ctl.state();
        let live = state["jobs"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["job_id"] == "live")
            .unwrap();
        assert_eq!(live["state"], "unknown");
        assert_eq!(live["stop_capability"], false);

        let terminal = ctl.stop_job("live").unwrap();
        assert_eq!(terminal["state"], "unknown");
        assert_eq!(ctl.stop_job("not-stoppable").unwrap_err().status, 409);
        assert_eq!(ctl.stop_job("missing").unwrap_err().status, 404);

        let audit = std::fs::read_to_string(ctl.inner.dir.join(".state/jobs.audit.jsonl")).unwrap();
        assert!(!audit.contains("COMMAND_SENTINEL"));
        assert!(!audit.contains("OUTPUT_SENTINEL"));
        let expected: BTreeSet<&str> = ["job_id", "session_id", "at", "action", "result"]
            .into_iter()
            .collect();
        let rows = audit
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        for row in rows {
            let object = row.as_object().unwrap();
            let keys = object.keys().map(String::as_str).collect::<BTreeSet<_>>();
            assert_eq!(keys, expected, "unexpected audit schema: {row}");
            assert_eq!(row["action"], "stop_requested");
            assert!(row["at"].is_number());
        }

        ctl.set_closed();
        let _ = std::fs::remove_dir_all(&root);
    }
}
