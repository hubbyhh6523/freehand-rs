//! Pure validation rules for endpoints and advanced/connection configuration.
//!
//! Extracted from `workbench.rs` so `connections` and `workbench` share the same
//! validation contract without `connections` depending back on `workbench`.
//! Functions here inspect borrowed JSON values and return `repo_ops::Result`;
//! they do not perform I/O, mutate global state, or depend on entry points.

use serde_json::{Map, Value};

use crate::repo_ops::{require, Result, WorkbenchError};
use crate::{compaction, judge, memory, providers};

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
