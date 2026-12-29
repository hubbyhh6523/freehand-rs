//! Pure validation rules for endpoints and advanced/connection configuration.
//!
//! Extracted from `workbench.rs` so `connections` and `workbench` share the same
//! validation contract without `connections` depending back on `workbench`.
//! Functions here inspect borrowed JSON values and return `repo_ops::Result`;
//! they do not perform I/O, mutate global state, or depend on entry points.

use serde_json::{Map, Value};

use crate::repo_ops::{require, Result, WorkbenchError};

pub const COPILOT: &str = "copilot";
pub const RESPONSES: &str = "openai-responses";
pub const ANTHROPIC: &str = "anthropic";
pub const CHAT: &str = "openai-chat";

const BUDGET_KEYS: [&str; 3] = ["threshold_tokens", "reserve_tokens", "keep_recent_tokens"];
const MAX_SAFE_INTEGER: u64 = (1u64 << 53) - 1;
const JUDGE_DEFAULT_NO: f64 = 0.2;
const JUDGE_DEFAULT_YES: f64 = 0.8;
const JUDGE_MAX_TIMEOUT_MS: i64 = 60000;

fn budgets(obj: &Map<String, Value>) -> std::result::Result<(), String> {
    for key in BUDGET_KEYS {
        let Some(n) = obj.get(key) else { continue };
        if key == "threshold_tokens" && n.is_null() {
            continue;
        }
        // Python `type(n) is int`: bool is excluded (serde keeps bool distinct from number),
        // and floats such as 1.0 are excluded because they are not i64/u64.
        let in_range = match n.as_u64() {
            Some(v) => v <= MAX_SAFE_INTEGER && (key != "threshold_tokens" || v >= 1),
            None => false,
        };
        if !in_range {
            let label = if key == "threshold_tokens" {
                "positive"
            } else {
                "non-negative"
            };
            return Err(format!("compaction.{key} must be a {label} safe integer"));
        }
    }
    Ok(())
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

pub(crate) fn validate_compaction(
    value: Option<&Value>,
) -> std::result::Result<Map<String, Value>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Map::new());
    };
    let Some(obj) = value.as_object() else {
        return Err("compaction must be a JSON object".into());
    };
    let allowed = ["enabled", "model_overrides"];
    if obj
        .keys()
        .any(|k| !allowed.contains(&k.as_str()) && !BUDGET_KEYS.contains(&k.as_str()))
    {
        return Err("unknown compaction setting".into());
    }
    if let Some(enabled) = obj.get("enabled") {
        if !enabled.is_boolean() {
            return Err("compaction.enabled must be true or false".into());
        }
    }
    budgets(obj)?;
    if let Some(overrides) = obj.get("model_overrides") {
        let Some(overrides) = overrides.as_object() else {
            return Err("compaction.model_overrides must be an object".into());
        };
        for (key, entry) in overrides {
            // JSON object keys are always strings, so Python's isinstance(key, str) is given.
            let Some(entry) = entry.as_object().filter(|_| key.contains('/')) else {
                return Err(
                    "compaction.model_overrides uses provider/model keys and object values".into(),
                );
            };
            if entry.keys().any(|k| !BUDGET_KEYS.contains(&k.as_str())) {
                return Err("model compaction overrides only accept token budgets".into());
            }
            budgets(entry)?;
        }
    }
    Ok(obj.clone())
}

pub(crate) fn validate_judge(
    value: Option<&Value>,
) -> std::result::Result<Map<String, Value>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Map::new());
    };
    let Some(obj) = value.as_object() else {
        return Err("judge must be a JSON object".into());
    };
    if let Some(key) = obj
        .keys()
        .find(|k| !matches!(k.as_str(), "modes" | "thresholds" | "backend"))
    {
        return Err(format!("unknown judge setting {key}"));
    }
    if let Some(modes) = obj.get("modes") {
        let Some(modes) = modes.as_object() else {
            return Err("judge.modes must be a JSON object".into());
        };
        for (decision, mode) in modes {
            if decision.is_empty()
                || decision.len() > 100
                || decision
                    .chars()
                    .any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
            {
                return Err(format!(
                    "judge.modes has an invalid decision name {decision}"
                ));
            }
            if mode
                .as_str()
                .is_none_or(|mode| !matches!(mode, "off" | "shadow" | "active"))
            {
                return Err(format!(
                    "judge.modes.{decision} must be off, shadow or active"
                ));
            }
        }
    }
    if let Some(thresholds) = obj.get("thresholds") {
        let Some(thresholds) = thresholds.as_object() else {
            return Err("judge.thresholds must be a JSON object".into());
        };
        if let Some(key) = thresholds
            .keys()
            .find(|k| !matches!(k.as_str(), "no" | "yes"))
        {
            return Err(format!("unknown judge threshold {key}"));
        }
        let mut parsed: Option<(f64, f64)> = None;
        for name in ["no", "yes"] {
            let Some(v) = thresholds.get(name) else {
                continue;
            };
            // serde_json keeps JSON booleans distinct from numbers; only numbers pass.
            let Some(n) = v.as_f64().filter(|n| n.is_finite()) else {
                return Err(format!("judge.thresholds.{name} must be a number"));
            };
            if !(0.0..=1.0).contains(&n) {
                return Err(format!("judge.thresholds.{name} must be between 0 and 1"));
            }
            let (no, yes) = parsed.unwrap_or((JUDGE_DEFAULT_NO, JUDGE_DEFAULT_YES));
            if name == "no" {
                parsed = Some((n, yes));
            } else {
                parsed = Some((no, n));
            }
        }
        if let Some((no, yes)) = parsed {
            if no >= yes {
                return Err("judge.thresholds.no must be less than judge.thresholds.yes".into());
            }
        }
    }
    if let Some(backend) = obj.get("backend") {
        validate_judge_backend(backend)?;
    }
    Ok(obj.clone())
}

pub(crate) fn validate_judge_backend(value: &Value) -> std::result::Result<(), String> {
    let Some(obj) = value.as_object() else {
        return Err("judge.backend must be a JSON object".into());
    };
    if let Some(key) = obj.keys().find(|k| {
        !matches!(
            k.as_str(),
            "type" | "model" | "base_url" | "api_key_env" | "timeout_ms"
        )
    }) {
        return Err(format!("unknown judge backend setting {key}"));
    }
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return Err("judge.backend.type must be rules, llm or jev".into());
    };
    if !matches!(kind, "rules" | "llm" | "jev") {
        return Err("judge.backend.type must be rules, llm or jev".into());
    }
    for key in ["model", "base_url", "api_key_env"] {
        let Some(v) = obj.get(key) else { continue };
        let optional_null = key == "api_key_env" && v.is_null();
        if !optional_null && !v.as_str().is_some_and(|s| !s.trim().is_empty()) {
            return Err(format!(
                "judge.backend.{key} must be a non-empty string{}",
                if key == "api_key_env" { " or null" } else { "" }
            ));
        }
    }
    if let Some(timeout) = obj.get("timeout_ms") {
        let Some(ms) = timeout.as_i64() else {
            return Err("judge.backend.timeout_ms must be an integer".into());
        };
        if !(1..=JUDGE_MAX_TIMEOUT_MS).contains(&ms) {
            return Err(format!(
                "judge.backend.timeout_ms must be between 1 and {JUDGE_MAX_TIMEOUT_MS}"
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_memory(
    value: Option<&Value>,
) -> std::result::Result<Map<String, Value>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Map::new());
    };
    let Some(obj) = value.as_object() else {
        return Err("memory must be a JSON object".into());
    };
    if let Some(key) = obj.keys().find(|k| {
        !matches!(
            k.as_str(),
            "path" | "max_candidates" | "max_injected" | "retire_after"
        )
    }) {
        return Err(format!("unknown memory setting {key}"));
    }
    if let Some(path) = obj.get("path") {
        if !path.as_str().is_some_and(|s| !s.trim().is_empty()) {
            return Err("memory.path must be a non-empty string".into());
        }
    }
    for (key, min, max) in [
        ("max_candidates", 1i64, 50i64),
        ("max_injected", 1, 20),
        ("retire_after", 0, 10_000),
    ] {
        if let Some(v) = obj.get(key) {
            let Some(n) = v.as_i64() else {
                return Err(format!("memory.{key} must be an integer"));
            };
            if !(min..=max).contains(&n) {
                return Err(format!("memory.{key} must be between {min} and {max}"));
            }
        }
    }
    Ok(obj.clone())
}

/// workbench.endpoint: an http(s) URL without credentials, query or fragment; plain HTTP only on
/// loopback. Returns the address without trailing slashes.
pub(crate) fn endpoint(value: &Value) -> Result<String> {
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
pub(crate) fn validate_advanced(values: &Map<String, Value>) -> Result<()> {
    for (key, value) in values {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "compaction" => {
                validate_compaction(Some(value)).map_err(WorkbenchError::new)?;
            }
            "judge" => {
                validate_judge(Some(value)).map_err(WorkbenchError::new)?;
            }
            "memory" => {
                validate_memory(Some(value)).map_err(WorkbenchError::new)?;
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
                    matches!(value.as_str(), Some(RESPONSES | CHAT | ANTHROPIC | COPILOT)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().expect("object").clone()
    }

    #[test]
    fn endpoint_accepts_loopback_http_and_https_and_rejects_bad_urls() {
        assert_eq!(
            endpoint(&json!("http://127.0.0.1:8080/v1/")).unwrap(),
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            endpoint(&json!("http://[::1]:11434/v1///")).unwrap(),
            "http://[::1]:11434/v1"
        );
        assert_eq!(
            endpoint(&json!("https://api.example.com/v1")).unwrap(),
            "https://api.example.com/v1"
        );
        assert_eq!(
            endpoint(&json!(123)).unwrap_err().message,
            "An endpoint must be a URL."
        );
        assert_eq!(
            endpoint(&json!("https://[::1")).unwrap_err().message,
            "Invalid endpoint URL."
        );
        assert_eq!(
            endpoint(&json!("http://remote.example/v1"))
                .unwrap_err()
                .message,
            "Remote endpoints must use HTTPS. HTTP is allowed only on loopback."
        );
        assert_eq!(
            endpoint(&json!("https://api.example.com/v1?a=1"))
                .unwrap_err()
                .message,
            "Use an http(s) endpoint without credentials, query parameters or fragments."
        );
    }

    fn assert_error(value: Value, expected: &str) {
        let error = validate_advanced(&obj(value)).unwrap_err();
        assert_eq!(error.message, expected);
        assert_eq!(error.status, 400);
        assert_eq!(error.code, "workbench");
    }

    #[test]
    fn endpoint_sanitization_and_error_shape() {
        assert_eq!(
            endpoint(&json!("  HTTP://LOCALHOST:8080/v1/\t\n")).unwrap(),
            "  HTTP://LOCALHOST:8080/v1/\t\n".trim_end_matches('/'),
        );
        let bad_cases = [
            (
                json!("https://user@work.example/v1"),
                "Use an http(s) endpoint without credentials, query parameters or fragments.",
            ),
            (
                json!("https://user:{{PASSWORD_nvk55lgn}}@work.example/v1"),
                "Use an http(s) endpoint without credentials, query parameters or fragments.",
            ),
            (
                json!("http://remote.example/v1"),
                "Remote endpoints must use HTTPS. HTTP is allowed only on loopback.",
            ),
            (
                json!("https://work.example/v1?x=1"),
                "Use an http(s) endpoint without credentials, query parameters or fragments.",
            ),
            (
                json!("https://work.example/v1#fragment"),
                "Use an http(s) endpoint without credentials, query parameters or fragments.",
            ),
            (json!("https://[::1"), "Invalid endpoint URL."),
            (json!(42), "An endpoint must be a URL."),
        ];
        for (bad, expected) in bad_cases {
            let error = endpoint(&bad).unwrap_err();
            assert_eq!(error.message, expected, "{bad}");
            assert_eq!(error.status, 400);
            assert_eq!(error.code, "workbench");
        }
        assert_eq!(
            endpoint(&json!("HTTP://LOCALHOST:8080/v1/")).unwrap(),
            "HTTP://LOCALHOST:8080/v1"
        );
        assert_eq!(
            endpoint(&json!("https://work.example/v1")).unwrap(),
            "https://work.example/v1"
        );
    }

    #[test]
    fn validate_advanced_gateway_rules() {
        validate_advanced(&obj(json!({
            "gateway": {
                "api_base": "https://gateway.example/v1",
                "anthropic_api_base": "https://gateway.example/anthropic",
                "api_key_env": "GATEWAY_KEY",
                "accounts": {"gpt-": "main"}
            }
        })))
        .unwrap();
        assert_error(
            json!({"gateway": {"api_base": "https://gateway.example/v1", "unknown": true}}),
            "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.",
        );
        assert_error(
            json!({"gateway": {"api_key_env": "GATEWAY_KEY"}}),
            "An endpoint must be a URL.",
        );
        assert_error(
            json!({"gateway": {"api_base": "https://gateway.example/v1", "anthropic_api_base": "http://remote.example"}}),
            "Remote endpoints must use HTTPS. HTTP is allowed only on loopback.",
        );
        assert_error(
            json!({"gateway": {"api_base": "https://gateway.example/v1", "accounts": ["main"]}}),
            "Gateway accounts must map model prefixes to account names.",
        );
        let accounts = (0..101)
            .map(|i| (format!("model-{i}"), json!("account")))
            .collect::<Map<_, _>>();
        assert_error(
            json!({"gateway": {"api_base": "https://gateway.example/v1", "accounts": accounts}}),
            "Gateway accounts must map model prefixes to account names.",
        );
        assert_error(
            json!({"gateway": {"api_base": "https://gateway.example/v1", "api_key_env": 7}}),
            "Choose the environment variable containing the gateway key.",
        );
        assert_error(
            json!({"gateway": {"api_base": "https://gateway.example/v1", "api_key_env": "1BAD"}}),
            "Choose the environment variable containing the gateway key.",
        );
    }

    #[test]
    fn validate_advanced_delegates_subsystem_validators() {
        validate_advanced(&obj(json!({
            "compaction": {"threshold_tokens": 1000},
            "judge": {"modes": {"turn.completion": "active"}},
            "memory": {"max_candidates": 4}
        })))
        .unwrap();
        assert_error(
            json!({"compaction": {"threshold_tokens": 0}}),
            "compaction.threshold_tokens must be a positive safe integer",
        );
        assert_error(
            json!({"judge": {"modes": {"turn.completion": "invalid"}}}),
            "judge.modes.turn.completion must be off, shadow or active",
        );
        assert_error(
            json!({"memory": {"max_candidates": 0}}),
            "memory.max_candidates must be between 1 and 50",
        );
    }

    #[test]
    fn validate_advanced_numeric_and_string_bounds() {
        for (key, value) in [
            ("image_max_bytes", json!(1024)),
            ("image_max_bytes", json!(4_000_000)),
            ("bash_timeout_s", json!(1.0)),
            ("bash_timeout_s", json!(86400.0)),
            ("retry_budget_s", json!(1.0)),
            ("retry_budget_s", json!(86400.0)),
            ("request_max_retries", json!(0)),
            ("request_max_retries", json!(100)),
            ("stream_max_retries", json!(0)),
            ("stream_max_retries", json!(100)),
            ("stream_idle_timeout_ms", json!(1)),
            ("stream_idle_timeout_ms", json!(86_400_000)),
        ] {
            validate_advanced(&obj(json!({key: value})))
                .unwrap_or_else(|error| panic!("{key}={value}: {error:?}"));
        }
        assert_error(
            json!({"image_max_bytes": 1023}),
            "Invalid image byte limit.",
        );
        assert_error(
            json!({"image_max_bytes": 1024.0}),
            "Invalid image byte limit.",
        );
        assert_error(
            json!({"bash_timeout_s": 0}),
            "bash_timeout_s must be 1–86400 seconds.",
        );
        assert_error(
            json!({"retry_budget_s": 86401}),
            "retry_budget_s must be 1–86400 seconds.",
        );
        assert_error(
            json!({"request_max_retries": 101}),
            "request_max_retries must be 0–100 retries.",
        );
        assert_error(
            json!({"stream_max_retries": 1.0}),
            "stream_max_retries must be 0–100 retries.",
        );
        assert_error(
            json!({"stream_idle_timeout_ms": 86_400_001}),
            "stream_idle_timeout_ms must be 1–86400000 milliseconds.",
        );
        assert_error(
            json!({"unbounded_connection_retries": 1}),
            "unbounded_connection_retries must be true or false.",
        );
        assert_error(
            json!({"request_extra": []}),
            "request_extra must be a JSON object.",
        );
        assert_error(
            json!({"shell_environment_policy": "all"}),
            "shell_environment_policy must be a JSON object.",
        );
        assert_error(json!({"auth": "bad"}), "Unknown authentication method.");
        assert_error(
            json!({"user_agent": ""}),
            "User-Agent must be a nonempty header value, or null for the default.",
        );
        assert_error(
            json!({"user_agent": "a\u{7f}"}),
            "User-Agent must be a nonempty header value, or null for the default.",
        );
        assert_error(
            json!({"user_agent": "a".repeat(513)}),
            "User-Agent must be a nonempty header value, or null for the default.",
        );
        assert_error(
            json!({"service_tier": "has whitespace"}),
            "Service tier must be a nonempty name, or null to leave it unspecified.",
        );
        assert_error(
            json!({"service_tier": ""}),
            "Service tier must be a nonempty name, or null to leave it unspecified.",
        );
        assert_error(
            json!({"service_tier": "a".repeat(101)}),
            "Service tier must be a nonempty name, or null to leave it unspecified.",
        );
        assert_error(
            json!({"unknown_setting": "a".repeat(1001)}),
            "Invalid unknown_setting.",
        );
    }

    #[test]
    fn validate_advanced_model_options_limits() {
        validate_advanced(&obj(json!({
            "model_options": {"gpt-5": {"context_window": 1}}
        })))
        .unwrap();
        assert_error(
            json!({"model_options": {"": {"context_window": 1}}}),
            "Invalid model options.",
        );
        assert_error(
            json!({"model_options": {"gpt-5": {"api_base": "https://example.test"}}}),
            "Invalid model options.",
        );
        let options = (0..201)
            .map(|i| (format!("model-{i}"), json!({})))
            .collect::<Map<_, _>>();
        assert_error(
            json!({"model_options": options}),
            "Model options must be an object of model IDs.",
        );
        let long_model = "m".repeat(1001);
        assert_error(
            json!({"model_options": {long_model: {}}}),
            "Invalid model options.",
        );
    }

    #[test]
    fn validate_advanced_checks_types_bounds_and_recursion() {
        validate_advanced(&obj(json!({
            "provider": "openai-responses",
            "auth": "auto",
            "api_base": "https://api.example.com/v1",
            "api_key_env": "MY_API_KEY",
            "context_window": 128000,
            "max_output_tokens": 8192,
            "image_max_bytes": 2048,
            "bash_timeout_s": 30.5,
            "request_max_retries": 3,
            "stream_idle_timeout_ms": 60000,
            "unbounded_connection_retries": false,
            "request_extra": {"a": 1},
            "gateway": {
                "api_base": "http://localhost:8000/v1",
                "anthropic_api_base": "https://gw.example.com/anthropic",
                "api_key_env": "GW_KEY",
                "accounts": {"gpt-": "main"}
            },
            "model_options": {
                "gpt-5": {
                    "context_window": 200000,
                    "service_tier": "flex"
                }
            },
            "ignored_null": null
        })))
        .unwrap();

        assert_eq!(
            validate_advanced(&obj(json!({"provider": "unknown"})))
                .unwrap_err()
                .message,
            "Unknown provider."
        );
        assert_eq!(
            validate_advanced(&obj(json!({"context_window": 1024.0})))
                .unwrap_err()
                .message,
            "Invalid context_window token limit."
        );
        assert_eq!(
            validate_advanced(&obj(json!({
                "model_options": {"m": {"context_window": 0}}
            })))
            .unwrap_err()
            .message,
            "Invalid context_window token limit."
        );
        assert_eq!(
            validate_advanced(&obj(json!({
                "model_options": {"m": {"api_base": "https://x.test"}}
            })))
            .unwrap_err()
            .message,
            "Invalid model options."
        );
        assert_eq!(
            validate_advanced(&obj(json!({"api_key_env": "1BAD"})))
                .unwrap_err()
                .message,
            "Choose the environment variable containing the API key."
        );
    }
}
