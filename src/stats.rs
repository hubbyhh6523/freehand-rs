//! Token use over a period: Freehand sessions, and for comparison Codex and Claude Code from
//! their local logs.
//!
//! Parity port of `src/freehand/stats.py` (microsoft/FreeHand main a5e3ebe). Codex:
//! `~/.codex/sessions/**/rollout-*.jsonl`, the last `token_count` event of each rollout
//! (cumulative usage; input includes cached). Claude Code: `~/.claude/projects/*/*.jsonl`,
//! assistant entries' `message.usage`, deduplicated by message ID and request ID (input excludes
//! cache reads and writes, which are added here). Costs are estimates at API prices from the
//! runtime's price table; models without a price are counted but not priced.
//!
//! Python's `dict[str, Totals]` (insertion-ordered) is [`By`], a Vec of pairs in first-seen
//! order, which is what `report`'s stable sort by input relies on for ties. The one session
//! dependency is `session.all_sessions()`, assumed to return `Vec<Map<String, Value>>` mirroring
//! the Python dicts (`id`, `updated`, `meta`, and `path` as a string). Where Python would raise
//! on a malformed log line (a non-object JSON value, a non-dict `payload`), this port skips the
//! entry instead of crashing the whole report; glob order, unspecified in Python, is sorted.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::agent;
use crate::session;

#[derive(Debug, Clone, Default)]
pub struct Totals {
    pub sessions: HashSet<String>,
    pub calls: i64,
    pub input: i64, // all input tokens, cached included
    pub cached: i64,
    pub written: i64,
    pub output: i64,
    pub cost: f64,
    pub unpriced: i64, // input tokens of models without a price
}

impl Totals {
    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        sid: &str,
        model: Option<&str>,
        calls: i64,
        inp: i64,
        cached: i64,
        written: i64,
        out: i64,
        cost: Option<f64>,
    ) {
        self.sessions.insert(sid.to_string());
        self.calls += calls;
        self.input += inp;
        self.cached += cached;
        self.written += written;
        self.output += out;
        let cost = cost.or_else(|| estimate(model, inp, cached, written, out));
        match cost {
            None => self.unpriced += inp,
            Some(cost) => self.cost += cost,
        }
    }
}

/// Python's `dict[str, Totals]`, in first-seen (insertion) order.
pub type By = Vec<(String, Totals)>;

fn entry(by: &mut By, key: String) -> &mut Totals {
    if let Some(index) = by.iter().position(|(k, _)| *k == key) {
        &mut by[index].1
    } else {
        by.push((key, Totals::default()));
        &mut by.last_mut().expect("just pushed").1
    }
}

pub fn estimate(model: Option<&str>, inp: i64, cached: i64, written: i64, out: i64) -> Option<f64> {
    let name = model.unwrap_or("");
    let rates = agent::pricing(name)
        .or_else(|| agent::pricing(&agent::base_model(Some(&Value::String(name.to_string())))))
        .or_else(|| {
            agent::cached_pricing(name)
                .filter(|pr| pr.as_object().is_some_and(|o| !o.is_empty()))
                .map(|pr| agent::rates_from_value(&pr))
        })?;
    let plain = (inp - cached - written).max(0);
    Some(
        plain as f64 * rates.input
            + cached as f64 * rates.cached_input
            + written as f64 * rates.cache_write.unwrap_or(rates.input)
            + out as f64 * rates.output,
    )
}

/// Python truthiness for a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `str(value)` in an f-string, where None stays "None".
fn py_str_always(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                if f == f.trunc() && f.abs() < 1e16 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            }
        }
        Some(other) => other.to_string(),
    }
}

/// `int(value or 0)`.
fn py_int_or_zero(v: Option<&Value>) -> i64 {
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
fn py_float_or_zero(v: Option<&Value>) -> f64 {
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

/// The JSON objects on each line of *path* (unparseable lines and unreadable files skipped,
/// decoding errors replaced, as `open(..., errors="replace")` does).
fn lines(path: &Path) -> Vec<Value> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v.is_object())
        .collect()
}

fn home_dir() -> PathBuf {
    // Path.home(): $HOME on Unix, %USERPROFILE% on Windows.
    for var in ["HOME", "USERPROFILE"] {
        if let Some(dir) = std::env::var_os(var) {
            if !dir.is_empty() {
                return PathBuf::from(dir);
            }
        }
    }
    PathBuf::new()
}

fn mtime(path: &Path) -> Option<f64> {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
}

pub fn freehand(since: f64, by: &mut By) {
    for s in session::all_sessions() {
        let updated = s.get("updated").and_then(Value::as_f64).unwrap_or(0.0);
        if updated < since {
            continue;
        }
        let empty = Map::new();
        let meta = s.get("meta").and_then(Value::as_object).unwrap_or(&empty);
        let model = s
            .get("path")
            .and_then(Value::as_str)
            .and_then(|path| std::fs::read_to_string(Path::new(path).join("config.json")).ok())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|config| config.get("model").cloned());
        // cost_known defaults to True; a known cost (even zero) is not re-estimated
        let cost_known = match meta.get("cost_known") {
            None => true,
            value => truthy(value),
        };
        let cost = if cost_known {
            Some(py_float_or_zero(meta.get("cost_usd")))
        } else {
            None
        };
        let key = format!("Freehand|{}", py_str_always(model.as_ref()));
        let model_name = if truthy(model.as_ref()) {
            Some(py_str_always(model.as_ref()))
        } else {
            None
        };
        entry(by, key).add(
            &py_str_always(s.get("id")),
            model_name.as_deref(),
            py_int_or_zero(meta.get("model_calls")),
            py_int_or_zero(meta.get("input_tokens")),
            py_int_or_zero(meta.get("cached_tokens")),
            py_int_or_zero(meta.get("cache_write_tokens")),
            py_int_or_zero(meta.get("output_tokens")),
            cost,
        );
    }
}

pub fn codex(since: f64, by: &mut By, root: Option<&Path>) {
    let root = root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home_dir().join(".codex").join("sessions"));
    if !root.is_dir() {
        return;
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    collect_rollouts(&root, &mut paths);
    paths.sort();
    for path in paths {
        if mtime(&path).is_some_and(|t| t < since) {
            continue;
        }
        let mut model: Option<Value> = None;
        let mut total: Option<Value> = None;
        let mut calls: i64 = 0;
        for ev in lines(&path) {
            let payload = ev.get("payload").filter(|p| p.is_object());
            let payload_get = |key: &str| payload.and_then(|p| p.get(key));
            if ev.get("type").and_then(Value::as_str) == Some("turn_context")
                && truthy(payload_get("model"))
            {
                model = payload_get("model").cloned();
            } else if ev.get("type").and_then(Value::as_str) == Some("event_msg")
                && payload_get("type").and_then(Value::as_str) == Some("token_count")
                && truthy(payload_get("info"))
            {
                calls += 1;
                if let Some(usage) = payload_get("info")
                    .and_then(|info| info.get("total_token_usage"))
                    .filter(|usage| truthy(Some(usage)))
                {
                    total = Some(usage.clone());
                }
            }
        }
        if let Some(total) = total.filter(|t| truthy(Some(t))) {
            let key = format!("Codex|{}", py_str_always(model.as_ref()));
            let model_name = if truthy(model.as_ref()) {
                Some(py_str_always(model.as_ref()))
            } else {
                None
            };
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            entry(by, key).add(
                &stem,
                model_name.as_deref(),
                calls,
                py_int_or_zero(total.get("input_tokens")),
                py_int_or_zero(total.get("cached_input_tokens")),
                py_int_or_zero(total.get("cache_write_input_tokens")),
                py_int_or_zero(total.get("output_tokens")),
                None,
            );
        }
    }
}

/// `root.glob("**/rollout-*.jsonl")`: every rollout log below *dir*, at any depth.
fn collect_rollouts(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rollouts(&path, out);
        } else if path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.starts_with("rollout-") && name.ends_with(".jsonl")
        }) {
            out.push(path);
        }
    }
}

pub fn claude_code(since: f64, by: &mut By, root: Option<&Path>) {
    let root = root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home_dir().join(".claude").join("projects"));
    if !root.is_dir() {
        return;
    }
    // root.glob("*/*.jsonl")
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Ok(projects) = std::fs::read_dir(&root) {
        for project in projects.flatten() {
            let project = project.path();
            if !project.is_dir() {
                continue;
            }
            if let Ok(files) = std::fs::read_dir(&project) {
                for file in files.flatten() {
                    let path = file.path();
                    if path.extension().is_some_and(|ext| ext == "jsonl") && path.is_file() {
                        paths.push(path);
                    }
                }
            }
        }
    }
    paths.sort();
    for path in paths {
        if mtime(&path).is_some_and(|t| t < since) {
            continue;
        }
        let mut seen: HashSet<String> = HashSet::new();
        for ev in lines(&path) {
            let msg = ev.get("message").filter(|m| m.is_object());
            let usage = msg.and_then(|m| m.get("usage"));
            if ev.get("type").and_then(Value::as_str) != Some("assistant") || !truthy(usage) {
                continue;
            }
            let usage = usage.expect("truthy usage");
            let key = format!(
                "{}\u{0}{}",
                serde_json::to_string(
                    &msg.and_then(|m| m.get("id"))
                        .cloned()
                        .unwrap_or(Value::Null)
                )
                .unwrap_or_default(),
                serde_json::to_string(&ev.get("requestId").cloned().unwrap_or(Value::Null))
                    .unwrap_or_default()
            );
            if !seen.insert(key) {
                continue;
            }
            let read = py_int_or_zero(usage.get("cache_read_input_tokens"));
            let written = py_int_or_zero(usage.get("cache_creation_input_tokens"));
            let model = msg.and_then(|m| m.get("model")).cloned();
            let group = format!("Claude Code|{}", py_str_always(model.as_ref()));
            let model_name = if truthy(model.as_ref()) {
                Some(py_str_always(model.as_ref()))
            } else {
                None
            };
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            entry(by, group).add(
                &stem,
                model_name.as_deref(),
                1,
                py_int_or_zero(usage.get("input_tokens")) + read + written,
                read,
                written,
                py_int_or_zero(usage.get("output_tokens")),
                None,
            );
        }
    }
}

pub fn collect(days: f64) -> By {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let since = now - days * 86400.0;
    let mut by: By = Vec::new();
    freehand(since, &mut by);
    codex(since, &mut by, None);
    claude_code(since, &mut by, None);
    by
}

/// Python `f"${value:,.2f}"`: thousands separators, two decimals, round half even (Rust's
/// fixed-precision formatting rounds the same way on the exact binary value).
fn dollars(value: f64) -> String {
    let text = format!("{value:.2}");
    let (sign, text) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text.as_str()),
    };
    let (whole, fraction) = text.split_once('.').unwrap_or((text, "00"));
    let mut grouped = String::new();
    for (i, ch) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("${sign}{grouped}.{fraction}")
}

pub fn report(by: &By, by_model: bool) -> Vec<String> {
    let mut groups: By = Vec::new();
    for (key, t) in by {
        let (tool, model) = key.split_once('|').unwrap_or((key.as_str(), ""));
        let name = if by_model {
            format!("{tool} · {model}")
        } else {
            tool.to_string()
        };
        let g = entry(&mut groups, name);
        g.sessions.extend(t.sessions.iter().cloned());
        g.calls += t.calls;
        g.input += t.input;
        g.cached += t.cached;
        g.written += t.written;
        g.output += t.output;
        g.cost += t.cost;
        g.unpriced += t.unpriced;
    }
    let width = groups
        .iter()
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or(0)
        .max(8);
    let mut rows = vec![format!(
        "{:<width$}  sessions   calls     input  cached    output  est. cost at API prices",
        ""
    )];
    // sorted(groups.items(), key=lambda kv: -kv[1].input): stable, ties keep first-seen order
    let mut sorted: Vec<&(String, Totals)> = groups.iter().collect();
    sorted.sort_by_key(|(_, t)| std::cmp::Reverse(t.input));
    for (name, g) in sorted {
        let cached = if g.input != 0 {
            format!("{:.0}%", 100.0 * g.cached as f64 / g.input as f64)
        } else {
            "-".to_string()
        };
        let cost = dollars(g.cost) + if g.unpriced != 0 { " + unpriced" } else { "" };
        rows.push(format!(
            "{name:<width$}  {:>8}  {:>6}  {:>7.2}M  {cached:>6}  {:>7.3}M  {cost}",
            g.sessions.len(),
            g.calls,
            g.input as f64 / 1e6,
            g.output as f64 / 1e6
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "freehand-stats-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct HomeGuard(Option<std::ffi::OsString>);

    impl HomeGuard {
        fn set(dir: &Path) -> Self {
            let old = std::env::var_os("FREEHAND_HOME");
            std::env::set_var("FREEHAND_HOME", dir);
            HomeGuard(old)
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var("FREEHAND_HOME", value),
                None => std::env::remove_var("FREEHAND_HOME"),
            }
        }
    }

    #[test]
    fn estimate_prices_known_gateway_and_cached_models() {
        let _serial = crate::session::test_env_lock();
        let tmp = temp_dir("estimate");
        let _home = HomeGuard::set(&tmp);
        // a synced catalog model (test_hardening.py): 1M in + 1M out at $2/$8 per million
        std::fs::write(
            tmp.join("models.json"),
            r#"{"models": {"acme-coder-9": {"pricing": {"input": 0.000002, "cached_input": 0.0, "output": 0.000008}}}}"#,
        )
        .unwrap();
        let cost = estimate(Some("acme-coder-9"), 1_000_000, 0, 0, 1_000_000).unwrap();
        assert!((cost - 10.0).abs() < 1e-9, "{cost}");
        // gateway-prefixed built-in model also resolves via base_model
        let cost = estimate(Some("gw-gpt-6-astra"), 1_000_000, 0, 0, 0).unwrap();
        assert!((cost - 10.0).abs() < 1e-9, "{cost}");
        // cached and written tokens are not charged at the plain input rate
        let cost = estimate(Some("gpt-6-astra"), 1_000_000, 400_000, 100_000, 0).unwrap();
        let want = 500_000.0 * 10e-6 + 400_000.0 * 1e-6 + 100_000.0 * 12.50e-6;
        assert!((cost - want).abs() < 1e-9, "{cost} vs {want}");
        assert_eq!(estimate(Some("no-such-model"), 100, 0, 0, 0), None);
        assert_eq!(estimate(None, 100, 0, 0, 0), None);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn totals_count_unpriced_input_and_known_cost() {
        let _serial = crate::session::test_env_lock();
        let tmp = temp_dir("totals");
        let _home = HomeGuard::set(&tmp);
        let mut t = Totals::default();
        t.add("s1", Some("no-such-model"), 2, 1000, 100, 0, 50, None);
        assert_eq!(t.unpriced, 1000);
        assert_eq!(t.cost, 0.0);
        // a known cost of zero is taken as known, not estimated or counted unpriced
        t.add("s1", Some("gpt-6-astra"), 1, 1000, 0, 0, 0, Some(0.0));
        assert_eq!(t.unpriced, 1000);
        assert_eq!(t.sessions.len(), 1);
        assert_eq!((t.calls, t.input, t.cached, t.output), (3, 2000, 100, 50));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn codex_reads_the_last_token_count_of_each_rollout() {
        let _serial = crate::session::test_env_lock();
        let tmp = temp_dir("codex");
        let _home = HomeGuard::set(&tmp);
        let day = tmp.join("2026").join("12").join("15");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("rollout-2026-12-15-abc.jsonl"),
            concat!(
                "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-6-astra\"}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":100,\"cached_input_tokens\":10,\"output_tokens\":5}}}}\n",
                "not json\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":1000000,\"cached_input_tokens\":250000,\"cache_write_input_tokens\":0,\"output_tokens\":10000}}}}\n",
            ),
        )
        .unwrap();
        std::fs::write(day.join("other.jsonl"), "{}\n").unwrap();
        let mut by: By = Vec::new();
        codex(0.0, &mut by, Some(&tmp));
        assert_eq!(by.len(), 1);
        let (key, t) = &by[0];
        assert_eq!(key, "Codex|gpt-6-astra");
        assert_eq!(t.sessions.len(), 1);
        assert!(t.sessions.contains("rollout-2026-12-15-abc"));
        assert_eq!(
            (t.calls, t.input, t.cached, t.output),
            (2, 1_000_000, 250_000, 10_000)
        );
        // (750k plain * $10 + 250k cached * $1 + 10k out * $50) / 1M
        assert!((t.cost - 8.25).abs() < 1e-9, "{}", t.cost);
        // nothing since far in the future; a missing root is not an error
        let mut by: By = Vec::new();
        codex(f64::MAX, &mut by, Some(&tmp));
        codex(0.0, &mut by, Some(&tmp.join("missing")));
        assert!(by.is_empty());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn claude_code_deduplicates_by_message_and_request() {
        let _serial = crate::session::test_env_lock();
        let tmp = temp_dir("claude");
        let _home = HomeGuard::set(&tmp);
        let project = tmp.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let entry = |id: &str, req: &str| {
            format!(
                "{{\"type\":\"assistant\",\"requestId\":\"{req}\",\"message\":{{\"id\":\"{id}\",\"model\":\"claude-sonnet-4-6\",\"usage\":{{\"input_tokens\":100,\"cache_read_input_tokens\":900,\"cache_creation_input_tokens\":50,\"output_tokens\":20}}}}}}\n"
            )
        };
        std::fs::write(
            project.join("session1.jsonl"),
            format!(
                "{}{}{}{}",
                entry("msg1", "req1"),
                entry("msg1", "req1"), // the same call logged twice
                entry("msg2", "req2"),
                "{\"type\":\"user\",\"message\":{\"usage\":{\"input_tokens\":999}}}\n"
            ),
        )
        .unwrap();
        let mut by: By = Vec::new();
        claude_code(0.0, &mut by, Some(&tmp));
        assert_eq!(by.len(), 1);
        let (key, t) = &by[0];
        assert_eq!(key, "Claude Code|claude-sonnet-4-6");
        // input excludes cache reads/writes in the log; they are added back here
        assert_eq!(
            (t.calls, t.input, t.cached, t.written, t.output),
            (2, 2100, 1800, 100, 40)
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn report_groups_sorts_and_formats_like_python() {
        let mut by: By = Vec::new();
        entry(&mut by, "Freehand|gpt-6-astra".into()).add(
            "s1",
            Some("gpt-6-astra"),
            3,
            2_500_000,
            1_250_000,
            0,
            123_456,
            Some(1234.567),
        );
        entry(&mut by, "Codex|gpt-6-astra".into()).add(
            "r1",
            Some("gpt-6-astra"),
            1,
            500_000,
            0,
            0,
            1_000,
            Some(5.0),
        );
        entry(&mut by, "Claude Code|mystery".into()).add(
            "c1",
            Some("mystery"),
            1,
            10,
            0,
            0,
            0,
            None,
        );
        let rows = report(&by, false);
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows[0],
            "             sessions   calls     input  cached    output  est. cost at API prices"
        );
        assert_eq!(
            rows[1],
            "Freehand            1       3     2.50M     50%    0.123M  $1,234.57"
        );
        assert_eq!(
            rows[2],
            "Codex               1       1     0.50M      0%    0.001M  $5.00"
        );
        assert_eq!(
            rows[3],
            "Claude Code         1       1     0.00M      0%    0.000M  $0.00 + unpriced"
        );
        let by_model = report(&by, true);
        assert!(
            by_model[1].starts_with("Freehand · gpt-6-astra"),
            "{}",
            by_model[1]
        );
        // no input at all: the cached share is "-"
        let mut empty: By = Vec::new();
        entry(&mut empty, "Freehand|None".into()).add("s", None, 0, 0, 0, 0, 0, Some(0.0));
        let rows = report(&empty, false);
        assert_eq!(
            rows[1],
            "Freehand         1       0     0.00M       -    0.000M  $0.00"
        );
        assert_eq!(dollars(0.125), "$0.12"); // f"{0.125:,.2f}" rounds half even
        assert_eq!(dollars(1234567.891), "$1,234,567.89");
    }
}
