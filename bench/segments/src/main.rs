//! Segment timing for the session-restore path, replicating the data
//! volumes and serde_json operations of export::journal / known_calls /
//! timeline, control::history, agent::load_state + pair_calls, and the
//! server's response serialization. Approximation: entry construction is
//! simplified to the same shapes/sizes; parsing, cloning, file reads and
//! serialization are the real operations on the real fixture.
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn bench<F: FnMut() -> usize>(name: &str, runs: usize, mut f: F) {
    let mut times = Vec::new();
    let mut size = 0;
    for _ in 0..runs {
        let t = Instant::now();
        size = f();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!("{name}\t{:.1}\t{}", median(times), size);
}

fn py_splitlines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') { chars.next(); }
                lines.push(std::mem::take(&mut current));
            }
            '\n' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}'
            | '\u{2028}' | '\u{2029}' => lines.push(std::mem::take(&mut current)),
            c => current.push(c),
        }
    }
    if !current.is_empty() { lines.push(current); }
    lines
}

fn journal(d: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(d.join("log/journal.jsonl")).unwrap();
    py_splitlines(&text)
        .iter()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .collect()
}

fn known_calls(d: &Path) -> Map<String, Value> {
    let mut out = Map::new();
    let text = std::fs::read_to_string(d.join("transcript.json")).unwrap();
    let data: Value = serde_json::from_str(&text).unwrap();
    let items = data.get("items").and_then(Value::as_array).unwrap();
    for it in items {
        if let Some(Value::String(arguments)) = it.get("arguments") {
            if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(arguments) {
                let key: String = serde_json::to_string(&Value::Object(parsed.clone()))
                    .unwrap()
                    .chars()
                    .take(3000)
                    .collect();
                out.insert(key, Value::Object(parsed));
            }
        }
    }
    out
}

fn clip(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let head: String = chars[..limit / 2].iter().collect();
    let tail: String = chars[chars.len() - limit / 2..].iter().collect();
    format!("{head}\n… {} characters …\n{tail}", chars.len() - limit)
}

fn history_like(d: &Path) -> Vec<Value> {
    // history(): journal() once for pictures, timeline() = known_calls +
    // journal() again + transform, then per-entry transform with
    // bash_output() reading each output file.
    let _pictures_pass = journal(d);
    let _known = known_calls(d);
    let events = journal(d);
    let mut out: Vec<Value> = Vec::new();
    let mut pending: Option<Map<String, Value>> = None;
    for ev in &events {
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "user" => out.push(json!({"type":"user","text":ev.get("text").cloned().unwrap_or(Value::Null),
                "queued":false,"images":0,"at":ev.get("ts").cloned().unwrap_or(Value::Null),"pictures":[]})),
            "assistant" => out.push(json!({"type":"assistant","text":ev.get("text").cloned().unwrap_or(Value::Null),
                "at":ev.get("ts").cloned().unwrap_or(Value::Null)})),
            "reasoning" => out.push(json!({"type":"thought","text":ev.get("text").cloned().unwrap_or(Value::Null),
                "at":ev.get("ts").cloned().unwrap_or(Value::Null)})),
            "turn_end" => out.push(json!({"type":"turn_end","status":ev.get("status").cloned().unwrap_or(Value::Null),
                "summary":"","at":ev.get("ts").cloned().unwrap_or(Value::Null)})),
            "tool_call" => {
                let args: Value = serde_json::from_str(
                    ev.get("args").and_then(Value::as_str).unwrap_or("{}"),
                )
                .unwrap_or(json!({}));
                let mut p = Map::new();
                p.insert("type".into(), json!("tool"));
                p.insert("name".into(), json!("bash"));
                p.insert("args".into(), args);
                pending = Some(p);
            }
            "tool_result" => {
                if let Some(mut p) = pending.take() {
                    let _entry_clone = ev.clone();
                    let path = ev.get("output").and_then(Value::as_str).unwrap_or_default();
                    let bytes = std::fs::read(path).unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    let body = text.split_once('\n').map(|(_, r)| r).unwrap_or(&text);
                    p.insert("output".into(), json!(clip(body.trim_end_matches('\n'), 20000)));
                    p.insert("done".into(), json!(true));
                    p.insert("ok".into(), json!(true));
                    p.insert("status".into(), json!("0.5s"));
                    out.push(Value::Object(p));
                }
            }
            _ => {}
        }
    }
    out
}

fn main() {
    let d = PathBuf::from(std::env::args().nth(1).expect("session dir"));
    let runs = 5;
    bench("read_journal_file", runs, || {
        std::fs::read(d.join("log/journal.jsonl")).unwrap().len()
    });
    bench("parse_journal_once", runs, || journal(&d).len());
    bench("known_calls_transcript", runs, || known_calls(&d).len());
    bench("read_transcript_file", runs, || {
        std::fs::read(d.join("transcript.json")).unwrap().len()
    });
    bench("parse_transcript_only", runs, || {
        let raw = std::fs::read(d.join("transcript.json")).unwrap();
        let v: Value = serde_json::from_slice(&raw).unwrap();
        v.get("items").and_then(Value::as_array).unwrap().len()
    });
    bench("sha256_transcript", runs, || {
        let raw = std::fs::read(d.join("transcript.json")).unwrap();
        let mut h = Sha256::new();
        h.update(&raw);
        h.finalize().len()
    });
    bench("read_all_output_files", runs, || {
        let mut total = 0;
        for e in std::fs::read_dir(d.join("log/outputs")).unwrap().flatten() {
            total += std::fs::read(e.path()).unwrap().len();
        }
        total
    });
    bench("history_like_full", runs, || history_like(&d).len());
    bench("serialize_history_response", runs, || {
        let hist = history_like(&d);
        serde_json::to_string(&json!({"state": {}, "history": hist}))
            .unwrap()
            .len()
    });
    bench("pair_calls_clone_scan", runs, || {
        let raw = std::fs::read(d.join("transcript.json")).unwrap();
        let v: Value = serde_json::from_slice(&raw).unwrap();
        let items = v.get("items").and_then(Value::as_array).unwrap();
        let have: std::collections::HashSet<Value> = items
            .iter()
            .filter(|it| it.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .filter_map(|it| it.get("call_id").cloned())
            .collect();
        let out: Vec<Value> = items.iter().cloned().collect();
        out.len() + have.len()
    });
    bench("raw_read_all_session_bytes", runs, || {
        let mut total = std::fs::read(d.join("log/journal.jsonl")).unwrap().len();
        total += std::fs::read(d.join("transcript.json")).unwrap().len();
        for e in std::fs::read_dir(d.join("log/outputs")).unwrap().flatten() {
            total += std::fs::read(e.path()).unwrap().len();
        }
        total
    });
}
