//! Opt-in monitor primitives for an explicitly registered local service.
//! A matching response is an identity assertion under the operator's protocol,
//! not protection against a malicious local process. No discovery is done.
use crate::gap_delivery::{self, DeliveryError, Id, Receipt, Record, Slot, State};
use crate::gap_probe::{self, ProbeResult};
use ring::rand::{SecureRandom, SystemRandom};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub(crate) struct RegisteredService {
    endpoint: String,
    instance: Id,
    instance_hex: String,
    log_directory: PathBuf,
}

/// Receipt errors never mean the observation was persisted or delivered.
#[derive(Debug)]
pub(crate) enum MonitorError {
    RandomUnavailable,
    Delivery(DeliveryError),
    NoBaseline,
}

fn new_id() -> Result<Id, MonitorError> {
    let mut id = [0; 16];
    SystemRandom::new()
        .fill(&mut id)
        .map_err(|_| MonitorError::RandomUnavailable)?;
    Ok(Id(id))
}

fn id_hex(id: Id) -> String {
    id.0.iter().map(|b| format!("{b:02x}")).collect()
}

impl RegisteredService {
    /// Registration itself never probes or stores the endpoint. The user must
    /// arrange for the designated service to return `instance_hex` in its
    /// read-only health response. A random ID is not local peer authentication.
    pub(crate) fn register(endpoint: String, log_directory: PathBuf) -> Result<Self, MonitorError> {
        let instance = new_id()?;
        Ok(Self {
            endpoint,
            instance,
            instance_hex: id_hex(instance),
            log_directory,
        })
    }

    pub(crate) fn instance_id(&self) -> &str {
        &self.instance_hex
    }

    fn record(&self, event: Id, slot: Slot, state: State) -> Result<Receipt, MonitorError> {
        gap_delivery::accept(
            &self.log_directory,
            Record {
                version: 1,
                event,
                instance: self.instance,
                slot,
                state,
                triggered_at_boot_nanos: None,
            },
        )
        .map_err(MonitorError::Delivery)
    }

    /// Must run and finish before the associated bash timeout. A failed or
    /// unavailable probe is not a valid baseline and cannot enter a denominator.
    pub(crate) async fn baseline(&self) -> Result<BoundCall, MonitorError> {
        self.baseline_for_event(new_id()?).await
    }

    pub(crate) async fn baseline_for_event(&self, event: Id) -> Result<BoundCall, MonitorError> {
        self.record(event, Slot::Registration, State::Registered)?;
        let state = match gap_probe::probe(&self.endpoint, &self.instance_hex).await {
            ProbeResult::Healthy => State::ConfirmedHealthy,
            ProbeResult::Unknown => State::Unknown,
        };
        self.record(event, Slot::Baseline, state)?;
        if state != State::ConfirmedHealthy {
            return Err(MonitorError::NoBaseline);
        }
        Ok(BoundCall {
            service: self.clone(),
            event,
        })
    }
}

/// A baseline is single-use; the caller explicitly binds it to one bash call.
pub(crate) struct BoundCall {
    service: RegisteredService,
    event: Id,
}

impl BoundCall {
    /// The trigger time must be captured at the actual timeout, not receipt.
    /// This async method must run outside the bash cleanup path. The result is
    /// a local receipt only; missing delivery and process crashes remain unknown.
    pub(crate) fn trigger(
        self,
        triggered: Instant,
        boot_nanos: Option<u64>,
    ) -> Result<ScheduledCall, MonitorError> {
        gap_delivery::accept(
            &self.service.log_directory,
            Record {
                version: 1,
                event: self.event,
                instance: self.service.instance,
                slot: Slot::Timeout,
                state: State::Unknown,
                triggered_at_boot_nanos: boot_nanos,
            },
        )
        .map_err(MonitorError::Delivery)?;
        Ok(ScheduledCall {
            service: self.service,
            event: self.event,
            triggered,
        })
    }

    pub(crate) async fn observe(self, triggered: Instant) -> Result<(), MonitorError> {
        self.trigger(triggered, None)?.deliver().await
    }
}

/// A timeout receipt has been durably accepted; future windows are delivered
/// independently of the caller's process and must not block its acknowledgement.
pub(crate) struct ScheduledCall {
    service: RegisteredService,
    event: Id,
    triggered: Instant,
}

impl ScheduledCall {
    pub(crate) async fn deliver(self) -> Result<(), MonitorError> {
        let Self {
            service,
            event,
            triggered,
        } = self;
        for (target, slot) in [
            (Duration::from_secs(1), Slot::AtOneSecond),
            (Duration::from_secs(10), Slot::AtTenSeconds),
            (Duration::from_secs(60), Slot::AtSixtySeconds),
        ] {
            let Some(due) = triggered.checked_add(target) else {
                return Err(MonitorError::NoBaseline);
            };
            tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
            let start = Instant::now();
            let end_window = triggered
                .checked_add(target + target / 5)
                .ok_or(MonitorError::NoBaseline)?;
            let state = if start > end_window {
                State::Unknown
            } else {
                let result = tokio::time::timeout_at(
                    tokio::time::Instant::from_std(end_window),
                    gap_probe::probe(&service.endpoint, &service.instance_hex),
                )
                .await;
                if matches!(result, Ok(ProbeResult::Healthy)) && Instant::now() <= end_window {
                    State::ConfirmedHealthy
                } else {
                    State::Unknown
                }
            };
            service.record(event, slot, state)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[cfg(unix)]
    #[tokio::test]
    async fn matching_baseline_is_recorded_before_a_bound_call() {
        let dir =
            std::env::temp_dir().join(format!("freehand-monitor-baseline-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = RegisteredService::register(
            format!("http://{}/health", listener.local_addr().unwrap()),
            dir.clone(),
        )
        .unwrap();
        let id = service.instance_id().to_owned();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_copy = Arc::clone(&seen);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let n = stream.read(&mut request).await.unwrap();
            seen_copy.lock().unwrap().extend_from_slice(&request[..n]);
            let body = format!("{{\"instance_id\":\"{id}\"}}");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let _bound = service.baseline().await.unwrap();
        server.await.unwrap();
        assert!(seen.lock().unwrap().starts_with(b"GET /health HTTP/1.1"));
        let text = std::fs::read_to_string(dir.join("health-events.jsonl")).unwrap();
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["slot"], "registration");
        assert_eq!(rows[1]["slot"], "baseline");
        assert_eq!(rows[1]["state"], "confirmed_healthy");
        assert!(!text.contains("/health"));
        assert!(!text.contains(service.instance_id()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unavailable_baseline_is_never_eligible() {
        let dir =
            std::env::temp_dir().join(format!("freehand-monitor-unknown-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let service =
            RegisteredService::register("http://example.com:80/health".to_string(), dir.clone())
                .unwrap();
        assert!(matches!(
            service.baseline().await,
            Err(MonitorError::NoBaseline)
        ));
        let text = std::fs::read_to_string(dir.join("health-events.jsonl")).unwrap();
        assert!(text.contains("\"state\":\"unknown\""));
        assert!(!text.contains("example.com"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
