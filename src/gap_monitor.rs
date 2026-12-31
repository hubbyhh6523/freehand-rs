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
            },
        )
        .map_err(MonitorError::Delivery)
    }

    /// Must run and finish before the associated bash timeout. A failed or
    /// unavailable probe is not a valid baseline and cannot enter a denominator.
    pub(crate) async fn baseline(&self) -> Result<BoundCall, MonitorError> {
        let event = new_id()?;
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
    pub(crate) async fn observe(self, triggered: Instant) -> Result<(), MonitorError> {
        self.service
            .record(self.event, Slot::Timeout, State::Unknown)?;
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
                    gap_probe::probe(&self.service.endpoint, &self.service.instance_hex),
                )
                .await;
                if matches!(result, Ok(ProbeResult::Healthy)) && Instant::now() <= end_window {
                    State::ConfirmedHealthy
                } else {
                    State::Unknown
                }
            };
            self.service.record(self.event, slot, state)?;
        }
        Ok(())
    }
}
