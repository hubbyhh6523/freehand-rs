//! Pure validation and merge rules for human-side workbench state.
//! Storage and transaction ordering are the responsibility of the adapter.

use serde_json::{Map, Value};

pub(super) struct Request<'a> {
    pub(super) changes: &'a Map<String, Value>,
    pub(super) client: &'a str,
    pub(super) seq: i64,
}

pub(super) fn parse_request<'a>(
    changes: &'a Value,
    client: &'a Value,
    seq: &Value,
) -> Result<Request<'a>, String> {
    let Some(changes) = changes.as_object().filter(|changes| changes.len() <= 100) else {
        return Err("Invalid UI state patch.".to_string());
    };
    let client = match client {
        Value::String(client) if client.chars().count() <= 80 => client.as_str(),
        _ => return Err("Invalid draft revision.".to_string()),
    };
    // type(seq) is int: a JSON integer, not a float or a bool.
    let seq = match seq {
        Value::Number(number) if number.as_i64().is_some_and(|seq| seq >= 0) => {
            number.as_i64().unwrap_or(0)
        }
        _ => return Err("Invalid draft revision.".to_string()),
    };
    Ok(Request {
        changes,
        client,
        seq,
    })
}

pub(super) fn validate_key(key: &str, allowed_keys: &[&str]) -> Result<(), String> {
    if key.chars().count() > 200 || !(key.starts_with("freehand.") || allowed_keys.contains(&key)) {
        return Err("Unknown UI state key.".to_string());
    }
    Ok(())
}

pub(super) fn is_newer(client: &str, old: Option<i64>, seq: i64) -> bool {
    client.is_empty() || !old.is_some_and(|old| old >= seq)
}

pub(super) fn draft_from_old(old: Option<&str>) -> Map<String, Value> {
    old.and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

pub(super) fn apply_draft(merged: &mut Map<String, Value>, name: &str, item: &Value) {
    if item.is_null() {
        merged.shift_remove(name);
    } else {
        merged.insert(name.to_string(), item.clone());
    }
}

pub(super) fn serialize_draft(merged: Map<String, Value>) -> String {
    py_json_dumps(&Value::Object(merged))
}

pub(super) fn state_value(value: &Value, limit: usize) -> Result<Option<&str>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text.len() <= limit => Ok(Some(text)),
        _ => Err("UI state is too large or invalid.".to_string()),
    }
}

/// Python `json.dumps(value, ensure_ascii=False)`: `", "` / `": "` separators.
fn py_json_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => serde_json::to_string(value).unwrap_or_default(),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(py_json_dumps)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!(
                    "{}: {}",
                    serde_json::to_string(key).unwrap_or_default(),
                    py_json_dumps(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_requests_keys_and_values() {
        assert!(parse_request(&json!([]), &json!("tab"), &json!(1)).is_err());
        assert!(parse_request(&json!({}), &json!(true), &json!(1)).is_err());
        assert!(parse_request(&json!({}), &json!("tab"), &json!(-1)).is_err());
        assert!(parse_request(&json!({}), &json!("tab"), &json!(1.0)).is_err());
        assert!(validate_key("theme", &["theme"]).is_ok());
        assert!(validate_key("freehand.drafts", &["theme"]).is_ok());
        assert_eq!(
            validate_key("other", &["theme"]).unwrap_err(),
            "Unknown UI state key."
        );
        assert_eq!(state_value(&json!("é"), 2).unwrap(), Some("é"));
        assert_eq!(
            state_value(&json!("é"), 1).unwrap_err(),
            "UI state is too large or invalid."
        );
        assert_eq!(state_value(&Value::Null, 0).unwrap(), None);
    }

    #[test]
    fn revision_and_draft_rules_are_storage_independent() {
        assert!(!is_newer("tab", Some(3), 3));
        assert!(!is_newer("tab", Some(4), 3));
        assert!(is_newer("tab", Some(2), 3));
        assert!(is_newer("", Some(4), 3));
        let mut draft = draft_from_old(Some(r#"{"old":"hi","keep":"é"}"#));
        apply_draft(&mut draft, "old", &Value::Null);
        apply_draft(&mut draft, "new", &json!([1, true]));
        assert_eq!(serialize_draft(draft), r#"{"keep": "é", "new": [1, true]}"#);
        assert!(draft_from_old(Some("[]")).is_empty());
        assert!(draft_from_old(Some("not json")).is_empty());
    }
}
