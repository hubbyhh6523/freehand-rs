//! export.py port (Phase 2 data layer slice): a session's history from its journal, for the
//! resume replay and the HTML export.
//!
//! The journal records everything that happened, including what the model later cut from its own
//! context. Attached images are stored in the session's images/ directory in the order they were
//! sent; each user entry says how many it carried.
//!
//! The three note wordings (viewed/edit/compaction) live in ui.py, which is not ported yet; they
//! are inlined here verbatim and move when ui lands. The Markdown renderer below stands in for
//! markdown-it (CommonMark + table + strikethrough, raw HTML off): no Markdown crate is in the
//! dependency set, so it is hand-written to markdown-it's output shape.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::{Map, Value};

use crate::providers::image_mime;
use crate::session;

pub const MAX_OUTPUT_LINES: usize = 400;
pub const OLD_TEXT_CUT: usize = 4000; // before 0.1 the journal kept this many characters of a reply

pub fn journal(d: &Path) -> Vec<Value> {
    let Ok(raw) = std::fs::read(d.join("log").join("journal.jsonl")) else {
        return Vec::new();
    };
    parse_journal(&raw)
}

/// Only LF separates JSONL records (upstream 74db2df): Unicode line separators
/// can be part of the message being rewound, so they no longer split a record
/// (the old splitlines parse dropped such an event).
fn parse_journal(raw: &[u8]) -> Vec<Value> {
    let mut out = Vec::with_capacity(raw.len() / 320 + 1);
    for line in raw.split(|b| *b == b'\n') {
        if let Ok(value) = serde_json::from_slice::<Value>(line) {
            out.push(value);
        }
    }
    out
}

/// The `kind` written up front in a journal record, without parsing it:
/// `{"ts": ..., "turn": ..., "kind": "..."}` or `{"kind": "..."}` (the two
/// shapes the journal writer and hand-written records use). None when the
/// record does not start that way, so the caller parses it whole.
fn kind_up_front(raw: &[u8]) -> Option<&[u8]> {
    fn ws(raw: &[u8], mut at: usize) -> usize {
        while at < raw.len() && matches!(raw[at], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
            at += 1;
        }
        at
    }
    fn lit(raw: &[u8], at: usize, text: &[u8]) -> Option<usize> {
        raw[at..].starts_with(text).then_some(at + text.len())
    }
    // `"key"\s*:\s*` then a bare token `[^,}\s]+`, then `\s*,\s*`.
    fn field(raw: &[u8], at: usize, key: &[u8]) -> Option<usize> {
        let at = lit(raw, ws(raw, at), key)?;
        let at = lit(raw, ws(raw, at), b":")?;
        let start = ws(raw, at);
        let mut end = start;
        while end < raw.len()
            && !matches!(
                raw[end],
                b',' | b'}' | b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c
            )
        {
            end += 1;
        }
        if end == start {
            return None;
        }
        lit(raw, ws(raw, end), b",").map(|at| ws(raw, at))
    }
    fn kind_value(raw: &[u8], at: usize) -> Option<&[u8]> {
        let at = lit(raw, ws(raw, at), b"\"kind\"")?;
        let at = lit(raw, ws(raw, at), b":")?;
        let start = lit(raw, ws(raw, at), b"\"")?;
        let mut end = start;
        while end < raw.len() && raw[end] != b'"' && raw[end] != b'\\' {
            end += 1;
        }
        (end < raw.len() && raw[end] == b'"').then_some(&raw[start..end])
    }
    let at = lit(raw, ws(raw, 0), b"{")?;
    if let Some(kind) = kind_value(raw, at) {
        return Some(kind);
    }
    let at = field(raw, at, b"\"ts\"")?;
    if let Some(kind) = kind_value(raw, at) {
        return Some(kind);
    }
    let at = field(raw, at, b"\"turn\"")?;
    kind_value(raw, at)
}

/// How many messages the person sent as turns, without rebuilding the timeline
/// (upstream 74db2df): unrelated records are skipped by the kind written up
/// front, without parsing their (potentially huge) bodies.
pub fn asked_count(d: &Path) -> i64 {
    let Ok(raw) = std::fs::read(d.join("log").join("journal.jsonl")) else {
        return 0;
    };
    let mut count = 0i64;
    for raw in raw.split(|b| *b == b'\n') {
        if let Some(kind) = kind_up_front(raw) {
            if kind != b"user" && kind != b"rewind" {
                continue;
            }
        }
        let Ok(ev) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        match ev.get("kind").and_then(Value::as_str) {
            Some("user") => {
                if !truthy(ev.get("context_only")) && !truthy(ev.get("queued")) {
                    count += 1;
                }
            }
            Some("rewind") => {
                let n = py_int(ev.get("users")).max(0);
                if n < count {
                    count = n;
                }
            }
            _ => {}
        }
    }
    count
}

/// A tool call's arguments from the journal. Before 0.1 the journal kept only the first 3000
/// characters of their JSON (with non-ASCII escaped, so a few hundred characters of Chinese);
/// such a call is found whole in transcript.json when it is still there (`known`), otherwise its
/// first string value is read as far as it goes ("_partial").
pub fn args(raw: &str, known: Option<&Map<String, Value>>) -> Map<String, Value> {
    match parse_args(raw) {
        Some(map) => map,
        None => args_fallback(raw, known),
    }
}

/// `args` with the known-calls index loaded only when the arguments do not
/// parse on their own — the exact point where `args` would consult it, so a
/// modern journal never pays for parsing transcript.json.
pub(crate) fn args_lazy(raw: &str, known: &mut LazyKnown) -> Map<String, Value> {
    match parse_args(raw) {
        Some(map) => map,
        None => args_fallback(raw, Some(known.get())),
    }
}

/// The arguments as recorded, when they parse; None when they were cut and
/// the known-calls fallback is needed.
fn parse_args(raw: &str) -> Option<Map<String, Value>> {
    let text = if raw.is_empty() { "{}" } else { raw };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Some(map),
        Ok(_) => Some(Map::new()),
        Err(_) => None,
    }
}

fn args_fallback(raw: &str, known: Option<&Map<String, Value>>) -> Map<String, Value> {
    if let Some(known) = known.filter(|k| !k.is_empty()) {
        if let Some(Value::Object(map)) = known.get(raw) {
            return map.clone();
        }
    }
    // re.match(r'\{"(\w+)": "', raw)
    if let Some(rest) = raw.strip_prefix("{\"") {
        let key_len = rest
            .char_indices()
            .take_while(|(_, c)| is_word_char(*c))
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if key_len > 0 && rest[key_len..].starts_with("\": \"") {
            let key = &rest[..key_len];
            let body = &rest[key_len + 4..];
            // Char count by non-continuation bytes; no Vec<char> copy of the body.
            let total = body.bytes().filter(|b| b & 0xC0 != 0x80).count();
            for cut in 0..8usize {
                // back off past a half-written escape at the cut; body[:len(body)-cut] with
                // Python slice semantics when the cut passes the start.
                let end = total as i64 - cut as i64;
                let end = if end < 0 {
                    (total as i64 + end).max(0) as usize
                } else {
                    end as usize
                };
                let byte_end = body
                    .char_indices()
                    .nth(end)
                    .map(|(i, _)| i)
                    .unwrap_or(body.len());
                let candidate = &body[..byte_end];
                if let Ok(Value::String(value)) =
                    serde_json::from_str::<Value>(&format!("\"{candidate}\""))
                {
                    let mut out = Map::new();
                    out.insert(key.to_string(), Value::String(value));
                    out.insert("_partial".into(), Value::Bool(true));
                    return out;
                }
            }
        }
    }
    let mut out = Map::new();
    out.insert("_truncated".into(), Value::String(raw.to_string()));
    out
}

/// Python regex \w (Unicode word characters).
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A message as the person wrote it: without the project context Freehand put before the first
/// one (only there; a "</context>" inside a pasted text stays).
pub fn user_text(text: &str) -> String {
    let text = if text.starts_with("<context>") {
        match text.split_once("</context>") {
            Some((_, rest)) => rest,
            None => "",
        }
    } else {
        text
    };
    text.trim().to_string()
}

/// The known-calls index, built on first use: only an old-format journal
/// (a reply cut at exactly OLD_TEXT_CUT characters, or arguments that do
/// not parse) ever needs it, so a modern session never parses
/// transcript.json just to replay its history.
pub(crate) struct LazyKnown<'a> {
    dir: &'a Path,
    map: Option<Map<String, Value>>,
}

impl<'a> LazyKnown<'a> {
    pub(crate) fn new(dir: &'a Path) -> Self {
        LazyKnown { dir, map: None }
    }

    pub(crate) fn get(&mut self) -> &Map<String, Value> {
        self.map.get_or_insert_with(|| known_calls(self.dir))
    }
}

/// Tool calls and replies still in transcript.json, keyed the way the old journal cut them, to
/// restore them.
pub fn known_calls(d: &Path) -> Map<String, Value> {
    #[cfg(test)]
    KNOWN_CALLS.with(|count| count.set(count.get() + 1));
    let mut out = Map::new();
    let Ok(text) = std::fs::read_to_string(d.join("transcript.json")) else {
        return out;
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    // Borrow the items out of the parsed transcript; cloning them (the old
    // code) duplicated the whole tree for the duration of the scan.
    let items = match &data {
        Value::Object(map) => map.get("items"),
        other => Some(other),
    };
    let Some(Value::Array(items)) = items else {
        return out;
    };
    for it in items {
        let Value::Object(it) = it else { continue };
        if it.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(Value::Array(content)) = it.get("content") {
                let mut text = String::new();
                for part in content.iter().filter_map(Value::as_object) {
                    match part.get("text") {
                        Some(Value::String(s)) => text.push_str(s),
                        other => text.push_str(&py_str_or_empty(other)),
                    }
                }
                if text.chars().count() > OLD_TEXT_CUT {
                    let key: String = text.chars().take(OLD_TEXT_CUT).collect();
                    out.insert(format!("text:{key}"), Value::String(text));
                }
            }
        }
        if let Some(Value::String(arguments)) = it.get("arguments") {
            if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(arguments) {
                // json.dumps(args)[:3000]: ensure_ascii, default separators.
                let mut dumps = String::new();
                write_json_object_py(&parsed, true, &mut dumps);
                let key: String = dumps.chars().take(3000).collect();
                out.insert(key, Value::Object(parsed));
            }
        }
    }
    out
}

#[cfg(test)]
thread_local! {
    static KNOWN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_known_calls_count() {
    KNOWN_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn known_calls_count() -> usize {
    KNOWN_CALLS.with(|count| count.get())
}

/// Entries: user, shared, assistant, reasoning, bash, apply_patch, view_image, finish, edit,
/// interrupt, refusal, changes, step, turn_end. A rewind (Esc Esc) takes back everything from
/// the message it went back before.
pub fn timeline(d: &Path) -> Vec<Value> {
    timeline_events(journal(d), &mut LazyKnown::new(d), 0)
}

/// `timeline` over journal events the caller already parsed, so a caller that
/// also reads the journal itself (history's image pairing) parses it once.
/// `known` loads only if an old-format cut actually needs restoring. `first`
/// is the turn number the events start at (a history page): a rewind naming
/// `users` turns keeps `users - first` of the ones shown here.
pub(crate) fn timeline_events(events: Vec<Value>, known: &mut LazyKnown, first: i64) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for e in timeline_raw(events, known) {
        if e.get("kind").and_then(Value::as_str) != Some("rewind")
            || e.get("tool_source") == Some(&Value::Bool(true))
        {
            out.push(e);
            continue;
        }
        let starts: Vec<usize> = out
            .iter()
            .enumerate()
            .filter(|(_, x)| {
                x.get("kind").and_then(Value::as_str) == Some("user")
                    && x.get("tool_source") != Some(&Value::Bool(true))
                    && !truthy(x.get("queued"))
            })
            .map(|(i, _)| i)
            .collect();
        let n = (py_int(e.get("users")) - first).max(0) as usize;
        let cut = if n < starts.len() {
            starts[n]
        } else {
            out.len()
        };
        out.truncate(cut);
    }
    out
}

fn entry(pairs: Vec<(&str, Value)>) -> Value {
    let mut map = Map::new();
    for (k, v) in pairs {
        map.insert(k.to_string(), v);
    }
    Value::Object(map)
}

// IDs are generated as nonempty strings. Do not treat malformed IDs as old
// records: doing so could attach a result to a different same-named call.
fn trace_id(record: &Map<String, Value>) -> Option<&str> {
    record
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn legacy_call(record: &Map<String, Value>) -> bool {
    matches!(record.get("call_id"), None | Some(Value::Null))
}

fn copy_trace_fields(from: &Map<String, Value>, to: &mut Map<String, Value>, fields: &[&str]) {
    for &field in fields {
        if let Some(value) = from.get(field) {
            to.insert(field.into(), value.clone());
        }
    }
}

// Tool names share the legacy `kind` namespace with timeline events. Mark
// colliding names without changing legacy tool shapes or losing the name.
// Validate a journal snapshot before exposing it to history or state. Counts are
// always derived here; journal input cannot supply them.
pub(crate) fn plan_entry(ev: &Map<String, Value>) -> Option<Map<String, Value>> {
    crate::agent::plan_journal_entry(ev)
}

// Share the authoritative visible-journal fold with tool commits and controller.
pub(crate) fn current_plan(d: &Path) -> std::io::Result<Map<String, Value>> {
    crate::agent::plan_projection(&d.join("log/journal.jsonl"))
}

fn mark_tool_source(tool: &mut Map<String, Value>) {
    if matches!(
        tool.get("kind").and_then(Value::as_str),
        Some(
            "user"
                | "shared"
                | "assistant"
                | "reasoning"
                | "rewind"
                | "finish"
                | "edit"
                | "interrupt"
                | "refusal"
                | "changes"
                | "step"
                | "turn_end"
                | "turn_summary"
                | "judge_decision"
                | "compaction"
                | "compaction_failed"
                | "plan"
        )
    ) {
        tool.insert("tool_source".into(), Value::Bool(true));
    }
}

fn push_tool(
    out: &mut Vec<Value>,
    by_id: &mut HashMap<String, usize>,
    mut tool: Map<String, Value>,
) {
    if tool.contains_key("args") && tool.contains_key("result") {
        mark_tool_source(&mut tool);
    }
    if let Some(id) = trace_id(&tool) {
        by_id.insert(id.to_owned(), out.len());
    }
    out.push(Value::Object(tool));
}

// A page can begin after a call. Retain the result/end rather than losing the
// completed tool altogether; the original arguments are outside this page.
fn page_tool(ev: &Map<String, Value>) -> Map<String, Value> {
    let mut tool = Map::new();
    tool.insert(
        "kind".into(),
        Value::String(py_str_always(ev.get("tool"), "None")),
    );
    tool.insert("args".into(), Value::Object(Map::new()));
    tool.insert("result".into(), Value::Null);
    copy_trace_fields(ev, &mut tool, &["call_id", "started_at_ms"]);
    tool
}

fn timeline_raw(events: Vec<Value>, known: &mut LazyKnown) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut pending: Option<Map<String, Value>> = None;
    let mut by_id: HashMap<String, usize> = HashMap::new();
    // A pending call may already have been emitted to keep an orphaned page
    // fragment after it; it is still eligible for its own result or interrupt.
    let mut pending_index: Option<usize> = None;
    for ev in events {
        let Value::Object(ev) = ev else { continue };
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or_default();
        let terminal = matches!(kind, "user" | "interrupt" | "assistant" | "rewind")
            || (kind == "turn_end"
                && (pending.as_ref().and_then(trace_id).is_some()
                    || pending_index
                        .is_some_and(|i| out[i].as_object().and_then(trace_id).is_some())));
        if terminal {
            if let Some(mut p) = pending.take() {
                // a tool call that never got a result
                p.insert("stopped".into(), Value::Bool(kind == "interrupt"));
                push_tool(&mut out, &mut by_id, p);
            }
            if let Some(index) = pending_index.take() {
                out[index]
                    .as_object_mut()
                    .expect("tool is an object")
                    .insert("stopped".into(), Value::Bool(kind == "interrupt"));
            }
        }
        match kind {
            "plan_updated" => {
                if let Some(plan) = plan_entry(&ev) {
                    if let Some(p) = pending.take() {
                        pending_index = Some(out.len());
                        push_tool(&mut out, &mut by_id, p);
                    }
                    out.push(Value::Object(plan));
                }
            }
            "judge_decision" => {
                // A test-log verdict can arrive before its tool result. Keep the
                // call ahead of the verdict while leaving it available for pairing.
                if let Some(p) = pending.take() {
                    pending_index = Some(out.len());
                    push_tool(&mut out, &mut by_id, p);
                }
                out.push(Value::Object(ev));
            }
            "turn_summary" => out.push(entry(vec![
                ("kind", Value::String("turn_summary".into())),
                ("turn_summary", get_or_null(&ev, "turn_summary")),
                ("ts", get_or_null(&ev, "ts")),
            ])),
            "user" => {
                let text = py_str_always(ev.get("text"), "");
                if truthy(ev.get("context_only")) {
                    out.push(entry(vec![
                        ("kind", Value::String("shared".into())),
                        ("text", Value::String(text)),
                    ]));
                } else {
                    let mut item = entry(vec![
                        ("kind", Value::String("user".into())),
                        ("text", Value::String(user_text(&text))),
                        ("queued", Value::Bool(truthy(ev.get("queued")))),
                        ("images", Value::from(py_int(ev.get("images")))),
                        ("ts", ev.get("ts").cloned().unwrap_or(Value::Null)),
                    ]);
                    if let Some(id) = ev.get("turn_id") {
                        item.as_object_mut()
                            .expect("entry object")
                            .insert("turn_id".into(), id.clone());
                    }
                    out.push(item);
                }
            }
            "assistant" => {
                let text = py_str_always(ev.get("text"), "");
                let cut = text.chars().count() == OLD_TEXT_CUT;
                let whole = if cut {
                    known
                        .get()
                        .get(&format!("text:{text}"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                } else {
                    None
                };
                out.push(entry(vec![
                    ("kind", Value::String("assistant".into())),
                    ("text", Value::String(whole.clone().unwrap_or(text))),
                    ("partial", Value::Bool(cut && whole.is_none())),
                    ("ts", ev.get("ts").cloned().unwrap_or(Value::Null)),
                ]));
            }
            "tool_call" => {
                pending_index = None;
                if let Some(p) = pending.take() {
                    push_tool(&mut out, &mut by_id, p);
                }
                let call_args = args_lazy(&py_str_or_empty(ev.get("args")), known);
                if ev.get("tool").and_then(Value::as_str) == Some("finish") && legacy_call(&ev) {
                    // sessions recorded while the model ended a task with finish
                    let mut p = entry(vec![
                        ("kind", Value::String("finish".into())),
                        (
                            "summary",
                            Value::String(py_str_always(call_args.get("summary"), "")),
                        ),
                        ("partial", Value::Bool(truthy(call_args.get("_partial")))),
                        ("ts", ev.get("ts").cloned().unwrap_or(Value::Null)),
                    ])
                    .as_object()
                    .cloned()
                    .expect("entry is an object");
                    copy_trace_fields(&ev, &mut p, &["call_id", "started_at_ms"]);
                    push_tool(&mut out, &mut by_id, p);
                } else {
                    let mut p = Map::new();
                    p.insert(
                        "kind".into(),
                        Value::String(py_str_always(ev.get("tool"), "None")),
                    );
                    p.insert("args".into(), Value::Object(call_args));
                    p.insert("result".into(), Value::Null);
                    copy_trace_fields(&ev, &mut p, &["call_id", "started_at_ms"]);
                    pending = Some(p);
                }
            }
            "tool_result" => {
                let id = trace_id(&ev);
                let matches = |p: &Map<String, Value>| match id {
                    Some(id) => trace_id(p) == Some(id),
                    None => legacy_call(&ev) && legacy_call(p) && p.get("kind") == ev.get("tool"),
                };
                if pending.as_ref().is_some_and(matches) {
                    let mut p = pending.take().expect("pending checked");
                    p.insert("result".into(), Value::Object(ev.clone()));
                    push_tool(&mut out, &mut by_id, p);
                } else if let Some(index) = pending_index
                    .filter(|&i| matches(out[i].as_object().expect("tool is an object")))
                {
                    out[index]
                        .as_object_mut()
                        .expect("tool is an object")
                        .insert("result".into(), Value::Object(ev.clone()));
                    pending_index = None;
                } else if let Some(id) = id {
                    if let Some(&index) = by_id.get(id) {
                        let p = out[index].as_object_mut().expect("tool is an object");
                        if p.get("result").is_none_or(Value::is_null) {
                            p.insert("result".into(), Value::Object(ev.clone()));
                        }
                    } else {
                        // Keep the pending call before a fragment whose call
                        // was outside the page, without losing its pairing.
                        if let Some(p) = pending.take() {
                            pending_index = Some(out.len());
                            push_tool(&mut out, &mut by_id, p);
                        }
                        let mut p = page_tool(&ev);
                        p.insert("result".into(), Value::Object(ev.clone()));
                        push_tool(&mut out, &mut by_id, p);
                    }
                }
            }
            "trace_tool_end" => {
                if let Some(id) = trace_id(&ev) {
                    if pending.as_ref().and_then(trace_id) == Some(id) {
                        let p = pending.take().expect("pending checked");
                        push_tool(&mut out, &mut by_id, p);
                    }
                    if pending_index
                        .is_some_and(|i| out[i].as_object().and_then(trace_id) == Some(id))
                    {
                        pending_index = None;
                    }
                    let index = if let Some(&index) = by_id.get(id) {
                        index
                    } else {
                        if let Some(p) = pending.take() {
                            pending_index = Some(out.len());
                            push_tool(&mut out, &mut by_id, p);
                        }
                        let p = page_tool(&ev);
                        push_tool(&mut out, &mut by_id, p);
                        out.len() - 1
                    };
                    let p = out[index].as_object_mut().expect("tool is an object");
                    copy_trace_fields(
                        &ev,
                        p,
                        &[
                            "call_id",
                            "tool_state",
                            "output",
                            "started_at_ms",
                            "ended_at_ms",
                            "duration_ms",
                        ],
                    );
                }
            }
            "transcript_edit" => {
                out.push(entry(vec![
                    ("kind", Value::String("edit".into())),
                    (
                        "you",
                        Value::Bool(
                            ev.get("when").and_then(Value::as_str) == Some("between turns"),
                        ),
                    ),
                    ("before", get_or_null(&ev, "items_before")),
                    ("after", get_or_null(&ev, "items_after")),
                    ("tokens_before", get_or_null(&ev, "tokens_before")),
                    ("tokens_after_est", get_or_null(&ev, "tokens_after_est")),
                    ("images_before", get_or_null(&ev, "images_before")),
                    ("images_after", get_or_null(&ev, "images_after")),
                    ("viewed", get_or_null(&ev, "viewed")),
                ]));
            }
            "compaction" | "compaction_failed" => {
                out.push(entry(vec![
                    ("kind", Value::String(kind.to_string())),
                    ("tokens_before", get_or_null(&ev, "tokens_before")),
                    (
                        "estimated_tokens_after",
                        get_or_null(&ev, "estimated_tokens_after"),
                    ),
                    ("error", get_or_null(&ev, "error")),
                    ("archive", get_or_null(&ev, "archive")),
                ]));
            }
            "interrupt" => out.push(entry(vec![
                ("kind", Value::String("interrupt".into())),
                ("ts", get_or_null(&ev, "ts")),
            ])),
            "reasoning" => {
                let mut thought = entry(vec![
                    ("kind", Value::String("reasoning".into())),
                    ("text", Value::String(py_str_always(ev.get("text"), ""))),
                    ("ts", get_or_null(&ev, "ts")),
                ])
                .as_object()
                .cloned()
                .expect("entry is an object");
                copy_trace_fields(
                    &ev,
                    &mut thought,
                    &["thought_id", "started_at_ms", "ended_at_ms", "thought_done"],
                );
                out.push(Value::Object(thought));
            }
            "changes" => {
                // the files a turn changed, as the web interface recorded them
                let files = match ev.get("files") {
                    Some(v) if truthy(Some(v)) => v.clone(),
                    _ => Value::Array(Vec::new()),
                };
                out.push(entry(vec![
                    ("kind", Value::String("changes".into())),
                    ("files", files),
                    ("commit", get_or_null(&ev, "commit")),
                    ("to", get_or_null(&ev, "to")),
                ]));
            }
            "rewind" => out.push(entry(vec![
                ("kind", Value::String("rewind".into())),
                ("users", get_or_null(&ev, "users")),
            ])),
            "refusal" => out.push(entry(vec![
                ("kind", Value::String("refusal".into())),
                ("details", get_or_null(&ev, "details")),
            ])),
            "turn_end" => out.push(entry(vec![
                ("kind", Value::String("turn_end".into())),
                ("status", get_or_null(&ev, "status")),
                (
                    "summary",
                    ev.get("summary")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                ),
                ("ts", get_or_null(&ev, "ts")),
            ])),
            "model_call" => out.push(entry(vec![
                ("kind", Value::String("step".into())),
                ("model", get_or_null(&ev, "model")),
                ("input_tokens", get_or_null(&ev, "input_tokens")),
                ("cached_tokens", get_or_null(&ev, "cached_tokens")),
                ("output_tokens", get_or_null(&ev, "output_tokens")),
            ])),
            _ => {}
        }
    }
    if let Some(p) = pending.take() {
        push_tool(&mut out, &mut by_id, p);
    }
    // A result alone does not establish the terminal state in the new protocol.
    // This is a snapshot: the caller, not the journal, knows whether it is busy.
    for value in &mut out {
        if let Some(tool) = value.as_object_mut() {
            if tool.contains_key("args")
                && tool.contains_key("result")
                && trace_id(tool).is_some()
                && !tool.contains_key("tool_state")
            {
                tool.insert("tool_state".into(), Value::String("unknown".into()));
            }
        }
    }
    out
}

fn get_or_null(map: &Map<String, Value>, key: &str) -> Value {
    map.get(key).cloned().unwrap_or(Value::Null)
}

/// The command's full output from its output file, without the "$ command" line the file starts
/// with.
pub fn bash_output(entry: &Value) -> String {
    let result = entry.get("result").and_then(Value::as_object);
    let output_path = result
        .map(|r| py_str_always(r.get("output"), "None"))
        .unwrap_or_else(|| "None".to_string());
    let Ok(bytes) = std::fs::read(&output_path) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let command = entry
        .get("args")
        .and_then(Value::as_object)
        .and_then(|a| a.get("command"))
        .and_then(Value::as_str);
    if let Some(command) = command {
        let prefix = format!("$ {command}\n");
        if let Some(rest) = text.strip_prefix(&prefix) {
            return rest.to_string();
        }
    }
    match text.split_once('\n') {
        Some((_, rest)) => rest.to_string(),
        None => text,
    }
}

pub fn stored_images(d: &Path) -> Vec<PathBuf> {
    let folder = d.join("images");
    if !folder.is_dir() {
        return Vec::new();
    }
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&folder)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    paths.sort();
    paths
}

pub fn store_image(d: &Path, data: &[u8]) -> std::io::Result<PathBuf> {
    let folder = d.join("images");
    std::fs::create_dir_all(&folder)?;
    let ext = match image_mime(data) {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".bin",
    };
    let mut number = std::fs::read_dir(&folder)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| {
                    let stem = e.path().file_stem()?.to_string_lossy().into_owned();
                    decimal_value(&stem)
                })
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
        + 1;
    loop {
        let path = folder.join(format!("{number:04}{ext}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut stream) => {
                use std::io::Write;
                stream.write_all(data)?;
                return Ok(path);
            }
            // another writer may have chosen this number meanwhile
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
            Err(e) => return Err(e),
        }
    }
}

/// `int(stem)` when `stem.isdecimal()`: ASCII digits (the names store_image writes); other
/// Unicode decimal digits are not counted.
fn decimal_value(stem: &str) -> Option<u64> {
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

// ---- HTML -------------------------------------------------------------------------------------------------------- //

pub const CSS: &str = "
:root { --bg:#ffffff; --fg:#1f2328; --dim:#6e7781; --card:#f6f8fa; --line:#d8dee4; --accent:#0e8a7e; --ok:#1a7f37;
  --err:#cf222e; --add:#dafbe1; --del:#ffebe9; --code:#eff1f3; --you:#eef6f5; }
@media (prefers-color-scheme: dark) { :root { --bg:#0d1117; --fg:#e6edf3; --dim:#8b949e; --card:#161b22; --line:#30363d;
  --accent:#4fd1c5; --ok:#4eba65; --err:#ff6b6b; --add:#12301d; --del:#3d1a20; --code:#1f242c; --you:#122624; } }
* { box-sizing:border-box; }
body { margin:0; background:var(--bg); color:var(--fg); font:15px/1.6 -apple-system,BlinkMacSystemFont,\"Segoe UI\",
  Helvetica,Arial,sans-serif; }
main { max-width:880px; margin:0 auto; padding:40px 20px 80px; }
header h1 { font-size:24px; line-height:1.3; margin:0 0 8px; }
.meta { color:var(--dim); font-size:13px; }
.stats { display:flex; flex-wrap:wrap; gap:8px; margin:16px 0 32px; }
.stat { background:var(--card); border:1px solid var(--line); border-radius:8px; padding:6px 12px; font-size:13px; }
.stat b { display:block; font-size:16px; }
.entry { margin:18px 0; }
.you { background:var(--you); border-left:3px solid var(--accent); border-radius:6px; padding:10px 14px;
  white-space:pre-wrap; overflow-wrap:anywhere; }
.label { font-size:12px; color:var(--dim); text-transform:uppercase; letter-spacing:.04em; margin-bottom:4px; }
.reply > :first-child { margin-top:0; } .reply > :last-child { margin-bottom:0; }
.reply pre, pre.out { background:var(--code); border-radius:6px; padding:10px 12px; overflow-x:auto; font-size:13px;
  line-height:1.45; }
code { font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace; font-size:.92em; }
.reply :not(pre) > code { background:var(--code); padding:1px 5px; border-radius:4px; }
.reply table { border-collapse:collapse; } .reply td, .reply th { border:1px solid var(--line); padding:4px 10px; }
details.tool { border:1px solid var(--line); border-radius:8px; background:var(--card); }
details.tool > summary { cursor:pointer; padding:8px 12px; list-style:none; display:flex; gap:8px; align-items:baseline;
  font-size:14px; }
details.tool > summary::-webkit-details-marker { display:none; }
details.tool[open] > summary { border-bottom:1px solid var(--line); }
.dot { color:var(--ok); } .bad .dot { color:var(--err); }
.name { font-weight:600; } .arg { font-family:ui-monospace,Menlo,monospace; font-size:13px; overflow:hidden;
  text-overflow:ellipsis; white-space:nowrap; flex:1; min-width:0; } .side { color:var(--dim); font-size:12px; white-space:nowrap; }
details.tool .body { padding:4px 12px 12px; }
pre.out { margin:8px 0 0; white-space:pre-wrap; overflow-wrap:anywhere; }
.diff { font-family:ui-monospace,Menlo,monospace; font-size:13px; line-height:1.45; overflow-x:auto; margin-top:8px; }
.diff div { white-space:pre; padding:0 8px; } .diff .a { background:var(--add); } .diff .d { background:var(--del); }
.diff .f { color:var(--dim); padding-top:6px; }
.note { color:var(--dim); font-size:13px; text-align:center; margin:22px 0; }
.note::before, .note::after { content:\"—\"; margin:0 8px; color:var(--line); }
.done { border-left:3px solid var(--ok); padding:2px 14px; }
img.att { max-width:100%; border-radius:6px; border:1px solid var(--line); margin-top:8px; display:block; }
footer { color:var(--dim); font-size:12px; margin-top:48px; text-align:center; }
";

/// `html.escape(text)` with quote=True (the default).
fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

fn img_tag(path: &Path) -> String {
    let Ok(data) = std::fs::read(path) else {
        return String::new();
    };
    let mime = image_mime(&data);
    if mime.is_empty() || data.len() > 8_000_000 {
        return String::new();
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!(
        "<img class=\"att\" alt=\"{}\" src=\"data:{mime};base64,{}\">",
        html_escape(&name),
        base64::engine::general_purpose::STANDARD.encode(&data)
    )
}

fn tool(cls: &str, name: &str, arg: &str, side: &str, body: &str, open: bool) -> String {
    format!(
        "<details class=\"tool {cls}\"{}><summary><span class=\"dot\">●</span>\
         <span class=\"name\">{}</span><span class=\"arg\">{}</span>\
         <span class=\"side\">{}</span></summary><div class=\"body\">{body}</div></details>",
        if open { " open" } else { "" },
        html_escape(name),
        html_escape(arg),
        html_escape(side)
    )
}

fn diff(patch: &str) -> String {
    let mut rows = String::new();
    for line in py_splitlines(patch) {
        if line == "*** Begin Patch" || line == "*** End Patch" {
            continue;
        }
        let cls = if line.starts_with("***") || line.starts_with("@@") {
            "f"
        } else if line.starts_with('+') {
            "a"
        } else if line.starts_with('-') {
            "d"
        } else {
            ""
        };
        let escaped = html_escape(&line);
        rows.push_str(&format!(
            "<div class=\"{cls}\">{}</div>",
            if escaped.is_empty() { " " } else { &escaped }
        ));
    }
    format!("<div class=\"diff\">{rows}</div>")
}

// ui.py note wordings, inlined until ui is ported (see the module note).

fn kfmt(n: f64) -> String {
    if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}K", n / 1e3)
    } else {
        format!("{}", n as i64)
    }
}

fn compaction_note(data: &Map<String, Value>) -> String {
    if truthy(data.get("error")) {
        return format!(
            "Context compaction skipped: {}",
            py_str_always(data.get("error"), "None")
        );
    }
    let head = if truthy(data.get("fallback")) {
        "Context nearly full, compacted as a fallback"
    } else {
        "Context compacted"
    };
    format!(
        "{head}: {} → ~{} tokens; original transcript archived",
        py_commas(py_int(data.get("tokens_before"))),
        py_commas(py_int(data.get("estimated_tokens_after")))
    )
}

fn edit_note(data: &Map<String, Value>) -> String {
    let t0 = py_int(data.get("tokens_before"));
    let t1 = data.get("tokens_after_est");
    let mut note = if t0 != 0 && t1.is_some_and(|v| !v.is_null()) {
        let t1 = py_float(t1);
        format!(
            "{} → ≈{} tokens ({:+.0}%)",
            kfmt(t0 as f64),
            kfmt(t1),
            100.0 * (t1 - t0 as f64) / t0 as f64
        )
    } else {
        format!(
            "{} → {} items",
            py_str_always(data.get("before"), "None"),
            py_str_always(data.get("after"), "None")
        )
    };
    let images = py_int(data.get("images_after")) - py_int(data.get("images_before"));
    if images != 0 {
        note.push_str(&format!(
            " · {images:+} image{}",
            if images.abs() != 1 { "s" } else { "" }
        ));
    }
    note
}

fn viewed_note(viewed: &[Value]) -> String {
    let sizes: Vec<String> = viewed
        .iter()
        .map(|v| {
            let v = v.as_object();
            let w = v.and_then(|m| m.get("w"));
            if truthy(w) {
                format!(
                    "{}×{}",
                    py_str_always(w, "None"),
                    py_str_always(v.and_then(|m| m.get("h")), "None")
                )
            } else {
                format!(
                    "{} KB",
                    py_str_always(v.and_then(|m| m.get("kb")).or(Some(&Value::from(0))), "0")
                )
            }
        })
        .collect();
    let mut shown = sizes[..sizes.len().min(3)].join(", ");
    if sizes.len() > 3 {
        shown.push_str(&format!(", +{}", sizes.len() - 3));
    }
    format!(
        "{} image{} · {shown}",
        viewed.len(),
        if viewed.len() != 1 { "s" } else { "" }
    )
}

pub fn export_html(d: &Path) -> String {
    let s = session::info(d);
    let meta = s
        .get("meta")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .cloned()
        .unwrap_or_default();
    let cfg: Map<String, Value> = std::fs::read_to_string(d.join("config.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let dir_name = d
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = match s.get("title") {
        Some(v) if truthy(Some(v)) => py_str_always(Some(v), ""),
        _ => dir_name.clone(),
    };
    let mut images = stored_images(d).into_iter();
    let cwd = PathBuf::from(match s.get("cwd") {
        Some(v) if truthy(Some(v)) => py_str_always(Some(v), ""),
        _ => "/".to_string(),
    });
    let rel = |path: &str| -> String {
        let p = Path::new(path);
        if p.is_absolute() {
            if let Ok(relative) = p.strip_prefix(&cwd) {
                let text = relative.to_string_lossy().into_owned();
                return if text.is_empty() {
                    ".".to_string()
                } else {
                    text
                };
            }
        }
        path.to_string()
    };

    let mut out: Vec<String> = Vec::new();
    for e in timeline(d) {
        let Value::Object(e) = e else { continue };
        let k = e.get("kind").and_then(Value::as_str).unwrap_or_default();
        let result = e
            .get("result")
            .and_then(Value::as_object)
            .filter(|r| !r.is_empty());
        let call_args = e
            .get("args")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        match if e.get("tool_source") == Some(&Value::Bool(true)) { "__marked_tool" } else { k } {
            "__marked_tool" => {
                let body = e.get("output").and_then(Value::as_str)
                    .or_else(|| result.and_then(|r| r.get("output")).and_then(Value::as_str))
                    .unwrap_or("");
                out.push(format!("<div class=\"entry\">{}</div>",
                    tool("bad", k, "", "", &format!("<pre class=\"out\">{}</pre>", html_escape(body)), false)));
            }
            "user" => {
                let count = py_int(e.get("images")).max(0) as usize;
                let pics: String = (0..count)
                    .filter_map(|_| images.next())
                    .map(|p| img_tag(&p))
                    .collect();
                let label = if truthy(e.get("queued")) {
                    "You · sent while the model worked"
                } else {
                    "You"
                };
                out.push(format!(
                    "<div class=\"entry\"><div class=\"label\">{label}</div><div class=\"you\">{}</div>{pics}</div>",
                    html_escape(e.get("text").and_then(Value::as_str).unwrap_or_default())
                ));
            }
            "plan" => {
                let content = match e.get("plan").and_then(Value::as_object) {
                    None => "计划已清除".to_string(),
                    Some(plan) => {
                        let items = plan.get("steps").and_then(Value::as_array).map(|steps| steps.iter().map(|step| format!("<li>{} — {}</li>", html_escape(step.get("title").and_then(Value::as_str).unwrap_or_default()), html_escape(step.get("status").and_then(Value::as_str).unwrap_or_default()))).collect::<String>()).unwrap_or_default();
                        format!("<ol>{items}</ol>")
                    }
                };
                out.push(format!("<div class=\"entry\"><div class=\"label\">Plan</div>{content}</div>"));
            }
            "shared" => out.push(format!(
                "<div class=\"entry\"><div class=\"label\">You · shared output</div><pre class=\"out\">{}</pre></div>",
                html_escape(e.get("text").and_then(Value::as_str).unwrap_or_default())
            )),
            "assistant" => out.push(format!(
                "<div class=\"entry reply\">{}</div>",
                md(e.get("text").and_then(Value::as_str).unwrap_or_default())
            )),
            "bash" => {
                let command = py_str_or_empty(
                    call_args
                        .get("command")
                        .filter(|v| truthy(Some(v)))
                        .or_else(|| call_args.get("_truncated")),
                );
                let ok = result
                    .map(|r| py_equals_zero(r.get("exit_code")) && !truthy(r.get("killed")))
                    .unwrap_or(false);
                let side = match result {
                    Some(r) => {
                        let head = if truthy(r.get("killed")) {
                            "killed (timeout)".to_string()
                        } else {
                            format!("exit {}", py_str_always(r.get("exit_code"), "None"))
                        };
                        match r.get("duration_s") {
                            Some(v) if !v.is_null() => {
                                format!("{head} · {}s", py_str_always(Some(v), "None"))
                            }
                            _ => head,
                        }
                    }
                    None => "interrupted".to_string(),
                };
                let mut lines: Vec<String> =
                    py_splitlines(bash_output(&Value::Object(e.clone())).trim_end_matches('\n'));
                if lines.len() > MAX_OUTPUT_LINES {
                    let half = MAX_OUTPUT_LINES / 2;
                    let omitted = lines.len() - MAX_OUTPUT_LINES;
                    let tail: Vec<String> = lines.split_off(lines.len() - half);
                    lines.truncate(half);
                    lines.push(format!("… {omitted} lines …"));
                    lines.extend(tail);
                }
                let mut body = format!(
                    "<pre class=\"out\"><code>$ {}</code></pre>",
                    html_escape(&command)
                );
                if !lines.is_empty() {
                    body.push_str(&format!(
                        "<pre class=\"out\">{}</pre>",
                        html_escape(&lines.join("\n"))
                    ));
                }
                let first = if command.is_empty() {
                    String::new()
                } else {
                    py_splitlines(&command).into_iter().next().unwrap_or_default()
                };
                out.push(format!(
                    "<div class=\"entry\">{}</div>",
                    tool(if ok { "" } else { "bad" }, "Bash", &first, &side, &body, false)
                ));
            }
            "apply_patch" => {
                let patch = py_str_or_empty(
                    call_args
                        .get("patch")
                        .filter(|v| truthy(Some(v)))
                        .or_else(|| call_args.get("_truncated")),
                );
                let files: Vec<String> = match result.and_then(|r| r.get("files")) {
                    Some(Value::Array(files)) if !files.is_empty() => {
                        files.iter().map(|f| py_str_always(Some(f), "")).collect()
                    }
                    _ => py_splitlines(&patch)
                        .iter()
                        .filter(|ln| {
                            ln.starts_with("*** Update File:")
                                || ln.starts_with("*** Add File:")
                                || ln.starts_with("*** Delete File:")
                        })
                        .map(|ln| {
                            ln.split_once(':')
                                .map(|(_, rest)| rest.trim().to_string())
                                .unwrap_or_default()
                        })
                        .collect(),
                };
                let patch_lines = py_splitlines(&patch);
                let adds = patch_lines.iter().filter(|ln| ln.starts_with('+')).count();
                let dels = patch_lines.iter().filter(|ln| ln.starts_with('-')).count();
                let ok = !matches!(
                    result.and_then(|r| r.get("ok")),
                    Some(Value::Bool(false))
                );
                let mut body = diff(&patch);
                if !ok {
                    body.push_str(&format!(
                        "<pre class=\"out\">{}</pre>",
                        html_escape(&py_str_always(
                            result.and_then(|r| r.get("error")),
                            ""
                        ))
                    ));
                }
                let arg = files.iter().map(|f| rel(f)).collect::<Vec<_>>().join(", ");
                out.push(format!(
                    "<div class=\"entry\">{}</div>",
                    tool(
                        if ok { "" } else { "bad" },
                        "Edit",
                        &arg,
                        &format!("+{adds} −{dels}"),
                        &body,
                        false
                    )
                ));
            }
            "view_image" => {
                let path_text = py_str_or_empty(
                    result
                        .and_then(|r| r.get("path"))
                        .filter(|v| truthy(Some(v)))
                        .or_else(|| call_args.get("path")),
                );
                let path = PathBuf::from(&path_text);
                let ok = !matches!(
                    result.and_then(|r| r.get("ok")),
                    Some(Value::Bool(false))
                );
                let body = if ok { img_tag(&path) } else { String::new() };
                out.push(format!(
                    "<div class=\"entry\">{}</div>",
                    tool(
                        if ok { "" } else { "bad" },
                        "View",
                        &rel(&py_path_str(&path)),
                        "",
                        &body,
                        false
                    )
                ));
            }
            "finish" => {
                let cut = if truthy(e.get("partial")) {
                    "<p class=\"note\">… the rest of this reply was not kept in the log</p>"
                } else {
                    ""
                };
                out.push(format!(
                    "<div class=\"entry done reply\">{}{cut}</div>",
                    md(e.get("summary").and_then(Value::as_str).unwrap_or_default())
                ));
            }
            "edit" if truthy(e.get("viewed")) => {
                let viewed = e
                    .get("viewed")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                out.push(format!(
                    "<div class=\"entry\">{}</div>",
                    tool("", "View", &viewed_note(&viewed), "", "", false)
                ));
            }
            "edit" => {
                let who = if truthy(e.get("you")) {
                    "You edited the context"
                } else {
                    "The model edited its context"
                };
                out.push(format!(
                    "<div class=\"note\">✂ {who}: {}</div>",
                    html_escape(&edit_note(&e))
                ));
            }
            "compaction" | "compaction_failed" => {
                out.push(format!(
                    "<div class=\"note\">{}</div>",
                    html_escape(&compaction_note(&e))
                ));
            }
            "interrupt" => out.push("<div class=\"note\">Interrupted</div>".to_string()),
            "refusal" => {
                out.push("<div class=\"note\">The model declined to continue</div>".to_string())
            }
            _ => {}
        }
    }
    let mut stats: Vec<(String, String)> = Vec::new();
    if !meta.is_empty() {
        let inp = py_int(meta.get("input_tokens"));
        let cached = if inp != 0 {
            format!(
                "{:.0}%",
                100.0 * py_int(meta.get("cached_tokens")) as f64 / inp as f64
            )
        } else {
            "–".to_string()
        };
        let cost = if meta
            .get("cost_known")
            .map(|v| truthy(Some(v)))
            .unwrap_or(true)
        {
            format!(
                "{}${:.2}",
                if meta.get("auth").and_then(Value::as_str) == Some("chatgpt") {
                    "≈"
                } else {
                    ""
                },
                py_float(meta.get("cost_usd"))
            )
        } else {
            "unknown".to_string()
        };
        stats = vec![
            (
                "Model calls".into(),
                py_str_always(meta.get("model_calls").or(Some(&Value::from(0))), "0"),
            ),
            (
                "Tool calls".into(),
                py_str_always(meta.get("tool_calls").or(Some(&Value::from(0))), "0"),
            ),
            ("Input tokens".into(), py_commas(inp)),
            ("Cached".into(), cached),
            (
                "Output tokens".into(),
                py_commas(py_int(meta.get("output_tokens"))),
            ),
            (
                if meta.get("auth").and_then(Value::as_str) == Some("chatgpt") {
                    "Cost at API prices".into()
                } else {
                    "Cost".into()
                },
                cost,
            ),
            (
                "Context edits".into(),
                py_str_always(meta.get("transcript_edits").or(Some(&Value::from(0))), "0"),
            ),
        ];
    }
    let started: String = py_str_or_empty(s.get("created"))
        .replace('T', " ")
        .chars()
        .take(16)
        .collect();
    let head = format!(
        "<header><h1>{}</h1><div class=\"meta\">{} · {} · {} · started {}</div></header>\
         <div class=\"stats\">{}</div>",
        html_escape(&title),
        html_escape(&py_str_or_empty(cfg.get("model"))),
        html_escape(&py_str_or_empty(cfg.get("reasoning_effort"))),
        html_escape(&py_str_or_empty(s.get("cwd"))),
        html_escape(&started),
        stats
            .iter()
            .map(|(k, v)| format!(
                "<div class=\"stat\"><b>{}</b>{}</div>",
                html_escape(v),
                html_escape(k)
            ))
            .collect::<String>()
    );
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{} · Freehand</title><style>{CSS}</style></head><body><main>{head}{}\
         <footer>Exported from Freehand {} on {} · session {}</footer></main></body></html>\n",
        html_escape(&title),
        out.join("\n"),
        crate::agent::VERSION,
        local_now(),
        html_escape(&dir_name)
    )
}

/// `str(Path(...))`: "" is ".", duplicate separators and "." components fold.
fn py_path_str(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text.is_empty() {
        return ".".to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        use std::path::Component;
        match component {
            Component::RootDir => parts.push(String::new()),
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_string()),
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::Prefix(prefix) => {
                parts.push(prefix.as_os_str().to_string_lossy().into_owned())
            }
        }
    }
    let joined = parts.join("/");
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// `time.strftime('%Y-%m-%d %H:%M')` in local time.
fn local_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    #[cfg(unix)]
    unsafe {
        let t: i64 = secs;
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&t as *const i64 as *const _, &mut tm).is_null() {
            return format!(
                "{:04}-{:02}-{:02} {:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min
            );
        }
    }
    // UTC fallback (Windows): civil-from-days.
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        tod / 3600,
        (tod % 3600) / 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---- small Python-semantics helpers -------------------------------------------------------------- //

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `str(value or "")`.
fn py_str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) {
        py_str_always(v, "")
    } else {
        String::new()
    }
}

/// `str(value)` where a missing key takes *default* and None stays "None".
pub(crate) fn py_str_always(v: Option<&Value>, default: &str) -> String {
    match v {
        None => default.to_string(),
        Some(Value::Null) => "None".to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => py_number(n),
        Some(other) => py_repr(other),
    }
}

/// `repr(value)` for containers, as str() of a list/dict prints it.
fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => py_number(n),
        Value::String(s) => {
            let quote = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::new();
            out.push(quote);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, item)| format!(
                    "{}: {}",
                    py_repr(&Value::String(k.clone())),
                    py_repr(item)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `int(value or 0)`.
fn py_int(v: Option<&Value>) -> i64 {
    if !truthy(v) {
        return 0;
    }
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// `float(value or 0)`.
fn py_float(v: Option<&Value>) -> f64 {
    if !truthy(v) {
        return 0.0;
    }
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => f64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `value == 0` in Python (False and 0.0 count).
fn py_equals_zero(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(false)) => true,
        Some(Value::Number(n)) => n.as_f64().map(|f| f == 0.0).unwrap_or(false),
        _ => false,
    }
}

/// Python `f"{value:,}"` for integers.
fn py_commas(value: i64) -> String {
    let sign = if value < 0 { "-" } else { "" };
    let digits = value.unsigned_abs().to_string();
    let mut out = String::from(sign);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Python `str.splitlines()`.
fn py_splitlines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
            }
            '\n' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => lines.push(std::mem::take(&mut current)),
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// `json.dumps(value)` with default separators; ensure_ascii as given.
fn json_dumps_py(v: &Value, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_json_py(v, ensure_ascii, &mut out);
    out
}

fn write_json_py(v: &Value, ensure_ascii: bool, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&py_number(n)),
        Value::String(s) => write_json_string_py(s, ensure_ascii, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_json_py(item, ensure_ascii, out);
            }
            out.push(']');
        }
        Value::Object(map) => write_json_object_py(map, ensure_ascii, out),
    }
}

fn write_json_object_py(map: &Map<String, Value>, ensure_ascii: bool, out: &mut String) {
    out.push('{');
    for (i, (k, item)) in map.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_json_string_py(k, ensure_ascii, out);
        out.push_str(": ");
        write_json_py(item, ensure_ascii, out);
    }
    out.push('}');
}

fn write_json_string_py(s: &str, ensure_ascii: bool, out: &mut String) {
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
            c if ensure_ascii && (c as u32) > 0x7e => {
                let n = c as u32;
                if n > 0xffff {
                    let v = n - 0x10000;
                    out.push_str(&format!(
                        "\\u{:04x}\\u{:04x}",
                        0xd800 + (v >> 10),
                        0xdc00 + (v & 0x3ff)
                    ));
                } else {
                    out.push_str(&format!("\\u{n:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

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

// ---- Markdown: markdown-it("commonmark", {html: false, linkify: false}) + table + strikethrough -- //

fn md(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_string).collect();
    if lines.last().map(|l| l.is_empty()).unwrap_or(false) && normalized.ends_with('\n') {
        lines.pop();
    }
    let mut renderer = MdRenderer {
        refs: std::collections::HashMap::new(),
    };
    renderer.extract_refs(&mut lines);
    let blocks = renderer.parse_blocks(&lines);
    renderer.render_blocks(&blocks, false)
}

struct MdRenderer {
    refs: std::collections::HashMap<String, (String, Option<String>)>,
}

enum Block {
    Para(String),
    Html(String),
}

impl MdRenderer {
    fn render_blocks(&self, blocks: &[Block], tight: bool) -> String {
        let mut out = String::new();
        for (i, block) in blocks.iter().enumerate() {
            match block {
                Block::Para(src) => {
                    if tight {
                        out.push_str(&self.inline(src, false));
                        if i + 1 < blocks.len() {
                            out.push('\n');
                        }
                    } else {
                        out.push_str(&format!("<p>{}</p>\n", self.inline(src, false)));
                    }
                }
                Block::Html(html) => out.push_str(html),
            }
        }
        out
    }

    fn extract_refs(&mut self, lines: &mut [String]) {
        let mut i = 0;
        while i < lines.len() {
            let prev_blank = i == 0 || lines[i - 1].trim().is_empty();
            if prev_blank {
                if let Some((label, dest, title, consumed)) = parse_ref_def(&lines[i..]) {
                    self.refs
                        .entry(normalize_label(&label))
                        .or_insert((dest, title));
                    for line in &mut lines[i..i + consumed] {
                        line.clear();
                    }
                    i += consumed;
                    continue;
                }
            }
            i += 1;
        }
    }

    fn parse_blocks(&self, lines: &[String]) -> Vec<Block> {
        let mut blocks = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let line = &lines[i];
            if line.trim().is_empty() {
                i += 1;
                continue;
            }
            let indent = indent_cols(line);
            // Fenced code.
            if indent <= 3 {
                if let Some(fence) = parse_fence(line) {
                    let (ch, len, info) = fence;
                    let mut content: Vec<String> = Vec::new();
                    i += 1;
                    while i < lines.len() {
                        if is_closing_fence(&lines[i], ch, len) {
                            i += 1;
                            break;
                        }
                        content.push(strip_indent(&lines[i], indent));
                        i += 1;
                    }
                    let mut code = content.join("\n");
                    if !content.is_empty() {
                        code.push('\n');
                    }
                    let class = if info.is_empty() {
                        String::new()
                    } else {
                        let lang = info.split_whitespace().next().unwrap_or_default();
                        format!(" class=\"language-{}\"", md_escape_attr(lang))
                    };
                    blocks.push(Block::Html(format!(
                        "<pre><code{class}>{}</code></pre>\n",
                        md_escape(&code)
                    )));
                    continue;
                }
                if let Some((level, text)) = parse_atx(line) {
                    blocks.push(Block::Html(format!(
                        "<h{level}>{}</h{level}>\n",
                        self.inline(&text, false)
                    )));
                    i += 1;
                    continue;
                }
                if is_thematic(line) {
                    blocks.push(Block::Html("<hr>\n".to_string()));
                    i += 1;
                    continue;
                }
                if is_quote_line(line) {
                    let mut inner: Vec<String> = Vec::new();
                    while i < lines.len() {
                        if is_quote_line(&lines[i]) {
                            inner.push(strip_quote(&lines[i]));
                            i += 1;
                        } else if !lines[i].trim().is_empty()
                            && inner.last().map(|l| !l.trim().is_empty()).unwrap_or(false)
                            && !starts_block(&lines[i], false)
                        {
                            // lazy continuation of the paragraph inside
                            inner.push(lines[i].clone());
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    let inner_blocks = self.parse_blocks(&inner);
                    blocks.push(Block::Html(format!(
                        "<blockquote>\n{}</blockquote>\n",
                        self.render_blocks(&inner_blocks, false)
                    )));
                    continue;
                }
                if parse_marker(line).is_some() {
                    blocks.push(Block::Html(self.parse_list(lines, &mut i)));
                    continue;
                }
                // Table: this line is the header, the next the delimiter row.
                if i + 1 < lines.len() {
                    if let Some(table) = self.try_table(lines, &mut i) {
                        blocks.push(Block::Html(table));
                        continue;
                    }
                }
            }
            if indent >= 4 {
                let mut content: Vec<String> = Vec::new();
                while i < lines.len() && (indent_cols(&lines[i]) >= 4 || lines[i].trim().is_empty())
                {
                    content.push(strip_indent(&lines[i], 4));
                    i += 1;
                }
                while content.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
                    content.pop();
                }
                let mut code = content.join("\n");
                if !content.is_empty() {
                    code.push('\n');
                }
                blocks.push(Block::Html(format!(
                    "<pre><code>{}</code></pre>\n",
                    md_escape(&code)
                )));
                continue;
            }
            // Paragraph (or setext heading).
            let mut para: Vec<String> = vec![strip_indent(line, 3)];
            i += 1;
            let mut setext: Option<u8> = None;
            while i < lines.len() {
                let next = &lines[i];
                if next.trim().is_empty() {
                    break;
                }
                if indent_cols(next) <= 3 {
                    if let Some(level) = setext_level(next) {
                        setext = Some(level);
                        i += 1;
                        break;
                    }
                    if starts_block(next, true) {
                        break;
                    }
                }
                para.push(next.trim_start().to_string());
                i += 1;
            }
            let text = para.join("\n");
            match setext {
                Some(level) => blocks.push(Block::Html(format!(
                    "<h{level}>{}</h{level}>\n",
                    self.inline(text.trim(), false)
                ))),
                None => blocks.push(Block::Para(text.trim().to_string())),
            }
        }
        blocks
    }

    fn try_table(&self, lines: &[String], i: &mut usize) -> Option<String> {
        let header = split_row(&lines[*i]);
        let aligns = table_aligns(&lines[*i + 1])?;
        if header.len() != aligns.len() || header.is_empty() {
            return None;
        }
        // markdown-it requires a pipe in the header or delimiter row.
        if !lines[*i].contains('|') && !lines[*i + 1].contains('|') {
            return None;
        }
        *i += 2;
        let mut rows: Vec<Vec<String>> = Vec::new();
        while *i < lines.len() && !lines[*i].trim().is_empty() {
            let mut cells = split_row(&lines[*i]);
            cells.resize(aligns.len(), String::new());
            cells.truncate(aligns.len());
            rows.push(cells);
            *i += 1;
        }
        let style = |align: &str| {
            if align.is_empty() {
                String::new()
            } else {
                format!(" style=\"text-align:{align}\"")
            }
        };
        let mut out = String::from("<table>\n<thead>\n<tr>\n");
        for (cell, align) in header.iter().zip(&aligns) {
            out.push_str(&format!(
                "<th{}>{}</th>\n",
                style(align),
                self.inline(cell.trim(), false)
            ));
        }
        out.push_str("</tr>\n</thead>\n");
        if !rows.is_empty() {
            out.push_str("<tbody>\n");
            for row in &rows {
                out.push_str("<tr>\n");
                for (cell, align) in row.iter().zip(&aligns) {
                    out.push_str(&format!(
                        "<td{}>{}</td>\n",
                        style(align),
                        self.inline(cell.trim(), false)
                    ));
                }
                out.push_str("</tr>\n");
            }
            out.push_str("</tbody>\n");
        }
        out.push_str("</table>\n");
        Some(out)
    }

    fn parse_list(&self, lines: &[String], i: &mut usize) -> String {
        let first = parse_marker(&lines[*i]).expect("list marker checked by caller");
        let ordered = first.ordered;
        let start = first.number;
        let mut items: Vec<Vec<String>> = Vec::new();
        let mut loose = false;
        while *i < lines.len() {
            let Some(marker) = parse_marker(&lines[*i]) else {
                break;
            };
            if marker.kind_key() != first.kind_key() || marker.indent > 3 {
                break;
            }
            let content_indent = marker.content_indent;
            let mut item: Vec<String> = vec![marker.rest.clone()];
            *i += 1;
            let mut blanks = 0usize;
            while *i < lines.len() {
                let line = &lines[*i];
                if line.trim().is_empty() {
                    // Look ahead: blank lines belong to the item only if indented content or
                    // another item follows.
                    let mut j = *i;
                    while j < lines.len() && lines[j].trim().is_empty() {
                        j += 1;
                    }
                    if j >= lines.len() {
                        *i = j;
                        break;
                    }
                    let next = &lines[j];
                    if indent_cols(next) >= content_indent {
                        loose = true;
                        for _ in *i..j {
                            item.push(String::new());
                        }
                        *i = j;
                        continue;
                    }
                    if parse_marker(next)
                        .map(|m| m.kind_key() == first.kind_key() && m.indent <= 3)
                        .unwrap_or(false)
                    {
                        loose = true;
                        *i = j;
                        break;
                    }
                    *i = j;
                    blanks = usize::MAX; // the list ends after this item
                    break;
                }
                if indent_cols(line) >= content_indent {
                    item.push(strip_indent(line, content_indent));
                    *i += 1;
                    continue;
                }
                if parse_marker(line).map(|m| m.indent <= 3).unwrap_or(false) {
                    break; // next item, or a different list
                }
                if starts_block(line, false) {
                    blanks = usize::MAX;
                    break;
                }
                // Lazy continuation of the item's paragraph.
                if item.last().map(|l| !l.trim().is_empty()).unwrap_or(false) {
                    item.push(line.trim_start().to_string());
                    *i += 1;
                    continue;
                }
                blanks = usize::MAX;
                break;
            }
            // A blank line inside the item (with content after it) makes the list loose.
            let last_content = item.iter().rposition(|l| !l.trim().is_empty()).unwrap_or(0);
            if item[..last_content].iter().any(|l| l.trim().is_empty()) {
                loose = true;
            }
            while item.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
                item.pop();
            }
            items.push(item);
            if blanks == usize::MAX {
                break;
            }
        }
        let mut out = if ordered {
            if start != 1 {
                format!("<ol start=\"{start}\">\n")
            } else {
                "<ol>\n".to_string()
            }
        } else {
            "<ul>\n".to_string()
        };
        for item in &items {
            let blocks = self.parse_blocks(item);
            if blocks.is_empty() {
                out.push_str("<li></li>\n");
            } else if loose {
                out.push_str(&format!(
                    "<li>\n{}</li>\n",
                    self.render_blocks(&blocks, false)
                ));
            } else {
                out.push_str(&format!("<li>{}</li>\n", self.render_blocks(&blocks, true)));
            }
        }
        out.push_str(if ordered { "</ol>\n" } else { "</ul>\n" });
        out
    }

    fn inline(&self, text: &str, in_link: bool) -> String {
        let mut nodes = self.tokenize_inline(text, in_link);
        process_emphasis(&mut nodes);
        nodes.iter().map(render_node).collect()
    }

    fn tokenize_inline(&self, text: &str, in_link: bool) -> Vec<Node> {
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut nodes: Vec<Node> = Vec::new();
        let mut buf = String::new();
        let mut idx = 0usize; // index into chars
        let byte_at = |idx: usize| chars.get(idx).map(|(b, _)| *b).unwrap_or(text.len());
        while idx < chars.len() {
            let (_, c) = chars[idx];
            match c {
                '\\' => {
                    let next = chars.get(idx + 1).map(|(_, c)| *c);
                    match next {
                        Some('\n') => {
                            flush_text(&mut nodes, &mut buf);
                            nodes.push(Node::Html("<br>\n".to_string()));
                            idx += 2;
                        }
                        Some(p) if p.is_ascii_punctuation() => {
                            buf.push(p);
                            idx += 2;
                        }
                        _ => {
                            buf.push('\\');
                            idx += 1;
                        }
                    }
                }
                '`' => {
                    let run = count_run(&chars, idx, '`');
                    match find_code_close(&chars, idx + run, run) {
                        Some(close) => {
                            flush_text(&mut nodes, &mut buf);
                            let raw = &text[byte_at(idx + run)..byte_at(close)];
                            let mut content = raw.replace('\n', " ");
                            if content.len() > 1
                                && content.starts_with(' ')
                                && content.ends_with(' ')
                                && !content.trim().is_empty()
                            {
                                content = content[1..content.len() - 1].to_string();
                            }
                            nodes.push(Node::Html(format!("<code>{}</code>", md_escape(&content))));
                            idx = close + run;
                        }
                        None => {
                            buf.push_str(&"`".repeat(run));
                            idx += run;
                        }
                    }
                }
                '<' => {
                    let rest = &text[byte_at(idx)..];
                    match parse_autolink(rest) {
                        Some((href, label, len)) => {
                            flush_text(&mut nodes, &mut buf);
                            nodes.push(Node::Html(format!(
                                "<a href=\"{}\">{}</a>",
                                md_escape_attr(&normalize_link(&href)),
                                md_escape(&label)
                            )));
                            idx += rest[..len].chars().count();
                        }
                        None => {
                            buf.push('<');
                            idx += 1;
                        }
                    }
                }
                '&' => {
                    let rest = &text[byte_at(idx)..];
                    match parse_entity(rest) {
                        Some((decoded, len)) => {
                            buf.push_str(&decoded);
                            idx += rest[..len].chars().count();
                        }
                        None => {
                            buf.push('&');
                            idx += 1;
                        }
                    }
                }
                '!' if chars.get(idx + 1).map(|(_, c)| *c) == Some('[') => {
                    match self.parse_link_like(text, byte_at(idx + 1), in_link) {
                        Some((label, dest, title, end_byte)) => {
                            flush_text(&mut nodes, &mut buf);
                            let alt = plain_text(&self.inline(&label, true));
                            let title_attr = title
                                .map(|t| format!(" title=\"{}\"", md_escape_attr(&t)))
                                .unwrap_or_default();
                            nodes.push(Node::Html(format!(
                                "<img src=\"{}\" alt=\"{}\"{title_attr}>",
                                md_escape_attr(&normalize_link(&dest)),
                                md_escape_attr(&alt)
                            )));
                            idx += text[byte_at(idx)..end_byte].chars().count();
                        }
                        None => {
                            buf.push('!');
                            idx += 1;
                        }
                    }
                }
                '[' if !in_link => match self.parse_link_like(text, byte_at(idx), in_link) {
                    Some((label, dest, title, end_byte)) => {
                        flush_text(&mut nodes, &mut buf);
                        let title_attr = title
                            .map(|t| format!(" title=\"{}\"", md_escape_attr(&t)))
                            .unwrap_or_default();
                        nodes.push(Node::Html(format!(
                            "<a href=\"{}\"{title_attr}>{}</a>",
                            md_escape_attr(&normalize_link(&dest)),
                            self.inline(&label, true)
                        )));
                        idx += text[byte_at(idx)..end_byte].chars().count();
                    }
                    None => {
                        buf.push('[');
                        idx += 1;
                    }
                },
                '*' | '_' | '~' => {
                    let run = count_run(&chars, idx, c);
                    if c == '~' && run < 2 {
                        buf.push('~');
                        idx += 1;
                        continue;
                    }
                    flush_text(&mut nodes, &mut buf);
                    let prev = if idx == 0 {
                        None
                    } else {
                        Some(chars[idx - 1].1)
                    };
                    let next = chars.get(idx + run).map(|(_, c)| *c);
                    let (can_open, can_close) = flanking(c, prev, next);
                    nodes.push(Node::Delim {
                        ch: c,
                        count: run,
                        can_open,
                        can_close,
                        active: true,
                    });
                    idx += run;
                }
                '\n' => {
                    // Two or more spaces before the break: a hard break.
                    let trailing = buf.chars().rev().take_while(|c| *c == ' ').count();
                    if trailing >= 2 {
                        for _ in 0..trailing {
                            buf.pop();
                        }
                        flush_text(&mut nodes, &mut buf);
                        nodes.push(Node::Html("<br>\n".to_string()));
                    } else {
                        buf.push('\n');
                    }
                    idx += 1;
                }
                c => {
                    buf.push(c);
                    idx += 1;
                }
            }
        }
        flush_text(&mut nodes, &mut buf);
        nodes
    }

    /// `[label](dest "title")`, `[label][ref]`, `[label][]`, `[label]` starting at the `[`
    /// (byte offset). Returns (label, dest, title, end byte).
    fn parse_link_like(
        &self,
        text: &str,
        open: usize,
        _in_link: bool,
    ) -> Option<(String, String, Option<String>, usize)> {
        let close = find_bracket_close(text, open)?;
        let label = text[open + 1..close].to_string();
        let after = close + 1;
        let rest = &text[after..];
        if let Some(paren) = rest.strip_prefix('(') {
            let (dest, title, used) = parse_link_destination(paren)?;
            return Some((label, dest, title, after + 1 + used));
        }
        if rest.starts_with('[') {
            if let Some(ref_close) = find_bracket_close(text, after) {
                let ref_label = &text[after + 1..ref_close];
                let key = if ref_label.is_empty() {
                    normalize_label(&label)
                } else {
                    normalize_label(ref_label)
                };
                if let Some((dest, title)) = self.refs.get(&key) {
                    return Some((label, dest.clone(), title.clone(), ref_close + 1));
                }
                return None;
            }
        }
        // Shortcut reference.
        if let Some((dest, title)) = self.refs.get(&normalize_label(&label)) {
            return Some((label, dest.clone(), title.clone(), after));
        }
        None
    }
}

enum Node {
    Html(String),
    Text(String),
    Delim {
        ch: char,
        count: usize,
        can_open: bool,
        can_close: bool,
        active: bool,
    },
}

fn flush_text(nodes: &mut Vec<Node>, buf: &mut String) {
    if !buf.is_empty() {
        nodes.push(Node::Text(std::mem::take(buf)));
    }
}

fn render_node(node: &Node) -> String {
    match node {
        Node::Html(html) => html.clone(),
        Node::Text(text) => md_escape(text),
        Node::Delim { ch, count, .. } => ch.to_string().repeat(*count),
    }
}

/// markdown-it's escapeHtml: & < > " (not ').
fn md_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

fn md_escape_attr(text: &str) -> String {
    md_escape(text)
}

fn count_run(chars: &[(usize, char)], start: usize, ch: char) -> usize {
    chars[start..].iter().take_while(|(_, c)| *c == ch).count()
}

fn find_code_close(chars: &[(usize, char)], start: usize, run: usize) -> Option<usize> {
    let mut i = start;
    while i < chars.len() {
        if chars[i].1 == '`' {
            let found = count_run(chars, i, '`');
            if found == run {
                return Some(i);
            }
            i += found;
        } else {
            i += 1;
        }
    }
    None
}

fn flanking(ch: char, prev: Option<char>, next: Option<char>) -> (bool, bool) {
    let prev_ws = prev.map(|c| c.is_whitespace()).unwrap_or(true);
    let next_ws = next.map(|c| c.is_whitespace()).unwrap_or(true);
    let prev_punct = prev.map(|c| c.is_ascii_punctuation()).unwrap_or(false);
    let next_punct = next.map(|c| c.is_ascii_punctuation()).unwrap_or(false);
    let left = !next_ws && (!next_punct || prev_ws || prev_punct);
    let right = !prev_ws && (!prev_punct || next_ws || next_punct);
    if ch == '_' {
        (
            left && (!right || prev_punct),
            right && (!left || next_punct),
        )
    } else {
        (left, right)
    }
}

fn process_emphasis(nodes: &mut Vec<Node>) {
    let mut closer = 0;
    while closer < nodes.len() {
        let (ch, close_count, can_open, can_close, active) = match &nodes[closer] {
            Node::Delim {
                ch,
                count,
                can_open,
                can_close,
                active,
            } => (*ch, *count, *can_open, *can_close, *active),
            _ => {
                closer += 1;
                continue;
            }
        };
        if !active || !can_close || close_count == 0 {
            closer += 1;
            continue;
        }
        // Nearest preceding opener of the same character.
        let mut opener: Option<usize> = None;
        for j in (0..closer).rev() {
            if let Node::Delim {
                ch: och,
                count: ocount,
                can_open: o_open,
                can_close: o_close,
                active: o_active,
            } = &nodes[j]
            {
                if *och != ch || !o_active || !o_open || *ocount == 0 {
                    continue;
                }
                if ch == '~' && (*ocount < 2 || close_count < 2) {
                    continue;
                }
                // Rule of 3.
                if (can_open || *o_close)
                    && (ocount + close_count) % 3 == 0
                    && !(*ocount % 3 == 0 && close_count % 3 == 0)
                {
                    continue;
                }
                opener = Some(j);
                break;
            }
        }
        let Some(open_idx) = opener else {
            closer += 1;
            continue;
        };
        let open_count = match &nodes[open_idx] {
            Node::Delim { count, .. } => *count,
            _ => unreachable!(),
        };
        let used = if ch == '~' || (open_count >= 2 && close_count >= 2) {
            2
        } else {
            1
        };
        let tag = match (ch, used) {
            ('~', _) => "del",
            (_, 2) => "strong",
            _ => "em",
        };
        let inner: String = nodes[open_idx + 1..closer]
            .iter()
            .map(render_node)
            .collect();
        // Delimiters inside the match can no longer pair across it.
        for node in &mut nodes[open_idx + 1..closer] {
            if let Node::Delim { active, .. } = node {
                *active = false;
            }
        }
        let wrapped = Node::Html(format!("<{tag}>{inner}</{tag}>"));
        if let Node::Delim { count, .. } = &mut nodes[open_idx] {
            *count -= used;
        }
        if let Node::Delim { count, .. } = &mut nodes[closer] {
            *count -= used;
        }
        // Replace the inner nodes with the wrapped one, keeping leftover delimiters.
        let tail: Vec<Node> = nodes.drain(closer..).collect();
        nodes.truncate(open_idx + 1);
        nodes.push(wrapped);
        let wrapped_idx = nodes.len() - 1;
        nodes.extend(tail);
        closer = wrapped_idx + 1;
        // If the closer still has count left, it sits right after the wrapped node; retry it
        // (e.g. ***a***), unless the opener is exhausted and no other opener exists, which the
        // scan above then decides.
        if let Node::Delim { count, .. } = &nodes[closer] {
            if *count == 0 {
                closer += 1;
            }
        }
    }
}

fn find_bracket_close(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => {
                let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
                let mut j = i + run;
                let mut closed = false;
                while j < bytes.len() {
                    if bytes[j] == b'`' {
                        let found = bytes[j..].iter().take_while(|b| **b == b'`').count();
                        if found == run {
                            j += found;
                            closed = true;
                            break;
                        }
                        j += found;
                    } else {
                        j += 1;
                    }
                }
                i = if closed { j } else { i + run };
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Inside `(...)`: destination and optional title; returns bytes used including the `)`.
fn parse_link_destination(text: &str) -> Option<(String, Option<String>, usize)> {
    let bytes = text.as_bytes();
    let mut i = skip_inline_ws(bytes, 0);
    let (dest, next) = parse_destination(text, i)?;
    i = next;
    let after_ws = skip_inline_ws(bytes, i);
    let mut title = None;
    if after_ws > i && after_ws < bytes.len() && bytes[after_ws] != b')' {
        let (parsed, next) = parse_title(text, after_ws)?;
        title = Some(parsed);
        i = skip_inline_ws(bytes, next);
    } else {
        i = after_ws;
    }
    if i < bytes.len() && bytes[i] == b')' {
        Some((dest, title, i + 1))
    } else {
        None
    }
}

fn skip_inline_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
        i += 1;
    }
    i
}

fn parse_destination(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if start < bytes.len() && bytes[start] == b'<' {
        let mut i = start + 1;
        let mut dest = String::new();
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() && (bytes[i + 1] as char).is_ascii_punctuation() => {
                    dest.push(bytes[i + 1] as char);
                    i += 2;
                }
                b'>' => return Some((decode_entities(&dest), i + 1)),
                b'\n' | b'<' => return None,
                _ => {
                    let ch_len = utf8_len(bytes[i]);
                    dest.push_str(&text[i..i + ch_len]);
                    i += ch_len;
                }
            }
        }
        return None;
    }
    let mut i = start;
    let mut depth = 0usize;
    let mut dest = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() && (bytes[i + 1] as char).is_ascii_punctuation() {
            dest.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if b <= b' ' || b == 0x7f {
            break;
        }
        let ch_len = utf8_len(b);
        dest.push_str(&text[i..i + ch_len]);
        i += ch_len;
    }
    if depth != 0 {
        return None;
    }
    Some((decode_entities(&dest), i))
}

fn parse_title(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let open = *bytes.get(start)?;
    let close = match open {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };
    let mut i = start + 1;
    let mut title = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() && (bytes[i + 1] as char).is_ascii_punctuation() => {
                title.push(bytes[i + 1] as char);
                i += 2;
            }
            b if b == close => return Some((decode_entities(&title), i + 1)),
            b'(' if open == b'(' => return None,
            _ => {
                let ch_len = utf8_len(bytes[i]);
                title.push_str(&text[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    None
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

fn parse_ref_def(lines: &[String]) -> Option<(String, String, Option<String>, usize)> {
    let line = &lines[0];
    if indent_cols(line) > 3 {
        return None;
    }
    let text = line.trim_start();
    if !text.starts_with('[') {
        return None;
    }
    let close = find_bracket_close(text, 0)?;
    let label = text[1..close].to_string();
    if label.is_empty() || label.chars().count() > 999 {
        return None;
    }
    let rest = text[close + 1..].strip_prefix(':')?;
    let rest = rest.trim_start();
    if rest.is_empty() {
        return None;
    }
    let (dest, used) = parse_destination(rest, 0)?;
    if dest.is_empty() {
        return None;
    }
    let tail = rest[used..].trim();
    if tail.is_empty() {
        // Title may be alone on the next line.
        if lines.len() > 1 {
            let next = lines[1].trim();
            if let Some((title, used)) = parse_title(next, 0) {
                if next[used..].trim().is_empty() {
                    return Some((label, dest, Some(title), 2));
                }
            }
        }
        return Some((label, dest, None, 1));
    }
    let (title, used) = parse_title(tail, 0)?;
    if tail[used..].trim().is_empty() {
        Some((label, dest, Some(title), 1))
    } else {
        None
    }
}

fn normalize_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// markdown-it validateLink + normalizeLink: dangerous schemes lose the href; the rest is
/// percent-encoded outside the URI reserved set.
fn normalize_link(dest: &str) -> String {
    let lowered = dest.trim().to_lowercase();
    for scheme in ["javascript:", "vbscript:", "file:"] {
        if lowered.starts_with(scheme) {
            return String::new();
        }
    }
    if lowered.starts_with("data:") && !lowered.starts_with("data:image/") {
        return String::new();
    }
    if let Some(kind) = lowered.strip_prefix("data:image/") {
        if !["gif", "png", "jpeg", "webp"]
            .iter()
            .any(|k| kind.starts_with(k))
        {
            return String::new();
        }
    }
    let mut out = String::new();
    for byte in dest.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b';' | b'/'
                    | b'?'
                    | b':'
                    | b'@'
                    | b'&'
                    | b'='
                    | b'+'
                    | b'$'
                    | b','
                    | b'#'
                    | b'-'
                    | b'_'
                    | b'.'
                    | b'!'
                    | b'~'
                    | b'*'
                    | b'\''
                    | b'('
                    | b')'
                    | b'['
                    | b']'
                    | b'%'
            );
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn parse_autolink(text: &str) -> Option<(String, String, usize)> {
    let end = text.find('>')?;
    let inner = &text[1..end];
    if inner.is_empty() || inner.chars().any(|c| c.is_whitespace() || c == '<') {
        return None;
    }
    // URI autolink: scheme of 2-32 chars, then anything but space/control/< >.
    if let Some((scheme, _)) = inner.split_once(':') {
        let valid_scheme = (2..=32).contains(&scheme.len())
            && scheme
                .chars()
                .next()
                .map(|c| c.is_ascii_alphabetic())
                .unwrap_or(false)
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
        if valid_scheme && !inner.chars().any(|c| (c as u32) < 0x20) {
            return Some((inner.to_string(), inner.to_string(), end + 1));
        }
    }
    // Email autolink.
    if let Some((local, domain)) = inner.rsplit_once('@') {
        let local_ok = !local.is_empty()
            && local.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(
                        c,
                        '.' | '!'
                            | '#'
                            | '$'
                            | '%'
                            | '&'
                            | '\''
                            | '*'
                            | '+'
                            | '/'
                            | '='
                            | '?'
                            | '^'
                            | '_'
                            | '`'
                            | '{'
                            | '|'
                            | '}'
                            | '~'
                            | '-'
                    )
            });
        let labels: Vec<&str> = domain.split('.').collect();
        let domain_ok = labels.len() >= 2
            && labels.iter().all(|l| {
                !l.is_empty()
                    && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                    && !l.starts_with('-')
                    && !l.ends_with('-')
            });
        if local_ok && domain_ok {
            return Some((format!("mailto:{inner}"), inner.to_string(), end + 1));
        }
    }
    None
}

fn decode_entities(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        match parse_entity(&rest[pos..]) {
            Some((decoded, len)) => {
                out.push_str(&decoded);
                rest = &rest[pos + len..];
            }
            None => {
                out.push('&');
                rest = &rest[pos + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn parse_entity(text: &str) -> Option<(String, usize)> {
    let semi = text.find(';')?;
    if semi > 32 {
        return None;
    }
    let body = &text[1..semi];
    if let Some(hex) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X")) {
        let n = u32::from_str_radix(hex, 16).ok()?;
        return Some((entity_char(n), semi + 1));
    }
    if let Some(dec) = body.strip_prefix('#') {
        let n: u32 = dec.parse().ok()?;
        return Some((entity_char(n), semi + 1));
    }
    named_entity(body).map(|s| (s.to_string(), semi + 1))
}

fn entity_char(n: u32) -> String {
    if n == 0 || n > 0x10ffff || (0xd800..0xe000).contains(&n) {
        return "\u{fffd}".to_string();
    }
    char::from_u32(n)
        .map(|c| c.to_string())
        .unwrap_or_else(|| "\u{fffd}".to_string())
}

fn named_entity(name: &str) -> Option<&'static str> {
    // The common named references; an unknown name stays literal, as markdown-it leaves it.
    Some(match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "laquo" => "«",
        "raquo" => "»",
        "times" => "×",
        "divide" => "÷",
        "plusmn" => "±",
        "deg" => "°",
        "micro" => "µ",
        "para" => "¶",
        "middot" => "·",
        "bull" => "•",
        "euro" => "€",
        "pound" => "£",
        "yen" => "¥",
        "cent" => "¢",
        "sect" => "§",
        "uml" => "¨",
        "ordf" => "ª",
        "ordm" => "º",
        "iexcl" => "¡",
        "iquest" => "¿",
        "szlig" => "ß",
        "agrave" => "à",
        "aacute" => "á",
        "acirc" => "â",
        "atilde" => "ã",
        "auml" => "ä",
        "aring" => "å",
        "aelig" => "æ",
        "ccedil" => "ç",
        "egrave" => "è",
        "eacute" => "é",
        "ecirc" => "ê",
        "euml" => "ë",
        "igrave" => "ì",
        "iacute" => "í",
        "icirc" => "î",
        "iuml" => "ï",
        "ntilde" => "ñ",
        "ograve" => "ò",
        "oacute" => "ó",
        "ocirc" => "ô",
        "otilde" => "õ",
        "ouml" => "ö",
        "oslash" => "ø",
        "ugrave" => "ù",
        "uacute" => "ú",
        "ucirc" => "û",
        "uuml" => "ü",
        "yacute" => "ý",
        "yuml" => "ÿ",
        "Agrave" => "À",
        "Aacute" => "Á",
        "Acirc" => "Â",
        "Atilde" => "Ã",
        "Auml" => "Ä",
        "Aring" => "Å",
        "AElig" => "Æ",
        "Ccedil" => "Ç",
        "Egrave" => "È",
        "Eacute" => "É",
        "Ecirc" => "Ê",
        "Euml" => "Ë",
        "Igrave" => "Ì",
        "Iacute" => "Í",
        "Icirc" => "Î",
        "Iuml" => "Ï",
        "Ntilde" => "Ñ",
        "Ograve" => "Ò",
        "Oacute" => "Ó",
        "Ocirc" => "Ô",
        "Otilde" => "Õ",
        "Ouml" => "Ö",
        "Oslash" => "Ø",
        "Ugrave" => "Ù",
        "Uacute" => "Ú",
        "Ucirc" => "Û",
        "Uuml" => "Ü",
        "Yacute" => "Ý",
        "larr" => "←",
        "uarr" => "↑",
        "rarr" => "→",
        "darr" => "↓",
        "harr" => "↔",
        "le" => "≤",
        "ge" => "≥",
        "ne" => "≠",
        "asymp" => "≈",
        "infin" => "∞",
        "sum" => "∑",
        "prod" => "∏",
        "radic" => "√",
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ε",
        "theta" => "θ",
        "lambda" => "λ",
        "mu" => "μ",
        "pi" => "π",
        "sigma" => "σ",
        "tau" => "τ",
        "phi" => "φ",
        "omega" => "ω",
        "Alpha" => "Α",
        "Beta" => "Β",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Phi" => "Φ",
        "Omega" => "Ω",
        "check" => "✓",
        "cross" => "✗",
        "star" => "★",
        "heart" => "♥",
        _ => return None,
    })
}

/// Alt text: the rendered inline with tags stripped and entities decoded back.
fn plain_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(pos) = rest.find('<') {
        out.push_str(&rest[..pos]);
        match rest[pos..].find('>') {
            Some(end) => rest = &rest[pos + end + 1..],
            None => break,
        }
    }
    out.push_str(rest);
    decode_entities(&out)
}

// ---- block-level line helpers -------------------------------------------------------------------- //

fn indent_cols(line: &str) -> usize {
    let mut cols = 0;
    for c in line.chars() {
        match c {
            ' ' => cols += 1,
            '\t' => cols += 4 - (cols % 4),
            _ => break,
        }
    }
    cols
}

/// Remove up to *cols* columns of leading indentation (a tab straddling the boundary leaves
/// spaces behind).
fn strip_indent(line: &str, cols: usize) -> String {
    let mut removed = 0;
    let mut idx = 0;
    for (i, c) in line.char_indices() {
        if removed >= cols {
            idx = i;
            break;
        }
        match c {
            ' ' => {
                removed += 1;
                idx = i + 1;
            }
            '\t' => {
                let width = 4 - (removed % 4);
                if removed + width > cols {
                    return format!("{}{}", " ".repeat(removed + width - cols), &line[i + 1..]);
                }
                removed += width;
                idx = i + 1;
            }
            _ => {
                idx = i;
                break;
            }
        }
        if i + c.len_utf8() >= line.len() {
            idx = line.len();
        }
    }
    line[idx..].to_string()
}

fn parse_fence(line: &str) -> Option<(char, usize, String)> {
    let text = strip_indent(line, 3);
    let ch = text.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let run = text.chars().take_while(|c| *c == ch).count();
    if run < 3 {
        return None;
    }
    let info = text[run..].trim().to_string();
    if ch == '`' && info.contains('`') {
        return None;
    }
    Some((ch, run, info))
}

fn is_closing_fence(line: &str, ch: char, len: usize) -> bool {
    if indent_cols(line) > 3 {
        return false;
    }
    let text = strip_indent(line, 3);
    let run = text.chars().take_while(|c| *c == ch).count();
    run >= len && text[run..].trim().is_empty()
}

fn parse_atx(line: &str) -> Option<(usize, String)> {
    let text = strip_indent(line, 3);
    let level = text.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &text[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let mut content = rest.trim().to_string();
    // Optional closing sequence of #s, preceded by a space.
    let trimmed = content.trim_end_matches('#');
    if trimmed.len() < content.len() && (trimmed.is_empty() || trimmed.ends_with([' ', '\t'])) {
        content = trimmed.trim_end().to_string();
    }
    Some((level, content))
}

fn is_thematic(line: &str) -> bool {
    if indent_cols(line) > 3 {
        return false;
    }
    let text = strip_indent(line, 3);
    let mut ch: Option<char> = None;
    let mut count = 0;
    for c in text.chars() {
        match c {
            ' ' | '\t' => {}
            '-' | '_' | '*' => match ch {
                None => {
                    ch = Some(c);
                    count += 1;
                }
                Some(k) if k == c => count += 1,
                _ => return false,
            },
            _ => return false,
        }
    }
    count >= 3
}

fn setext_level(line: &str) -> Option<u8> {
    let text = strip_indent(line, 3);
    let text = text.trim_end();
    if !text.is_empty() && text.chars().all(|c| c == '=') {
        Some(1)
    } else if !text.is_empty() && text.chars().all(|c| c == '-') {
        Some(2)
    } else {
        None
    }
}

fn is_quote_line(line: &str) -> bool {
    indent_cols(line) <= 3 && strip_indent(line, 3).starts_with('>')
}

fn strip_quote(line: &str) -> String {
    let text = strip_indent(line, 3);
    let rest = text.strip_prefix('>').unwrap_or(&text);
    // One optional space (or a tab to the next stop) after the marker.
    if let Some(stripped) = rest.strip_prefix(' ') {
        stripped.to_string()
    } else if let Some(stripped) = rest.strip_prefix('\t') {
        format!("   {stripped}")
    } else {
        rest.to_string()
    }
}

struct Marker {
    indent: usize,
    ordered: bool,
    number: u64,
    bullet: char, // '-', '+', '*', '.', ')' — changing it starts a new list
    content_indent: usize,
    rest: String,
}

impl Marker {
    fn kind_key(&self) -> (bool, char) {
        (self.ordered, self.bullet)
    }
}

fn parse_marker(line: &str) -> Option<Marker> {
    let indent = indent_cols(line);
    if indent > 3 {
        return None;
    }
    let text = strip_indent(line, 3);
    let bytes = text.as_bytes();
    let (ordered, number, bullet, marker_len) = match bytes.first() {
        Some(b @ (b'-' | b'+' | b'*')) => (false, 0, *b as char, 1),
        Some(b) if b.is_ascii_digit() => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits > 9 {
                return None;
            }
            let delim = *bytes.get(digits)?;
            if delim != b'.' && delim != b')' {
                return None;
            }
            let number: u64 = text[..digits].parse().ok()?;
            (true, number, delim as char, digits + 1)
        }
        _ => return None,
    };
    let after = &text[marker_len..];
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }
    // A thematic break is not a list item.
    if !ordered && is_thematic(line) {
        return None;
    }
    let spaces = indent_cols(after);
    let rest = after.trim_start_matches([' ', '\t']).to_string();
    let content_indent = if rest.is_empty() || spaces >= 5 {
        indent + marker_len + 1
    } else {
        indent + marker_len + spaces.max(1)
    };
    let rest = if rest.is_empty() {
        String::new()
    } else if spaces >= 5 {
        // The content starts one space after the marker; the rest is its indentation.
        strip_indent(after, 1)
    } else {
        rest
    };
    Some(Marker {
        indent,
        ordered,
        number,
        bullet,
        content_indent,
        rest,
    })
}

/// Whether a line starts a block that interrupts a paragraph (or, with *paragraph* false, any
/// block at all, for blockquote/list lazy continuation).
fn starts_block(line: &str, paragraph: bool) -> bool {
    if indent_cols(line) > 3 {
        return false;
    }
    if parse_fence(line).is_some() || parse_atx(line).is_some() || is_quote_line(line) {
        return true;
    }
    if is_thematic(line) {
        return true;
    }
    if let Some(marker) = parse_marker(line) {
        if paragraph {
            // Only a bullet list, or an ordered list starting at 1, interrupts; an empty item
            // never does.
            return !marker.rest.trim().is_empty() && (!marker.ordered || marker.number == 1);
        }
        return true;
    }
    false
}

fn split_row(line: &str) -> Vec<String> {
    let text = line.trim();
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    let mut first = true;
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                current.push('\\');
                current.push(chars.next().unwrap());
            }
            '|' => {
                if first && current.trim().is_empty() {
                    current.clear();
                } else {
                    cells.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
        first = false;
    }
    if !current.trim().is_empty() || cells.is_empty() {
        cells.push(current);
    }
    cells
}

fn table_aligns(line: &str) -> Option<Vec<String>> {
    if indent_cols(line) > 3 {
        return None;
    }
    let cells = split_row(line);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::new();
    for cell in &cells {
        let cell = cell.trim();
        let left = cell.starts_with(':');
        let right = cell.ends_with(':') && cell.len() > 1;
        let dashes = cell.trim_start_matches(':').trim_end_matches(':');
        if dashes.is_empty() || !dashes.chars().all(|c| c == '-') {
            return None;
        }
        aligns.push(
            match (left, right) {
                (true, true) => "center",
                (false, true) => "right",
                (true, false) => "left",
                (false, false) => "",
            }
            .to_string(),
        );
    }
    Some(aligns)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fh-export-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn plan_journal_projection_rejects_malformed_snapshots_without_partial_counts() {
        let good = json!({"kind":"plan_updated","plan_id":"plan-0123456789abcdef0123456789abcdef",
            "plan_revision":1,"turn_id":"boot-t1","updated_at_ms":7,"steps":[
                {"id":"a","title":"检查","status":"pending"},
                {"id":"b","title":"Work","status":"in_progress"},
                {"id":"c","title":"More work","status":"in_progress"},
                {"id":"d","title":"Done","status":"completed"}]});
        let projected = plan_entry(good.as_object().unwrap()).unwrap();
        assert_eq!(
            projected["counts"],
            json!({"pending":1,"in_progress":2,"completed":1,"total":4})
        );
        assert_eq!(projected["plan"]["steps"], good["steps"]);
        assert_eq!(projected["plan"]["counts"], projected["counts"]);
        let mut cases = Vec::new();
        for field in ["steps", "plan_id", "plan_revision", "updated_at_ms"] {
            let mut bad = good.clone();
            bad.as_object_mut().unwrap().shift_remove(field);
            cases.push((format!("missing {field}"), bad));
        }
        for (name, path, value) in [
            ("zero revision", "/plan_revision", json!(0)),
            ("negative revision", "/plan_revision", json!(-1)),
            ("revision overflow", "/plan_revision", json!(u64::MAX)),
            ("fractional revision", "/plan_revision", json!(1.5)),
            ("bad timestamp", "/updated_at_ms", json!("7")),
            ("bad turn", "/turn_id", json!(7)),
            ("bad plan id", "/plan_id", json!("plan-bad")),
            (
                "uppercase plan id",
                "/plan_id",
                json!("plan-ABCDEF0123456789abcdef0123456789"),
            ),
            ("null id nonempty", "/plan_id", Value::Null),
            ("empty id", "/steps/0/id", json!("")),
            ("unicode id", "/steps/0/id", json!("步骤")),
            ("bad first character", "/steps/0/id", json!(".a")),
            ("long id", "/steps/0/id", json!("a".repeat(65))),
            ("duplicate id", "/steps/1/id", json!("a")),
            ("blank title", "/steps/0/title", json!("")),
            ("whitespace title", "/steps/0/title", json!(" ")),
            ("untrimmed title", "/steps/0/title", json!(" 检查 ")),
            (
                "long unicode title",
                "/steps/0/title",
                json!("检".repeat(201)),
            ),
            ("unknown status", "/steps/0/status", json!("failed")),
            ("nonobject step", "/steps/0", Value::Null),
            ("nonarray steps", "/steps", json!({})),
            (
                "too many steps",
                "/steps",
                json!(vec![good["steps"][0].clone(); 51]),
            ),
            ("empty steps nonnull id", "/steps", json!([])),
        ] {
            let mut bad = good.clone();
            *bad.pointer_mut(path).unwrap() = value;
            cases.push((name.to_string(), bad));
        }
        for field in ["id", "title", "status"] {
            let mut bad = good.clone();
            bad["steps"][0].as_object_mut().unwrap().shift_remove(field);
            cases.push((format!("missing step {field}"), bad));
        }
        let mut extra = good.clone();
        extra["steps"][0]["counts"] = json!(999);
        cases.push(("unknown step field".into(), extra));
        for (name, bad) in cases {
            assert!(
                plan_entry(bad.as_object().unwrap()).is_none(),
                "accepted {name}: {bad}"
            );
        }
        let mut boundary = good.clone();
        boundary["steps"][0]["title"] = json!("检".repeat(200));
        boundary["steps"][0]["id"] = json!("a".repeat(64));
        boundary["steps"][1]["id"] = json!("A");
        boundary["counts"] = json!({"total":999});
        let projected = plan_entry(boundary.as_object().unwrap()).unwrap();
        assert_eq!(projected["counts"]["total"], 4);
        for turn in [Value::Null, json!("")] {
            boundary["turn_id"] = turn;
            assert!(plan_entry(boundary.as_object().unwrap()).unwrap()["turn_id"].is_null());
        }
    }

    #[test]
    fn plan_fold_ignores_stale_invalid_and_conflicting_lines_after_clear() {
        let dir = tempdir("plan-stale-after-clear");
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let update = |revision, title| json!({"kind":"plan_updated","plan_id":"plan-0123456789abcdef0123456789abcdef","plan_revision":revision,"updated_at_ms":1,"steps":[{"id":"a","title":title,"status":"pending"}]});
        let records = [
            json!({"kind":"user","text":"question"}),
            update(1, "first"),
            json!({"kind":"plan_updated","plan_id":null,"plan_revision":5,"updated_at_ms":2,"steps":[]}),
            update(4, "stale"),
            update(5, "conflict"),
            json!({"kind":"plan_updated","plan_revision":99,"plan_id":null,"updated_at_ms":3}),
            update(0, "zero"),
        ];
        let mut raw = records.iter().map(|r| format!("{r}\n")).collect::<String>();
        raw.push_str("{not-json}\n");
        raw.push_str(&update(100, "valid JSON but unterminated").to_string());
        std::fs::write(dir.join("log/journal.jsonl"), raw).unwrap();
        assert_eq!(
            current_plan(&dir).unwrap(),
            json!({"plan":null,"plan_revision":5,"plan_touched":true})
                .as_object()
                .unwrap()
                .clone()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_legacy_tool_name_is_not_rendered_as_structured_plan_or_current_state() {
        let dir = tempdir("plan-tool-collision-html");
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let records = [
            json!({"kind":"user","text":"legacy question"}),
            json!({"kind":"tool_call","tool":"plan","args":"{}","call_id":"legacy-plan"}),
            json!({"kind":"tool_result","tool":"plan","call_id":"legacy-plan","output":"legacy <output>"}),
        ];
        std::fs::write(
            dir.join("log/journal.jsonl"),
            records.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )
        .unwrap();
        assert!(current_plan(&dir).unwrap().is_empty());
        let rows = timeline(&dir);
        let legacy = rows.iter().find(|r| r["kind"] == "plan").unwrap();
        assert_eq!(legacy["tool_source"], true);
        let html = export_html(&dir);
        assert!(!html.contains("计划已清除"));
        assert!(html.contains("legacy &lt;output&gt;"), "{html}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_projection_rewinds_and_ignores_bad_and_incomplete_records() {
        use serde_json::json;
        let dir = tempdir("plan-fold");
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let plan = |revision, title| json!({"kind":"plan_updated","plan_id":"plan-0123456789abcdef0123456789abcdef","plan_revision":revision,"turn_id":null,"updated_at_ms":1,"steps":[{"id":"a","title":title,"status":"in_progress"}]});
        let records = [
            json!({"kind":"user","text":"one"}),
            plan(1, "<unsafe>"),
            plan(1, "conflict"),
            json!({"kind":"user","text":"two"}),
            plan(3, "later"),
            json!({"kind":"rewind","users":1}),
            json!({"kind":"plan_updated","plan_revision":9,"steps":[]}),
        ];
        let mut raw = records.iter().map(|r| format!("{r}\n")).collect::<String>();
        raw.push_str(&plan(10, "incomplete").to_string());
        std::fs::write(dir.join("log/journal.jsonl"), raw).unwrap();
        let state = current_plan(&dir).unwrap();
        assert_eq!(state["plan_revision"], 1);
        assert_eq!(state["plan"]["steps"][0]["title"], "<unsafe>");
        assert_eq!(state["plan"]["counts"]["in_progress"], 1);
        let html = export_html(&dir);
        assert!(html.contains("&lt;unsafe&gt;"));
        assert!(!html.contains("<unsafe>"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_clear_and_tool_collision_keep_distinct_history_shapes() {
        use serde_json::json;
        let dir = tempdir("plan-clear");
        let records = vec![
            json!({"kind":"tool_call","tool":"plan","args":"{}","call_id":"x"}),
            json!({"kind":"plan_updated","plan_id":null,"plan_revision":2,"turn_id":null,"updated_at_ms":5,"steps":[]}),
        ];
        let rows = timeline_events(records, &mut LazyKnown::new(&dir), 0);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["tool_source"], true);
        assert_eq!(rows[1]["kind"], "plan");
        assert!(rows[1]["plan"].is_null());
        let _ = std::fs::remove_dir_all(dir);
    }

    const PNG: &[u8] =
        b"\x89PNG\r\n\x1a\n\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

    #[test]
    fn saving_after_an_image_was_removed_keeps_every_remaining_attachment() {
        // test_image_storage.py
        let dir = tempdir("images");
        let first = store_image(&dir, &[PNG, b"first"].concat()).unwrap();
        let second = store_image(&dir, &[PNG, b"second"].concat()).unwrap();
        let third = store_image(&dir, &[PNG, b"third"].concat()).unwrap();
        std::fs::remove_file(&second).unwrap();
        let newest = store_image(&dir, &[PNG, b"newest"].concat()).unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), [PNG, b"first"].concat());
        assert_eq!(std::fs::read(&third).unwrap(), [PNG, b"third"].concat());
        assert_eq!(std::fs::read(&newest).unwrap(), [PNG, b"newest"].concat());
        assert_eq!(newest.file_name().unwrap(), "0004.png");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbering_continues_across_image_formats() {
        let dir = tempdir("numbering");
        let folder = dir.join("images");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("0007.jpg"), b"saved jpeg").unwrap();
        std::fs::write(folder.join("notes.txt"), "ignore me").unwrap();
        let image = store_image(&dir, PNG).unwrap();
        assert_eq!(image.file_name().unwrap(), "0008.png");
        assert_eq!(
            std::fs::read(folder.join("0007.jpg")).unwrap(),
            b"saved jpeg"
        );
        assert_eq!(stored_images(&dir).len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_journal(dir: &Path, entries: &[Value]) {
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let text = entries
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.join("log").join("journal.jsonl"), text).unwrap();
    }

    #[test]
    fn journal_splits_on_lf_only() {
        // Upstream 74db2df: only LF separates records, so a Unicode line
        // separator inside a message no longer drops (or splits) the event.
        let dir = tempdir("lf-only");
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let a = "{\"kind\":\"user\",\"text\":\"a\",\"ts\":1}";
        let b = "{\"kind\":\"assistant\",\"text\":\"b\",\"ts\":2}";
        let inside = "{\"kind\":\"user\",\"text\":\"x\u{2028}y\u{85}z\"}";
        let cases: Vec<(String, Vec<Value>)> = vec![
            (
                format!("{a}\n{b}\n"),
                vec![
                    serde_json::from_str(a).unwrap(),
                    serde_json::from_str(b).unwrap(),
                ],
            ),
            // CRLF: the \r is JSON whitespace after the record.
            (
                format!("{a}\r\n{b}\r\n"),
                vec![
                    serde_json::from_str(a).unwrap(),
                    serde_json::from_str(b).unwrap(),
                ],
            ),
            // A bare \r no longer separates: one unparseable line.
            (format!("{a}\r{b}\r"), vec![]),
            (
                format!("{inside}\n{b}"),
                vec![
                    serde_json::from_str(inside).unwrap(),
                    serde_json::from_str(b).unwrap(),
                ],
            ),
            (
                format!("\n\n{a}\nnot json\n123\n{b}"),
                vec![
                    serde_json::from_str(a).unwrap(),
                    json!(123),
                    serde_json::from_str(b).unwrap(),
                ],
            ),
            (String::new(), vec![]),
            (a.to_string(), vec![serde_json::from_str(a).unwrap()]),
        ];
        for (text, expected) in &cases {
            std::fs::write(dir.join("log").join("journal.jsonl"), text).unwrap();
            assert_eq!(&journal(&dir), expected, "journal text: {text:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn asked_count_matches_the_timeline() {
        let dir = tempdir("asked-count");
        let events = [
            json!({"ts": 1, "turn": 1, "kind": "user", "text": "one"}),
            json!({"ts": 2, "kind": "user", "text": "typed while working", "queued": true}),
            json!({"ts": 3, "kind": "user", "text": "[harness] shared", "context_only": true}),
            json!({"ts": 4, "kind": "assistant", "text": "answer"}),
            json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\":\"true\"}"}),
            json!({"kind": "tool_result", "tool": "bash", "exit_code": 0}),
            json!({"ts": 5, "kind": "user", "text": "two"}),
            json!({"ts": 6, "kind": "user", "text": "three"}),
            json!({"kind": "rewind", "users": 1}),
            json!({"ts": 7, "kind": "user", "text": "replacement"}),
            json!({"kind": "rewind", "users": 50}),
            json!({"kind": "rewind", "users": 0}),
            json!({"ts": 8, "kind": "user", "text": "four\u{2028}still one"}),
            json!({"ts": 9, "kind": "user", "text": "queued after", "queued": true}),
        ];
        write_journal(&dir, &events);
        let timeline_count = timeline(&dir)
            .iter()
            .filter(|e| {
                e.get("kind").and_then(Value::as_str) == Some("user") && !truthy(e.get("queued"))
            })
            .count() as i64;
        assert_eq!(asked_count(&dir), timeline_count);
        assert_eq!(asked_count(&dir), 1);
        // Missing and malformed journals count nothing they cannot read.
        assert_eq!(asked_count(&dir.join("missing")), 0);
        std::fs::write(
            dir.join("log").join("journal.jsonl"),
            "\nnot json\n{\"kind\":\"user\",\"text\":\"cut off\"}\n{\"kind\":\"unknown\"}\n{\"no_kind\":true}\n{\"kind\":\"user\",\"text\":\"first\"}\n{\"kind\":\"rewind\",\"users\":null}\n{\"text\":\"odd order\",\"kind\":\"user\"}\n{\"kind\":\"user\",\"text\":\"compact\"}",
        )
        .unwrap();
        assert_eq!(asked_count(&dir), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeline_trace_missing_terminal_is_unknown_without_fabricating_completion() {
        let dir = tempdir("trace-incomplete");
        let entries = timeline_events(
            vec![
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"result-only"}),
                json!({"kind":"tool_result", "tool":"bash", "call_id":"result-only", "exit_code":0}),
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"still-running"}),
            ],
            &mut LazyKnown::new(&dir),
            0,
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["tool_state"], "unknown");
        assert_eq!(entries[0]["result"]["exit_code"], 0);
        assert_eq!(entries[1]["tool_state"], "unknown");
        assert!(entries[1]["result"].is_null());
        for e in &entries {
            assert!(e.get("ended_at_ms").is_none());
            assert!(e.get("duration_ms").is_none());
        }
        let legacy = timeline_events(
            vec![
                json!({"kind":"tool_call", "tool":"bash", "args":"{}"}),
                json!({"kind":"tool_result", "tool":"bash", "exit_code":0}),
            ],
            &mut LazyKnown::new(&dir),
            0,
        );
        assert!(legacy[0].get("tool_state").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeline_tool_state_snapshots_preserve_unknown_and_explicit_terminal_states() {
        let dir = tempdir("trace-state-snapshots");
        let call =
            json!({"kind":"tool_call", "tool":"spawn_subagent", "args":"{}", "call_id":"child"});
        let result = json!({"kind":"tool_result", "tool":"spawn_subagent", "call_id":"child", "output":"success"});
        for events in [vec![call.clone()], vec![call.clone(), result.clone()]] {
            let entries = timeline_events(events, &mut LazyKnown::new(&dir), 0);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0]["tool_state"], "unknown");
            assert!(entries[0].get("ended_at_ms").is_none());
            assert!(entries[0].get("duration_ms").is_none());
        }
        for state in ["unknown", "success", "failed", "timed_out", "cancelled"] {
            let entries = timeline_events(
                vec![
                    call.clone(),
                    result.clone(),
                    json!({"kind":"trace_tool_end", "tool":"spawn_subagent", "call_id":"child", "tool_state":state, "ended_at_ms":20, "duration_ms":5}),
                ],
                &mut LazyKnown::new(&dir),
                0,
            );
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0]["tool_state"], state);
            assert_eq!(entries[0]["ended_at_ms"], 20);
            assert_eq!(entries[0]["duration_ms"], 5);
        }
        let legacy = timeline_events(
            vec![
                json!({"kind":"tool_call", "tool":"spawn_subagent", "args":"{}"}),
                json!({"kind":"tool_result", "tool":"spawn_subagent", "output":"success"}),
            ],
            &mut LazyKnown::new(&dir),
            0,
        );
        assert_eq!(legacy.len(), 1);
        assert!(legacy[0].get("tool_state").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeline_trace_collision_tools_do_not_act_as_control_events() {
        let dir = tempdir("trace-collisions");
        let mut events = vec![json!({"kind":"user", "text":"keep me"})];
        for name in [
            "rewind",
            "user",
            "assistant",
            "reasoning",
            "interrupt",
            "turn_end",
            "finish",
            "changes",
            "edit",
            "step",
            "refusal",
            "shared",
            "compaction",
            "compaction_failed",
        ] {
            events.push(json!({"kind":"tool_call", "tool":name, "args":"{}", "call_id":name}));
            events.push(json!({"kind":"trace_tool_end", "tool":name, "call_id":name, "tool_state":"failed", "ended_at_ms":1, "output":format!("unknown tool {name}")}));
        }
        events.push(json!({"kind":"user", "text":"remove me"}));
        events.push(json!({"kind":"rewind", "users":1}));
        let entries = timeline_events(events.clone(), &mut LazyKnown::new(&dir), 0);
        assert_eq!(entries.len(), 15);
        assert_eq!(entries[0]["text"], "keep me");
        for e in &entries[1..] {
            assert_eq!(e["tool_source"], true);
            assert_eq!(e["tool_state"], "failed");
            assert_eq!(
                e["output"],
                format!("unknown tool {}", e["kind"].as_str().unwrap())
            );
        }
        write_journal(&dir, &events);
        let html = export_html(&dir);
        assert!(html.contains("unknown tool rewind"));
        assert!(html.contains("unknown tool finish"));
        assert!(!html.contains("remove me"));
        let legacy = timeline_events(
            vec![json!({"kind":"tool_call", "tool":"finish", "args":"{\"summary\":\"old\"}"})],
            &mut LazyKnown::new(&dir),
            0,
        );
        assert_eq!(legacy[0]["summary"], "old");
        assert!(legacy[0].get("tool_source").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeline_trace_pairs_ids_and_legacy_without_changing_order() {
        let dir = tempdir("trace-mixed");
        let events = vec![
            json!({"kind":"user", "text":"go"}),
            json!({"kind":"tool_call", "tool":"bash", "args":"{\"command\":\"one\"}", "call_id":"one", "started_at_ms":10}),
            json!({"kind":"tool_call", "tool":"bash", "args":"{\"command\":\"two\"}", "call_id":"two", "started_at_ms":20}),
            json!({"kind":"tool_result", "tool":"bash", "call_id":"one", "exit_code":1}),
            json!({"kind":"tool_result", "tool":"bash", "call_id":"two", "exit_code":0}),
            json!({"kind":"assistant", "text":"done"}),
            json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"two", "tool_state":"success", "started_at_ms":20, "ended_at_ms":25, "duration_ms":5}),
            json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"one", "tool_state":"failed", "started_at_ms":10, "ended_at_ms":30, "duration_ms":20}),
            json!({"kind":"tool_call", "tool":"bash", "args":"{}"}),
            json!({"kind":"tool_result", "tool":"bash", "exit_code":7}),
            json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"three", "started_at_ms":40}),
            json!({"kind":"tool_result", "tool":"bash", "exit_code":99}),
            json!({"kind":"tool_result", "tool":"bash", "call_id":"three", "exit_code":3}),
            json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"three", "tool_state":"failed", "started_at_ms":40, "ended_at_ms":50, "duration_ms":10}),
            json!({"kind":"reasoning", "text":"thinking", "ts":2, "thought_id":"thought-1", "started_at_ms":51, "ended_at_ms":55, "thought_done":true}),
            json!({"kind":"reasoning", "text":"old"}),
        ];
        let entries = timeline_events(events, &mut LazyKnown::new(&dir), 0);
        assert_eq!(
            entries
                .iter()
                .map(|e| e["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "user",
                "bash",
                "bash",
                "assistant",
                "bash",
                "bash",
                "reasoning",
                "reasoning"
            ]
        );
        assert_eq!(
            entries[1],
            json!({"kind":"bash", "args":{"command":"one"}, "result":{"kind":"tool_result", "tool":"bash", "call_id":"one", "exit_code":1}, "call_id":"one", "tool_state":"failed", "started_at_ms":10, "ended_at_ms":30, "duration_ms":20})
        );
        assert_eq!(entries[2]["call_id"], "two");
        assert_eq!(entries[2]["result"]["exit_code"], 0);
        assert_eq!(entries[2]["tool_state"], "success");
        assert_eq!(
            entries[4],
            json!({"kind":"bash", "args":{}, "result":{"kind":"tool_result", "tool":"bash", "exit_code":7}})
        );
        assert_eq!(entries[5]["result"]["exit_code"], 3);
        assert_eq!(
            entries[6],
            json!({"kind":"reasoning", "text":"thinking", "ts":2, "thought_id":"thought-1", "started_at_ms":51, "ended_at_ms":55, "thought_done":true})
        );
        assert_eq!(
            entries[7],
            json!({"kind":"reasoning", "text":"old", "ts":null})
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeline_trace_handles_terminal_cancel_unknown_and_page_boundaries() {
        let dir = tempdir("trace-pages");
        let events = vec![
            json!({"kind":"user", "text":"one"}),
            json!({"kind":"tool_call", "tool":"mystery", "args":"{\"x\":1}", "call_id":"unknown", "started_at_ms":1}),
            json!({"kind":"turn_end", "status":"ok"}),
            json!({"kind":"trace_tool_end", "tool":"mystery", "call_id":"unknown", "tool_state":"failed", "started_at_ms":1, "ended_at_ms":2, "duration_ms":1}),
            json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"cancel", "started_at_ms":3}),
            json!({"kind":"interrupt"}),
            json!({"kind":"turn_end", "status":"cancelled"}),
            json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"cancel", "tool_state":"cancelled", "started_at_ms":3, "ended_at_ms":5, "duration_ms":2}),
            json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"page", "started_at_ms":6}),
            json!({"kind":"user", "text":"two"}),
            json!({"kind":"tool_result", "tool":"bash", "call_id":"page", "started_at_ms":6, "exit_code":0}),
            json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"page", "tool_state":"success", "started_at_ms":6, "ended_at_ms":10, "duration_ms":4}),
        ];
        let whole = timeline_events(events.clone(), &mut LazyKnown::new(&dir), 0);
        assert_eq!(
            whole
                .iter()
                .map(|e| e["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "user",
                "mystery",
                "turn_end",
                "bash",
                "interrupt",
                "turn_end",
                "bash",
                "user"
            ]
        );
        assert_eq!(
            whole[1],
            json!({"kind":"mystery", "args":{"x":1}, "result":null, "call_id":"unknown", "stopped":false, "tool_state":"failed", "started_at_ms":1, "ended_at_ms":2, "duration_ms":1})
        );
        assert_eq!(whole[3]["stopped"], true);
        assert_eq!(whole[3]["result"], Value::Null);
        assert_eq!(whole[3]["tool_state"], "cancelled");
        assert_eq!(whole[6]["result"]["exit_code"], 0);
        assert_eq!(whole[6]["tool_state"], "success");
        let older = timeline_events(events[..9].to_vec(), &mut LazyKnown::new(&dir), 0);
        assert_eq!(older.last().unwrap()["call_id"], "page");
        assert_eq!(older.last().unwrap()["result"], Value::Null);
        let newer = timeline_events(events[9..].to_vec(), &mut LazyKnown::new(&dir), 1);
        assert_eq!(newer.len(), 2);
        assert_eq!(
            newer[1],
            json!({"kind":"bash", "args":{}, "call_id":"page", "started_at_ms":6, "result":{"kind":"tool_result", "tool":"bash", "call_id":"page", "started_at_ms":6, "exit_code":0}, "tool_state":"success", "ended_at_ms":10, "duration_ms":4})
        );
        let end_only = timeline_events(
            vec![
                json!({"kind":"trace_tool_end", "tool":"custom", "call_id":"end-only", "tool_state":"cancelled", "started_at_ms":12, "ended_at_ms":13, "duration_ms":1}),
            ],
            &mut LazyKnown::new(&dir),
            2,
        );
        assert_eq!(
            end_only[0],
            json!({"kind":"custom", "args":{}, "result":null, "call_id":"end-only", "tool_state":"cancelled", "started_at_ms":12, "ended_at_ms":13, "duration_ms":1})
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeline_trace_does_not_cross_pair_new_and_old_or_distinct_ids() {
        let dir = tempdir("trace-no-mispair");
        let entries = timeline_events(
            vec![
                json!({"kind":"tool_call", "tool":"bash", "args":"{}"}),
                json!({"kind":"tool_result", "tool":"bash", "call_id":"other", "exit_code":1}),
                json!({"kind":"tool_result", "tool":"bash", "exit_code":2}),
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"a"}),
                json!({"kind":"tool_result", "tool":"bash", "call_id":"b", "exit_code":3}),
                json!({"kind":"tool_result", "tool":"bash", "call_id":"a", "exit_code":4}),
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":""}),
                json!({"kind":"tool_result", "tool":"bash", "exit_code":5}),
                json!({"kind":"interrupt"}),
            ],
            &mut LazyKnown::new(&dir),
            0,
        );
        assert_eq!(entries[0]["result"]["exit_code"], 2);
        assert!(entries[0].get("call_id").is_none());
        assert_eq!(entries[1]["call_id"], "other");
        assert_eq!(entries[2]["call_id"], "a");
        assert_eq!(entries[2]["result"]["exit_code"], 4);
        assert_eq!(entries[3]["call_id"], "b");
        assert_eq!(entries[3]["result"]["exit_code"], 3);
        assert_eq!(entries[4]["call_id"], "");
        assert_eq!(entries[4]["result"], Value::Null);
        assert_eq!(entries[4]["stopped"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeline_trace_fragments_preserve_order_and_active_pairing() {
        let dir = tempdir("trace-fragment-order");
        let events = vec![
            json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"active"}),
            json!({"kind":"trace_tool_end", "tool":"outside", "call_id":"outside", "tool_state":"success"}),
            json!({"kind":"trace_tool_end", "tool":"second", "call_id":"second", "tool_state":"failed"}),
            json!({"kind":"interrupt"}),
            json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"active", "tool_state":"cancelled"}),
        ];
        let entries = timeline_events(events, &mut LazyKnown::new(&dir), 0);
        assert_eq!(
            entries
                .iter()
                .map(|e| e["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["bash", "outside", "second", "interrupt"]
        );
        assert_eq!(entries[0]["stopped"], true);
        assert_eq!(entries[0]["tool_state"], "cancelled");
        let entries = timeline_events(
            vec![
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"one"}),
                json!({"kind":"trace_tool_end", "tool":"outside", "call_id":"outside", "tool_state":"failed"}),
                json!({"kind":"tool_result", "tool":"bash", "call_id":"one", "exit_code":0}),
                json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"one", "tool_state":"success"}),
            ],
            &mut LazyKnown::new(&dir),
            0,
        );
        assert_eq!(entries[0]["result"]["exit_code"], 0);
        assert_eq!(entries[0]["tool_state"], "success");
        assert!(entries[0].get("stopped").is_none());
        assert_eq!(entries[1]["call_id"], "outside");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeline_trace_rewind_removes_completed_call_even_if_end_is_late() {
        let dir = tempdir("trace-rewind");
        let entries = timeline_events(
            vec![
                json!({"kind":"user", "text":"one"}),
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"old"}),
                json!({"kind":"tool_result", "tool":"bash", "call_id":"old", "exit_code":0}),
                json!({"kind":"rewind", "users":0}),
                json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"old", "tool_state":"success"}),
                json!({"kind":"user", "text":"replacement"}),
                json!({"kind":"tool_call", "tool":"bash", "args":"{}", "call_id":"new"}),
                json!({"kind":"trace_tool_end", "tool":"bash", "call_id":"new", "tool_state":"failed"}),
            ],
            &mut LazyKnown::new(&dir),
            0,
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["text"], "replacement");
        assert_eq!(entries[1]["call_id"], "new");
        assert_eq!(entries[1]["tool_state"], "failed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeline_pairs_calls_and_results_and_rewinds() {
        let dir = tempdir("timeline");
        write_journal(
            &dir,
            &[
                json!({"kind": "user", "text": "<context>ctx</context>\n\nhello <there>", "images": 1, "ts": 1}),
                json!({"kind": "assistant", "text": "Let me check.", "ts": 2}),
                json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\": \"echo hi\"}"}),
                json!({"kind": "tool_result", "tool": "bash", "exit_code": 0, "output": "/nope"}),
                json!({"kind": "user", "text": "second", "queued": true}),
                json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\": \"sleep 10\"}"}),
                json!({"kind": "interrupt", "ts": 3}),
                json!({"kind": "assistant", "text": "The command was stopped."}),
                json!({"kind": "model_call", "model": "m", "input_tokens": 5}),
                json!({"kind": "turn_end", "status": "ok", "summary": "done"}),
            ],
        );
        let entries = timeline(&dir);
        let kinds: Vec<&str> = entries
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "user",
                "assistant",
                "bash",
                "user",
                "bash",
                "interrupt",
                "assistant",
                "step",
                "turn_end"
            ]
        );
        assert_eq!(entries[0]["text"], json!("hello <there>"));
        assert_eq!(entries[0]["images"], json!(1));
        assert_eq!(entries[2]["args"]["command"], json!("echo hi"));
        assert_eq!(entries[2]["result"]["exit_code"], json!(0));
        // The interrupted call is closed before the interrupt, marked stopped.
        assert_eq!(entries[4]["stopped"], json!(true));
        assert_eq!(entries[4]["result"], Value::Null);

        // A rewind to before the first (non-queued) user message takes everything back.
        write_journal(
            &dir,
            &[
                json!({"kind": "user", "text": "one"}),
                json!({"kind": "assistant", "text": "a"}),
                json!({"kind": "user", "text": "two"}),
                json!({"kind": "assistant", "text": "b"}),
                json!({"kind": "rewind", "users": 1}),
                json!({"kind": "user", "text": "two, again"}),
            ],
        );
        let entries = timeline(&dir);
        let texts: Vec<&str> = entries
            .iter()
            .map(|e| e["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["one", "a", "two, again"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_journal_cuts_are_restored_from_the_transcript() {
        // test_tui.py::test_replay_keeps_long_replies_and_pasted_context_tags (journal half)
        let dir = tempdir("old");
        let long_reply = "很长的回答。".repeat(400);
        let cut_args: String = json_dumps_py(&json!({"summary": long_reply}), true)
            .chars()
            .take(3000)
            .collect();
        write_journal(
            &dir,
            &[json!({"kind": "tool_call", "tool": "finish", "args": cut_args, "ts": 0})],
        );
        std::fs::write(
            dir.join("transcript.json"),
            serde_json::to_string(&json!({"items": [
                {"type": "function_call", "call_id": "c1", "name": "finish",
                 "arguments": serde_json::to_string(&json!({"summary": long_reply})).unwrap()}
            ]}))
            .unwrap(),
        )
        .unwrap();
        let restored = timeline(&dir)
            .into_iter()
            .find(|e| e["kind"] == json!("finish"))
            .unwrap();
        assert_eq!(restored["summary"], json!(long_reply));
        assert_eq!(restored["partial"], json!(false));

        std::fs::write(dir.join("transcript.json"), "{\"items\": []}").unwrap();
        let cut = timeline(&dir)
            .into_iter()
            .find(|e| e["kind"] == json!("finish"))
            .unwrap();
        assert_eq!(cut["partial"], json!(true));
        let summary = cut["summary"].as_str().unwrap();
        assert!(long_reply.starts_with(summary) && summary.chars().count() > 400);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn assistant_cut_at_exactly_4000_chars_is_restored() {
        let dir = tempdir("cut4000");
        let whole = "答".repeat(4000) + "尾巴";
        let cut: String = whole.chars().take(OLD_TEXT_CUT).collect();
        write_journal(
            &dir,
            &[
                json!({"kind": "assistant", "text": cut, "ts": 1}),
                json!({"kind": "assistant", "text": "x".repeat(3999), "ts": 2}),
                json!({"kind": "assistant", "text": "y".repeat(4001), "ts": 3}),
            ],
        );
        std::fs::write(
            dir.join("transcript.json"),
            serde_json::to_string(&json!({"items": [
                {"role": "assistant", "content": [{"type": "output_text", "text": whole}]}
            ]}))
            .unwrap(),
        )
        .unwrap();
        let entries = timeline(&dir);
        assert_eq!(entries[0]["text"], json!(whole));
        assert_eq!(entries[0]["partial"], json!(false));
        assert_eq!(entries[1]["partial"], json!(false));
        assert_eq!(entries[2]["partial"], json!(false));

        // No whole reply in the transcript: the cut reply stays, marked partial.
        std::fs::write(dir.join("transcript.json"), "{\"items\": []}").unwrap();
        let entries = timeline(&dir);
        assert_eq!(entries[0]["text"], json!(cut));
        assert_eq!(entries[0]["partial"], json!(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_calls_loads_only_for_old_format_cuts() {
        let dir = tempdir("lazyknown");
        // A transcript that could restore cuts, if it were ever read.
        std::fs::write(
            dir.join("transcript.json"),
            serde_json::to_string(&json!({"items": [
                {"role": "assistant",
                 "content": [{"type": "output_text", "text": "z".repeat(5000)}]},
                {"type": "function_call", "name": "bash",
                 "arguments": "{\"command\": \"echo hi\"}"}
            ]}))
            .unwrap(),
        )
        .unwrap();
        // Modern journal: no reply of exactly 4000 chars, args all parse
        // (including a non-object and an empty args), so the index is
        // never built.
        write_journal(
            &dir,
            &[
                json!({"kind": "assistant", "text": "z".repeat(3999)}),
                json!({"kind": "assistant", "text": "z".repeat(4001)}),
                json!({"kind": "tool_call", "tool": "bash",
                       "args": "{\"command\": \"echo hi\"}"}),
                json!({"kind": "tool_call", "tool": "bash", "args": ""}),
                json!({"kind": "tool_call", "tool": "bash", "args": "[1]"}),
            ],
        );
        reset_known_calls_count();
        let entries = timeline(&dir);
        assert_eq!(entries.len(), 5);
        assert_eq!(known_calls_count(), 0);

        // An old-format cut builds it exactly once, however many cuts follow.
        write_journal(
            &dir,
            &[
                json!({"kind": "assistant", "text": "z".repeat(4000)}),
                json!({"kind": "tool_call", "tool": "bash",
                       "args": "{\"command\": \"echo "}),
            ],
        );
        reset_known_calls_count();
        let entries = timeline(&dir);
        assert_eq!(entries[0]["text"], json!("z".repeat(5000)));
        assert_eq!(known_calls_count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeline_field_defaults_for_missing_and_odd_types() {
        // The defaults every entry kind takes when journal fields are
        // missing or of unexpected types; the transform must not drift.
        let dir = tempdir("defaults");
        let journal: Vec<Value> = serde_json::from_str(
            r#"[{"kind":"user"},
            {"kind":"user","text":null,"ts":"t","images":"2","queued":"yes"},
            {"kind":"user","text":42,"context_only":1},
            {"kind":"user","text":true},
            {"kind":"assistant"},
            {"kind":"assistant","text":null,"ts":1.5},
            {"kind":"reasoning","text":[1,"a"]},
            {"kind":"tool_call"},
            {"kind":"interrupt"},
            {"kind":"tool_call","tool":null,"args":5},
            {"kind":"tool_result","tool":null,"exit_code":0},
            {"kind":"tool_call","tool":"bash","args":{"command":"ls"}},
            {"kind":"tool_result","tool":"bash","exit_code":0},
            {"kind":"tool_call","tool":"finish","args":"{}"},
            {"kind":"tool_call","tool":"finish",
             "args":"{\"summary\": 42, \"_partial\": true}"},
            {"kind":"transcript_edit"},
            {"kind":"compaction"},
            {"kind":"compaction_failed","error":"x"},
            {"kind":"changes","files":0},
            {"kind":"changes","files":"f","commit":"c"},
            {"kind":"refusal"},
            {"kind":"turn_end"},
            {"kind":"turn_end","summary":null,"status":"ok"},
            {"kind":"model_call"},
            {"kind":"whatever","text":"dropped"},
            123,"str"]"#,
        )
        .unwrap();
        write_journal(&dir, &journal);
        let expected: Vec<Value> = serde_json::from_str(
            r#"[{"kind":"user","text":"","queued":false,"images":0,"ts":null},
            {"kind":"user","text":"None","queued":true,"images":2,"ts":"t"},
            {"kind":"shared","text":"42"},
            {"kind":"user","text":"True","queued":false,"images":0,"ts":null},
            {"kind":"assistant","text":"","partial":false,"ts":null},
            {"kind":"assistant","text":"None","partial":false,"ts":1.5},
            {"kind":"reasoning","text":"[1, 'a']","ts":null},
            {"kind":"None","args":{},"result":null,"stopped":true},
            {"kind":"interrupt","ts":null},
            {"kind":"None","args":{},"result":null},
            {"kind":"bash","args":{"_truncated":"{'command': 'ls'}"},
             "result":{"kind":"tool_result","tool":"bash","exit_code":0}},
            {"kind":"finish","summary":"","partial":false,"ts":null},
            {"kind":"finish","summary":"42","partial":true,"ts":null},
            {"kind":"edit","you":false,"before":null,"after":null,
             "tokens_before":null,"tokens_after_est":null,"images_before":null,
             "images_after":null,"viewed":null},
            {"kind":"compaction","tokens_before":null,
             "estimated_tokens_after":null,"error":null,"archive":null},
            {"kind":"compaction_failed","tokens_before":null,
             "estimated_tokens_after":null,"error":"x","archive":null},
            {"kind":"changes","files":[],"commit":null,"to":null},
            {"kind":"changes","files":"f","commit":"c","to":null},
            {"kind":"refusal","details":null},
            {"kind":"turn_end","status":null,"summary":"","ts":null},
            {"kind":"turn_end","status":"ok","summary":null,"ts":null},
            {"kind":"step","model":null,"input_tokens":null,
             "cached_tokens":null,"output_tokens":null}]"#,
        )
        .unwrap();
        assert_eq!(timeline(&dir), expected);

        // A rewind with a missing users count rewinds to the first message.
        write_journal(
            &dir,
            &[
                json!({"kind": "user", "text": "one"}),
                json!({"kind": "assistant", "text": "a"}),
                json!({"kind": "rewind"}),
            ],
        );
        assert!(timeline(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_text_keeps_a_pasted_context_tag() {
        assert_eq!(user_text("<context>x</context>\n\nhello"), "hello");
        assert_eq!(user_text("<context>never closed"), "");
        let pasted = "这啥\n{\"input\": \"<context>x</context>\\n\\n本机有个项目\"}";
        assert_eq!(user_text(pasted), pasted);
    }

    #[test]
    fn bash_output_strips_the_command_line() {
        let dir = tempdir("bashout");
        let out_file = dir.join("out.txt");
        std::fs::write(&out_file, "$ echo hi\nhi\nthere\n").unwrap();
        let entry = json!({"kind": "bash", "args": {"command": "echo hi"},
                           "result": {"output": out_file.to_string_lossy()}});
        assert_eq!(bash_output(&entry), "hi\nthere\n");
        std::fs::write(&out_file, "something else\nrest\n").unwrap();
        assert_eq!(bash_output(&entry), "rest\n");
        let missing = json!({"kind": "bash", "args": {"command": "x"}, "result": null});
        assert_eq!(bash_output(&missing), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn html_export_has_messages_commands_output_and_images() {
        // test_tui.py::test_html_export_has_messages_commands_output_and_images, with the
        // journal/session files written directly instead of through a live session.
        let dir = tempdir("html").join("sess1");
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(
            dir.join("session.json"),
            serde_json::to_string(
                &json!({"cwd": "/tmp/proj", "created": "2026-12-15T10:00:00",
                                          "title": "A <title>"}),
            )
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join(".state").join("meta.json"),
            serde_json::to_string(&json!({"model_calls": 2, "tool_calls": 1,
                "input_tokens": 1000, "cached_tokens": 250, "output_tokens": 50,
                "cost_usd": 0.5, "transcript_edits": 0}))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("config.json"),
            "{\"model\": \"m1\", \"reasoning_effort\": \"high\"}",
        )
        .unwrap();
        let out_file = dir.join("bash-out.txt");
        std::fs::write(&out_file, "$ echo from-the-command\nfrom-the-command\n").unwrap();
        store_image(&dir, PNG).unwrap();
        write_journal(
            &dir,
            &[
                json!({"kind": "user", "text": "what is <here>?", "images": 1}),
                json!({"kind": "assistant", "text": "Let me check."}),
                json!({"kind": "tool_call", "tool": "bash",
                       "args": "{\"command\": \"echo from-the-command\"}"}),
                json!({"kind": "tool_result", "tool": "bash", "exit_code": 0,
                       "duration_s": 0.5, "output": out_file.to_string_lossy()}),
                json!({"kind": "assistant", "text": "All **good**."}),
            ],
        );
        let page = export_html(&dir);
        assert!(page.starts_with("<!doctype html>"), "{}", &page[..200]);
        assert!(page.contains("what is &lt;here&gt;?"));
        assert!(page.contains("Let me check."));
        assert!(page.contains("<strong>good</strong>"));
        assert!(page.contains("echo from-the-command"));
        assert!(page.contains("<pre class=\"out\">from-the-command</pre>"));
        assert!(page.contains("data:image/png;base64,"));
        assert!(page.contains("Model calls"));
        assert!(page.contains("A &lt;title&gt;"));
        assert!(page.contains("25%"));
        assert!(page.contains("$0.50"));
        assert!(page.contains(&format!("Exported from Freehand {}", crate::agent::VERSION)));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn markdown_renders_the_commonmark_basics() {
        assert_eq!(md("All **good**."), "<p>All <strong>good</strong>.</p>\n");
        assert_eq!(md("# Title\n\npara *em* and `code <x>` and ~~gone~~"),
                   "<h1>Title</h1>\n<p>para <em>em</em> and <code>code &lt;x&gt;</code> and <del>gone</del></p>\n");
        assert_eq!(
            md("- a\n- b\n\n1. one\n2. two"),
            "<ul>\n<li>a</li>\n<li>b</li>\n</ul>\n<ol>\n<li>one</li>\n<li>two</li>\n</ol>\n"
        );
        assert_eq!(
            md("```rust\nfn main() {}\n```"),
            "<pre><code class=\"language-rust\">fn main() {}\n</code></pre>\n"
        );
        assert_eq!(
            md("> quoted\n> more"),
            "<blockquote>\n<p>quoted\nmore</p>\n</blockquote>\n"
        );
        assert_eq!(
            md("[link](https://example.com \"t\") and ![alt](img.png) and <https://auto.example>"),
            "<p><a href=\"https://example.com\" title=\"t\">link</a> and \
             <img src=\"img.png\" alt=\"alt\"> and \
             <a href=\"https://auto.example\">https://auto.example</a></p>\n"
        );
        assert_eq!(
            md("| a | b |\n|---|--:|\n| 1 | 2 |"),
            "<table>\n<thead>\n<tr>\n<th>a</th>\n<th style=\"text-align:right\">b</th>\n</tr>\n</thead>\n\
             <tbody>\n<tr>\n<td>1</td>\n<td style=\"text-align:right\">2</td>\n</tr>\n</tbody>\n</table>\n"
        );
        assert_eq!(
            md("---\n\n<div>raw</div> & <b>x</b>"),
            "<hr>\n<p>&lt;div&gt;raw&lt;/div&gt; &amp; &lt;b&gt;x&lt;/b&gt;</p>\n"
        );
        assert_eq!(md("a_b_c and a*b*c"), "<p>a_b_c and a<em>b</em>c</p>\n");
        assert_eq!(md("Setext\n==="), "<h1>Setext</h1>\n");
        assert_eq!(md(""), "");
        assert_eq!(
            md("line with  \nhard break"),
            "<p>line with<br>\nhard break</p>\n"
        );
        assert_eq!(
            md("- loose\n\n- items"),
            "<ul>\n<li>\n<p>loose</p>\n</li>\n<li>\n<p>items</p>\n</li>\n</ul>\n"
        );
        assert_eq!(
            md("[ref]: https://example.com\n\nsee [the ref][ref] and [ref]"),
            "<p>see <a href=\"https://example.com\">the ref</a> and \
             <a href=\"https://example.com\">ref</a></p>\n"
        );
        assert_eq!(
            md("***both*** and **strong *em***"),
            "<p><em><strong>both</strong></em> and <strong>strong <em>em</em></strong></p>\n"
        );
    }
}
