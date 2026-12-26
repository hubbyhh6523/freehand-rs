//! Model discovery, saved model lists, and the shared process-wide catalog cache.
//!
//! Shared by the terminal picker and the server; cached lists are returned immediately
//! and refreshed in the background after the original ten-minute TTL.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::connections::{self, DiscoveryError};
use crate::present::{models_key, models_scope, ModelsKey};
use crate::session;

// ---- the model list behind the picker ---------------------------------------------------- //
// A gateway's model list takes seconds to fetch, and a picker that waits for it feels
// broken: what was fetched is kept for the process (per service, not per key value) and
// shown at once, and fetched again behind it when old.

pub const MODELS_FRESH_S: f64 = 600.0;
/// Off in tests: a fetch nobody asked for would reach fake servers.
pub static WARM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

type ModelsSeen = HashMap<ModelsKey, (f64, Vec<String>)>;
static MODELS_SEEN: Mutex<Option<ModelsSeen>> = Mutex::new(None);
static MODELS_WARMING: Mutex<Option<HashSet<ModelsKey>>> = Mutex::new(None);

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn fetch_models(cfg: &Map<String, Value>) -> Result<Vec<String>, DiscoveryError> {
    // connections::list_models is ui._fetch_models (see its module docs).
    let cfg = cfg.clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| DiscoveryError::Unknown)?;
    runtime.block_on(connections::list_models(&cfg))
}

/// The models a session with this config can switch to, fetched now (and kept for
/// models_now).
pub fn list_models(cfg: &Map<String, Value>) -> Result<Vec<String>, DiscoveryError> {
    let got = fetch_models(cfg)?;
    MODELS_SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(models_key(cfg), (now_s(), got.clone()));
    Ok(got)
}

/// The list at once when it was fetched before (fetched again in the background when old),
/// else fetched now.
pub fn models_seen(cfg: &Map<String, Value>) -> bool {
    MODELS_SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|seen| seen.contains_key(&models_key(cfg)))
}

pub fn models_now(cfg: &Map<String, Value>) -> Result<Vec<String>, DiscoveryError> {
    let hit = MODELS_SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|seen| seen.get(&models_key(cfg)).cloned());
    match hit {
        None => list_models(cfg),
        Some((_, models)) => {
            warm_models(cfg);
            Ok(models)
        }
    }
}

/// The models a picker offers: the connection's saved list when it has one, else discovery
/// now.
pub fn offered_models(cfg: &Map<String, Value>) -> Result<Vec<String>, DiscoveryError> {
    match connections::saved_models(cfg) {
        Some(saved) => Ok(saved),
        None => models_now(cfg),
    }
}

/// Fetch the list in the background unless it is fresh or on its way, so a picker opens
/// without waiting.
pub fn warm_models(cfg: &Map<String, Value>) {
    let key = models_key(cfg);
    {
        let seen = MODELS_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = seen
            .as_ref()
            .and_then(|seen| seen.get(&key))
            .is_some_and(|(at, _)| now_s() - at < MODELS_FRESH_S);
        let mut warming = MODELS_WARMING.lock().unwrap_or_else(|e| e.into_inner());
        let warming = warming.get_or_insert_with(HashSet::new);
        if !WARM.load(std::sync::atomic::Ordering::SeqCst) || warming.contains(&key) || fresh {
            return;
        }
        warming.insert(key.clone());
    }
    let cfg = cfg.clone();
    std::thread::Builder::new()
        .name("freehand-models".into())
        .spawn(move || {
            let _ = list_models(&cfg);
            if let Some(warming) = MODELS_WARMING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
            {
                warming.remove(&key);
            }
        })
        .ok();
}

/// A model list for the browser (the connection's saved list when it has one), with the
/// reasoning efforts each listed model takes at this service.
pub fn models_reply(cfg: &Map<String, Value>) -> Result<Map<String, Value>, DiscoveryError> {
    let models = offered_models(cfg)?;
    let mut efforts = Map::new();
    for name in &models {
        efforts.insert(name.clone(), json!(session::model_efforts(cfg, Some(name))));
    }
    let mut out = Map::new();
    out.insert("models".into(), json!(models));
    out.insert(
        "current".into(),
        cfg.get("model").cloned().unwrap_or(Value::Null),
    );
    out.insert("models_scope".into(), json!(models_scope(cfg)));
    out.insert("efforts".into(), Value::Object(efforts));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    /// Only loopback HTTP is used; settings are isolated with the shared test env guard.
    struct LocalCatalog {
        cfg: Map<String, Value>,
        requests: mpsc::Receiver<String>,
        replies: mpsc::Sender<(u16, &'static str)>,
        stop: Arc<AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
        home: std::path::PathBuf,
        _env: session::TestEnvGuard,
    }

    impl LocalCatalog {
        fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let home = std::env::temp_dir().join(format!(
                "freehand-model-catalog-{}-{}",
                std::process::id(),
                listener.local_addr().unwrap().port()
            ));
            std::fs::create_dir_all(&home).unwrap();
            let env = session::test_env_guard(&home);
            let cfg = json!({
                "provider": "openai-chat", "auth": "none", "model": "alpha",
                "api_base": format!("http://{}/v1", listener.local_addr().unwrap()),
            })
            .as_object()
            .unwrap()
            .clone();
            let (requests_tx, requests) = mpsc::channel();
            let (replies, replies_rx) = mpsc::channel::<(u16, &'static str)>();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let worker = std::thread::spawn(move || {
                while !stopped.load(Ordering::SeqCst) {
                    let (mut stream, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(e) => panic!("local catalog accept: {e}"),
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut input = BufReader::new(&stream);
                    let mut request = String::new();
                    input.read_line(&mut request).unwrap();
                    loop {
                        let mut line = String::new();
                        if input.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    if requests_tx.send(request).is_err() {
                        break;
                    }
                    let Ok((status, body)) = replies_rx.recv_timeout(Duration::from_secs(5)) else {
                        break;
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Self {
                cfg,
                requests,
                replies,
                stop,
                worker: Some(worker),
                home,
                _env: env,
            }
        }

        fn reply(&self, status: u16, body: &'static str) {
            self.replies.send((status, body)).unwrap();
        }

        fn request(&self) {
            assert_eq!(
                self.requests.recv_timeout(Duration::from_secs(5)).unwrap(),
                "GET /v1/models HTTP/1.1\r\n"
            );
        }

        fn seed(&self, age: f64, names: &[&str]) {
            MODELS_SEEN
                .lock()
                .unwrap()
                .get_or_insert_with(HashMap::new)
                .insert(
                    models_key(&self.cfg),
                    (now_s() - age, names.iter().map(|s| s.to_string()).collect()),
                );
        }

        fn wait_for_refresh(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while MODELS_WARMING
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|warming| warming.contains(&models_key(&self.cfg)))
            {
                assert!(
                    Instant::now() < deadline,
                    "background refresh did not finish"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    impl Drop for LocalCatalog {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = self.replies.send((500, "{}"));
            let _ = self.worker.take().unwrap().join();
            let key = models_key(&self.cfg);
            if let Some(seen) = MODELS_SEEN.lock().unwrap().as_mut() {
                seen.remove(&key);
            }
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    #[test]
    fn cache_is_shared_with_ui_and_refreshes_only_when_stale() {
        let local = LocalCatalog::new();
        assert_eq!(MODELS_FRESH_S, 600.0);
        assert!(std::ptr::eq(&WARM, &crate::ui::WARM));
        assert!(!crate::ui::models_seen(&local.cfg));
        local.reply(200, r#"{"data":[{"id":"alpha"},{"id":"beta"}]}"#);
        assert_eq!(
            crate::ui::list_models(&local.cfg).unwrap(),
            ["alpha", "beta"]
        );
        local.request();
        assert!(models_seen(&local.cfg));
        assert_eq!(models_now(&local.cfg).unwrap(), ["alpha", "beta"]);

        // A nearly ten-minute-old list is still fresh and must not start a fetch.
        local.seed(MODELS_FRESH_S - 60.0, &["alpha", "beta"]);
        warm_models(&local.cfg);
        assert!(!MODELS_WARMING
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .contains(&models_key(&local.cfg)));
        assert!(local.requests.try_recv().is_err());

        // Hold the refresh response: readers still return the stale list immediately,
        // and repeated warm calls share the same in-flight fetch.
        local.seed(MODELS_FRESH_S + 1.0, &["alpha", "beta"]);
        assert_eq!(
            crate::ui::models_now(&local.cfg).unwrap(),
            ["alpha", "beta"]
        );
        local.request();
        for _ in 0..3 {
            warm_models(&local.cfg);
            assert_eq!(models_now(&local.cfg).unwrap(), ["alpha", "beta"]);
        }
        local.reply(200, r#"{"data":[{"id":"gamma"}]}"#);
        local.wait_for_refresh();
        assert_eq!(crate::ui::offered_models(&local.cfg).unwrap(), ["gamma"]);
        assert!(local.requests.try_recv().is_err());

        // A failed refresh keeps the previous timestamp and data, and clears in-flight
        // state so another call can retry.
        local.seed(MODELS_FRESH_S + 1.0, &["gamma"]);
        let old = MODELS_SEEN.lock().unwrap().as_ref().unwrap()[&models_key(&local.cfg)].clone();
        assert_eq!(models_now(&local.cfg).unwrap(), ["gamma"]);
        local.request();
        local.reply(503, "{}");
        local.wait_for_refresh();
        assert_eq!(
            MODELS_SEEN.lock().unwrap().as_ref().unwrap()[&models_key(&local.cfg)],
            old
        );
        warm_models(&local.cfg);
        local.request();
        local.reply(200, r#"{"data":[]}"#);
        local.wait_for_refresh();
        assert!(crate::ui::models_now(&local.cfg).unwrap().is_empty());
        assert!(models_seen(&local.cfg)); // Empty successes are cached too.
        assert!(local.requests.try_recv().is_err());
    }

    #[test]
    fn browser_reply_keeps_fields_current_scope_and_efforts() {
        let local = LocalCatalog::new();
        local.seed(0.0, &["alpha", "beta"]);
        let reply = models_reply(&local.cfg).unwrap();
        assert_eq!(reply, crate::ui::models_reply(&local.cfg).unwrap());
        assert_eq!(reply.len(), 4);
        assert_eq!(reply["models"], json!(["alpha", "beta"]));
        assert_eq!(reply["current"], json!("alpha"));
        assert_eq!(reply["models_scope"], json!(models_scope(&local.cfg)));
        assert_eq!(
            reply["efforts"],
            json!({
                "alpha": session::model_efforts(&local.cfg, Some("alpha")),
                "beta": session::model_efforts(&local.cfg, Some("beta")),
            })
        );
        let mut cfg = local.cfg.clone();
        cfg.remove("model");
        assert_eq!(models_reply(&cfg).unwrap()["current"], Value::Null);
        assert!(local.requests.try_recv().is_err());
    }

    #[test]
    fn saved_models_override_discovery_and_cached_lists() {
        let local = LocalCatalog::new();
        let mut cfg = local.cfg.clone();
        cfg.insert("connection_id".into(), json!("catalog-test"));
        session::write_settings(
            json!({"connections": {
                "catalog-test": {"config": local.cfg, "models": ["saved", "other"]}
            }})
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert!(!models_seen(&cfg));
        assert_eq!(offered_models(&cfg).unwrap(), ["saved", "other"]);
        assert!(!models_seen(&cfg)); // Saved lists do not populate discovery state.
        local.seed(0.0, &["discovered"]);
        assert_eq!(crate::ui::offered_models(&cfg).unwrap(), ["saved", "other"]);
        assert_eq!(
            models_reply(&cfg).unwrap()["models"],
            json!(["saved", "other"])
        );
        cfg.remove("connection_id");
        assert_eq!(offered_models(&cfg).unwrap(), ["discovered"]);
        assert!(local.requests.try_recv().is_err());
    }

    #[test]
    fn discovery_error_is_unchanged_and_not_cached() {
        let local = LocalCatalog::new();
        let mut cfg = local.cfg.clone();
        cfg.insert("provider".into(), json!("anthropic"));
        cfg.insert("api_key_env".into(), json!("MODEL_CATALOG_TEST_KEY"));
        let error = list_models(&cfg).unwrap_err();
        assert!(matches!(&error, DiscoveryError::Guidance(_)));
        assert_eq!(
            connections::discovery_error(&error),
            (
                "credentials".to_string(),
                "No Anthropic API key: `freehand login anthropic` saves one (or set $MODEL_CATALOG_TEST_KEY).".to_string(),
            )
        );
        assert!(!models_seen(&cfg));
        assert!(local.requests.try_recv().is_err());
    }
}
