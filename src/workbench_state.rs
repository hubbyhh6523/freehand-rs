//! Human-side UI state, independent of the HTTP port. Never part of a model's context.
//! Parity port of `workbench_state.py`: the same SQLite file (`workbench.sqlite3`, tables
//! `ui`/`revisions`), so a page served by either build reads the other's drafts.

use std::collections::BTreeMap;
use std::path::PathBuf;

use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::auth;

pub const KEYS: [&str; 8] = [
    "folded", "next", "theme", "sidebar", "drawer", "codeWrap", "wide", "noside",
];
pub const LIMIT: usize = 48_000_000;

fn db_path() -> PathBuf {
    auth::home().join("workbench.sqlite3")
}

fn connect() -> Result<Connection, String> {
    let root = auth::home();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root);
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::create_dir_all(&root);
    }
    let path = db_path();
    let db = Connection::open(&path).map_err(|e| e.to_string())?;
    db.busy_timeout(std::time::Duration::from_secs(10))
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS ui (key TEXT PRIMARY KEY, value TEXT NOT NULL);\
         CREATE TABLE IF NOT EXISTS revisions (key TEXT, client TEXT, seq INTEGER, \
         PRIMARY KEY (key, client))",
    )
    .map_err(|e| e.to_string())?;
    Ok(db)
}

pub fn read() -> Result<Map<String, Value>, String> {
    let db = connect()?;
    let mut stmt = db
        .prepare("SELECT key, value FROM ui")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?;
    // Python dict(db.execute(...)): insertion order is the table's row order.
    let mut out = Map::new();
    for row in rows {
        let (key, value) = row.map_err(|e| e.to_string())?;
        out.insert(key, Value::String(value));
    }
    Ok(out)
}

/// `patch(changes, client, seq)`: ValueError messages are the original's.
pub fn patch(changes: &Value, client: &Value, seq: &Value) -> Result<Map<String, Value>, String> {
    let Some(changes) = changes.as_object().filter(|c| c.len() <= 100) else {
        return Err("Invalid UI state patch.".to_string());
    };
    let client = match client {
        Value::String(s) if s.chars().count() <= 80 => s.clone(),
        _ => return Err("Invalid draft revision.".to_string()),
    };
    // type(seq) is int: a JSON integer, not a float or a bool.
    let seq = match seq {
        Value::Number(n) if n.as_i64().is_some_and(|s| s >= 0) => n.as_i64().unwrap_or(0),
        _ => return Err("Invalid draft revision.".to_string()),
    };
    let db = connect()?;
    db.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| e.to_string())?;
    let outcome = patch_in(&db, changes, &client, seq);
    match outcome {
        Ok(()) => {
            db.execute_batch("COMMIT").map_err(|e| e.to_string())?;
            let mut out = Map::new();
            out.insert("ok".into(), json!(true));
            Ok(out)
        }
        Err(message) => {
            let _ = db.execute_batch("ROLLBACK");
            Err(message)
        }
    }
}

fn newer(db: &Connection, key: &str, client: &str, seq: i64) -> Result<bool, String> {
    if client.is_empty() {
        return Ok(true);
    }
    let old: Option<i64> = db
        .query_row(
            "SELECT seq FROM revisions WHERE key = ? AND client = ?",
            params![key, client],
            |row| row.get(0),
        )
        .ok();
    if old.is_some_and(|old| old >= seq) {
        return Ok(false);
    }
    db.execute(
        "INSERT OR REPLACE INTO revisions VALUES (?, ?, ?)",
        params![key, client, seq],
    )
    .map_err(|e| e.to_string())?;
    Ok(true)
}

fn patch_in(
    db: &Connection,
    changes: &Map<String, Value>,
    client: &str,
    seq: i64,
) -> Result<(), String> {
    for (key, value) in changes {
        if key.chars().count() > 200
            || !(key.starts_with("freehand.") || KEYS.contains(&key.as_str()))
        {
            return Err("Unknown UI state key.".to_string());
        }
        let mut value = value.clone();
        if let Value::Object(patch) = &value {
            // Patch individual drafts, not the whole dictionary: two tabs can save
            // different sessions safely.
            let old: Option<String> = db
                .query_row("SELECT value FROM ui WHERE key = ?", params![key], |row| {
                    row.get(0)
                })
                .ok();
            let mut merged: Map<String, Value> = old
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            for (name, item) in patch {
                if !newer(db, &format!("{key}\u{1f}{name}"), client, seq)? {
                    continue;
                }
                if item.is_null() {
                    merged.shift_remove(name);
                } else {
                    merged.insert(name.clone(), item.clone());
                }
            }
            // json.dumps(merged, ensure_ascii=False) with default separators.
            value = Value::String(py_json_dumps(&Value::Object(merged)));
        } else if !newer(db, key, client, seq)? {
            continue;
        }
        if value.is_null() {
            db.execute("DELETE FROM ui WHERE key = ?", params![key])
                .map_err(|e| e.to_string())?;
        } else if let Value::String(text) = &value {
            if text.len() > LIMIT {
                return Err("UI state is too large or invalid.".to_string());
            }
            db.execute(
                "INSERT OR REPLACE INTO ui VALUES (?, ?)",
                params![key, text],
            )
            .map_err(|e| e.to_string())?;
        } else {
            return Err("UI state is too large or invalid.".to_string());
        }
    }
    let size: i64 = db
        .query_row(
            "SELECT COALESCE(SUM(length(CAST(value AS BLOB))), 0) FROM ui",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if size > 96_000_000 {
        return Err(
            "Saved drafts exceed 96 MB. Remove some attachments before saving more.".to_string(),
        );
    }
    Ok(())
}

/// Python `json.dumps(value, ensure_ascii=False)`: `", "` / `": "` separators.
fn py_json_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_default(),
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
                .map(|(k, v)| format!(
                    "{}: {}",
                    serde_json::to_string(k).unwrap_or_default(),
                    py_json_dumps(v)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub fn size() -> u64 {
    std::fs::metadata(db_path()).map(|m| m.len()).unwrap_or(0)
}

/// Sorted view for tests/diagnostics; `read` keeps the table's order.
pub fn read_sorted() -> BTreeMap<String, String> {
    read()
        .map(|map| {
            map.into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_read_round_trip_and_revisions() {
        let root =
            std::env::temp_dir().join(format!("freehand-wbstate-test-{}", std::process::id()));
        let _guard = crate::session::test_env_guard(&root);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        patch(
            &json!({"theme": "dark", "freehand.drafts": {"a": "hi"}}),
            &json!("tab1"),
            &json!(1),
        )
        .unwrap();
        let state = read().unwrap();
        assert_eq!(state["theme"], json!("dark"));
        assert_eq!(state["freehand.drafts"], json!("{\"a\": \"hi\"}"));
        // A stale revision from the same client does not overwrite.
        patch(&json!({"theme": "light"}), &json!("tab1"), &json!(1)).unwrap();
        assert_eq!(read().unwrap()["theme"], json!("dark"));
        patch(&json!({"theme": "light"}), &json!("tab1"), &json!(2)).unwrap();
        assert_eq!(read().unwrap()["theme"], json!("light"));
        // Draft entries patch individually and delete with null.
        patch(
            &json!({"freehand.drafts": {"b": "yo", "a": null}}),
            &json!("tab2"),
            &json!(1),
        )
        .unwrap();
        assert_eq!(read().unwrap()["freehand.drafts"], json!("{\"b\": \"yo\"}"));
        assert!(patch(&json!({"nope": "x"}), &json!(""), &json!(0)).is_err());
        assert!(patch(&json!({"theme": 3}), &json!(""), &json!(0)).is_err());
        patch(&json!({"theme": null}), &json!(""), &json!(0)).unwrap();
        assert!(!read().unwrap().contains_key("theme"));
        assert!(size() > 0);
    }
}
