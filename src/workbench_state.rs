//! Human-side UI state, independent of the HTTP port. Never part of a model's context.
//! Parity port of `workbench_state.py`: the same SQLite file (`workbench.sqlite3`, tables
//! `ui`/`revisions`), so a page served by either build reads the other's drafts.

use std::collections::BTreeMap;
use std::path::PathBuf;

use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::{auth, workbench_state_rules as rules};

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
    let request = rules::parse_request(changes, client, seq)?;
    let db = connect()?;
    db.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| e.to_string())?;
    let outcome = patch_in(&db, &request);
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
    if !rules::is_newer(client, old, seq) {
        return Ok(false);
    }
    db.execute(
        "INSERT OR REPLACE INTO revisions VALUES (?, ?, ?)",
        params![key, client, seq],
    )
    .map_err(|e| e.to_string())?;
    Ok(true)
}

fn patch_in(db: &Connection, request: &rules::Request<'_>) -> Result<(), String> {
    for (key, value) in request.changes {
        rules::validate_key(key, &KEYS)?;
        let mut value = value.clone();
        if let Value::Object(patch) = &value {
            // Keep the read, per-draft revision checks and writes in transaction order.
            let old: Option<String> = db
                .query_row("SELECT value FROM ui WHERE key = ?", params![key], |row| {
                    row.get(0)
                })
                .ok();
            let mut merged = rules::draft_from_old(old.as_deref());
            for (name, item) in patch {
                if newer(
                    db,
                    &format!("{key}\u{1f}{name}"),
                    request.client,
                    request.seq,
                )? {
                    rules::apply_draft(&mut merged, name, item);
                }
            }
            value = Value::String(rules::serialize_draft(merged));
        } else if !newer(db, key, request.client, request.seq)? {
            continue;
        }
        match rules::state_value(&value, LIMIT)? {
            None => {
                db.execute("DELETE FROM ui WHERE key = ?", params![key])
                    .map_err(|e| e.to_string())?;
            }
            Some(text) => {
                db.execute(
                    "INSERT OR REPLACE INTO ui VALUES (?, ?)",
                    params![key, text],
                )
                .map_err(|e| e.to_string())?;
            }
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

    fn memory_db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE ui (key TEXT PRIMARY KEY, value TEXT NOT NULL);\
             CREATE TABLE revisions (key TEXT, client TEXT, seq INTEGER, \
             PRIMARY KEY (key, client))",
        )
        .unwrap();
        db
    }

    #[test]
    fn revision_collisions_follow_patch_order() {
        let db = memory_db();
        let changes = json!({"freehand.a": {"b": "x"}, "freehand.a\u{1f}b": "y"});
        let client = json!("tab");
        let seq = json!(1);
        let request = rules::parse_request(&changes, &client, &seq).unwrap();
        patch_in(&db, &request).unwrap();
        let value: String = db
            .query_row("SELECT value FROM ui WHERE key = 'freehand.a'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(value, r#"{"b": "x"}"#);
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM ui WHERE key = ?",
                ["freehand.a\u{1f}b"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn failed_patch_rolls_back_values_and_revisions() {
        let root = std::env::temp_dir().join(format!(
            "freehand-wbstate-rollback-test-{}",
            std::process::id()
        ));
        let _guard = crate::session::test_env_guard(&root);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        patch(&json!({"theme": "original"}), &json!("tab"), &json!(1)).unwrap();
        assert_eq!(
            patch(
                &json!({"theme": "dark", "sidebar": 3}),
                &json!("tab"),
                &json!(2)
            )
            .unwrap_err(),
            "UI state is too large or invalid."
        );
        let db = connect().unwrap();
        let ui: i64 = db
            .query_row("SELECT COUNT(*) FROM ui", [], |row| row.get(0))
            .unwrap();
        let revisions: i64 = db
            .query_row("SELECT COUNT(*) FROM revisions", [], |row| row.get(0))
            .unwrap();
        assert_eq!((ui, revisions), (1, 1));
        let theme: String = db
            .query_row("SELECT value FROM ui WHERE key = 'theme'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let seq: i64 = db
            .query_row(
                "SELECT seq FROM revisions WHERE key = 'theme' AND client = 'tab'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(theme, "original");
        assert_eq!(seq, 1);
    }

    #[test]
    fn earlier_invalid_value_precedes_later_invalid_key() {
        let db = memory_db();
        let changes = json!({"theme": 3, "unknown": "x"});
        let client = json!("");
        let seq = json!(0);
        let request = rules::parse_request(&changes, &client, &seq).unwrap();
        assert_eq!(
            patch_in(&db, &request).unwrap_err(),
            "UI state is too large or invalid."
        );
    }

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
