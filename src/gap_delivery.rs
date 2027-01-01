//! Bounded, local JSONL receipt log for typed health-monitor events.
//! A durable receipt proves local persistence only, not monitoring or coverage.
//! I/O errors and interrupted writes must be treated as unknown by callers.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

const MAX_LOG_BYTES: usize = 1024 * 1024;
const MAX_LINE_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(transparent)]
pub(crate) struct Id(pub(crate) [u8; 16]);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Slot {
    Registration,
    Baseline,
    Timeout,
    AtOneSecond,
    AtTenSeconds,
    AtSixtySeconds,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Registered,
    ConfirmedHealthy,
    ConfirmedExit,
    ConfirmedReplacement,
    Unknown,
    Censored,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) version: u8,
    /// Stable random logical event identity; never a PID, path or timestamp.
    pub(crate) event: Id,
    /// Random registered service instance identity, not proof of identity.
    pub(crate) instance: Id,
    pub(crate) slot: Slot,
    pub(crate) state: State,
    /// Captured boot-clock trigger, present only for timeout receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) triggered_at_boot_nanos: Option<u64>,
}

impl Record {
    fn valid(&self) -> bool {
        if self.version != 1
            || (self.slot != Slot::Timeout && self.triggered_at_boot_nanos.is_some())
        {
            return false;
        }
        match self.slot {
            Slot::Registration => self.state == State::Registered,
            Slot::Baseline => matches!(self.state, State::ConfirmedHealthy | State::Unknown),
            Slot::Timeout => self.state == State::Unknown,
            Slot::AtOneSecond | Slot::AtTenSeconds | Slot::AtSixtySeconds => matches!(
                self.state,
                State::ConfirmedHealthy
                    | State::ConfirmedExit
                    | State::ConfirmedReplacement
                    | State::Unknown
                    | State::Censored
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Receipt {
    Written,
    AlreadyPresent,
}

#[derive(Debug)]
pub(crate) enum DeliveryError {
    Busy,
    Conflict,
    Corrupt,
    Full,
    Unsafe,
    Unknown(io::Error),
}

/// Scan the entire bounded input. Never skip malformed or partial lines; a
/// conflict or incomplete tail means the log cannot provide a safe receipt.
fn parse_log(input: &[u8]) -> Result<BTreeMap<(Id, Slot), Record>, DeliveryError> {
    if input.len() > MAX_LOG_BYTES {
        return Err(DeliveryError::Full);
    }
    let mut seen = BTreeMap::new();
    for line in input.split_inclusive(|byte| *byte == b'\n') {
        if line.last() != Some(&b'\n') || line.len() > MAX_LINE_BYTES {
            return Err(DeliveryError::Corrupt);
        }
        let record: Record = serde_json::from_slice(line).map_err(|_| DeliveryError::Corrupt)?;
        if !record.valid() {
            return Err(DeliveryError::Corrupt);
        }
        let key = (record.event, record.slot);
        match seen.insert(key, record) {
            Some(existing) if existing != record => return Err(DeliveryError::Conflict),
            _ => {}
        }
    }
    Ok(seen)
}

/// Report only persisted, explicitly registered samples. This does not prove
/// that the producer, monitor, or population was complete. Missing sampling
/// records are unknown and no identifier or probe content appears in output.
pub(crate) fn report_json(input: &[u8]) -> Result<serde_json::Value, DeliveryError> {
    let entries = parse_log(input)?;
    let mut events: BTreeMap<Id, BTreeMap<Slot, Record>> = BTreeMap::new();
    for ((event, slot), record) in entries {
        events.entry(event).or_default().insert(slot, record);
    }
    let mut recorded = 0usize;
    let mut excluded = 0usize;
    let mut eligible_instances = std::collections::BTreeSet::new();
    let mut points = [(0usize, 0usize, 0usize, 0usize); 3]; // healthy, failed, unknown, censored
    let mut joint = (0usize, 0usize, 0usize);
    for slots in events.values() {
        if let Some(first) = slots.values().next() {
            if slots
                .values()
                .any(|record| record.instance != first.instance)
            {
                return Err(DeliveryError::Conflict);
            }
        }
        let Some(timeout) = slots.get(&Slot::Timeout) else {
            continue;
        };
        recorded += 1;
        let registered = slots
            .get(&Slot::Registration)
            .is_some_and(|r| r.instance == timeout.instance && r.state == State::Registered);
        let baseline = slots
            .get(&Slot::Baseline)
            .is_some_and(|r| r.instance == timeout.instance && r.state == State::ConfirmedHealthy);
        if !registered || !baseline {
            excluded += 1;
            continue;
        }
        eligible_instances.insert(timeout.instance);
        let mut all_healthy = true;
        let mut all_known = true;
        for (idx, slot) in [Slot::AtOneSecond, Slot::AtTenSeconds, Slot::AtSixtySeconds]
            .iter()
            .enumerate()
        {
            let state = slots
                .get(slot)
                .filter(|r| r.instance == timeout.instance)
                .map(|r| r.state)
                .unwrap_or(State::Unknown);
            match state {
                State::ConfirmedHealthy => points[idx].0 += 1,
                State::ConfirmedExit | State::ConfirmedReplacement => {
                    points[idx].1 += 1;
                    all_healthy = false;
                }
                State::Censored => {
                    points[idx].3 += 1;
                    all_known = false;
                }
                _ => {
                    points[idx].2 += 1;
                    all_known = false;
                }
            }
        }
        if !all_known {
            joint.2 += 1;
        } else if all_healthy {
            joint.0 += 1;
        } else {
            joint.1 += 1;
        }
    }
    fn metric(healthy: usize, failed: usize, unknown: usize, censored: usize) -> serde_json::Value {
        let denominator = healthy + failed;
        let total = denominator + unknown + censored;
        serde_json::json!({
            "healthy": healthy, "failed": failed, "unknown": unknown, "censored": censored,
            "valid_denominator": denominator,
            "health_rate": if denominator == 0 { None } else { Some(healthy as f64 / denominator as f64) },
            "sample_coverage": if total == 0 { None } else { Some(denominator as f64 / total as f64) },
        })
    }
    Ok(serde_json::json!({
        "scope": "recorded_registered_timeout_events_only",
        "recorded_timeouts": recorded,
        "excluded_missing_registration_or_baseline": excluded,
        "eligible_instances": eligible_instances.len(),
        "at_1s": metric(points[0].0, points[0].1, points[0].2, points[0].3),
        "at_10s": metric(points[1].0, points[1].1, points[1].2, points[1].3),
        "at_60s": metric(points[2].0, points[2].1, points[2].2, points[2].3),
        "joint": metric(joint.0, joint.1, joint.2, 0),
        "overall_coverage": null,
        "global_completeness_unknown": true,
        "continuous_health_proven": false,
    }))
}

/// An operator-created, private directory is opened without following symlinks.
/// The file remains locked during scan, append and sync. All participants must
/// use this protocol. It deliberately does not create directories or send data.
#[cfg(unix)]
pub(crate) fn accept(directory: &Path, record: Record) -> Result<Receipt, DeliveryError> {
    access(directory, Some(record), record.event, None)?.ok_or(DeliveryError::Corrupt)
}

/// Check a timeout receipt under the same lock and durability rules as writes.
#[cfg(unix)]
pub(crate) fn has_timeout(
    directory: &Path,
    event: Id,
    timestamp: u64,
) -> Result<bool, DeliveryError> {
    Ok(access(directory, None, event, Some(timestamp))?.is_some())
}

#[cfg(unix)]
fn access(
    directory: &Path,
    record: Option<Record>,
    event: Id,
    timestamp: Option<u64>,
) -> Result<Option<Receipt>, DeliveryError> {
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    if record.is_some_and(|record| !record.valid()) || !directory.is_absolute() {
        return Err(DeliveryError::Unsafe);
    }
    let mut parts = directory.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(DeliveryError::Unsafe);
    }
    let fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(DeliveryError::Unknown(io::Error::last_os_error()));
    }
    let mut dir = unsafe { File::from_raw_fd(fd) };
    for component in parts {
        let Component::Normal(part) = component else {
            return Err(DeliveryError::Unsafe);
        };
        let name = CString::new(part.as_bytes()).map_err(|_| DeliveryError::Unsafe)?;
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY
                    | libc::O_DIRECTORY
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC
                    | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(DeliveryError::Unknown(io::Error::last_os_error()));
        }
        let next = unsafe { File::from_raw_fd(fd) };
        let meta = next.metadata().map_err(DeliveryError::Unknown)?;
        if meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0 {
            return Err(DeliveryError::Unsafe);
        }
        dir = next;
    }
    let meta = dir.metadata().map_err(DeliveryError::Unknown)?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7077 != 0 {
        return Err(DeliveryError::Unsafe);
    }
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c"health-events.jsonl".as_ptr(),
            libc::O_RDWR
                | libc::O_APPEND
                | libc::O_CREAT
                | libc::O_NOFOLLOW
                | libc::O_CLOEXEC
                | libc::O_NONBLOCK,
            0o600,
        )
    };
    if fd < 0 {
        return Err(DeliveryError::Unknown(io::Error::last_os_error()));
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    if let Err(error) = crate::osutil::lock_file(&file, true, false) {
        return if error.kind() == io::ErrorKind::WouldBlock {
            Err(DeliveryError::Busy)
        } else {
            Err(DeliveryError::Unknown(error))
        };
    }
    let result = (|| {
        let meta = file.metadata().map_err(DeliveryError::Unknown)?;
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o7177 != 0
            || meta.nlink() != 1
        {
            return Err(DeliveryError::Unsafe);
        }
        if meta.len() > MAX_LOG_BYTES as u64 {
            return Err(DeliveryError::Full);
        }
        file.seek(SeekFrom::Start(0))
            .map_err(DeliveryError::Unknown)?;
        let mut input = Vec::new();
        (&mut file)
            .take(MAX_LOG_BYTES as u64 + 1)
            .read_to_end(&mut input)
            .map_err(DeliveryError::Unknown)?;
        let seen = parse_log(&input)?;
        let Some(record) = record else {
            if let Some(receipt) = seen.get(&(event, Slot::Timeout)) {
                if receipt.triggered_at_boot_nanos != timestamp {
                    return Err(DeliveryError::Conflict);
                }
                file.sync_all().map_err(DeliveryError::Unknown)?;
                dir.sync_all().map_err(DeliveryError::Unknown)?;
                return Ok(Some(Receipt::AlreadyPresent));
            }
            return Ok(None);
        };
        if let Some(existing) = seen.get(&(record.event, record.slot)) {
            if *existing != record {
                return Err(DeliveryError::Conflict);
            }
            // A previous write may have succeeded before its sync failed or the
            // caller crashed. Re-sync before confirming a retry as durable.
            file.sync_all().map_err(DeliveryError::Unknown)?;
            dir.sync_all().map_err(DeliveryError::Unknown)?;
            return Ok(Some(Receipt::AlreadyPresent));
        }
        let mut line = serde_json::to_vec(&record).map_err(|_| DeliveryError::Corrupt)?;
        line.push(b'\n');
        if line.len() > MAX_LINE_BYTES || input.len() + line.len() > MAX_LOG_BYTES {
            return Err(DeliveryError::Full);
        }
        file.write_all(&line).map_err(DeliveryError::Unknown)?;
        file.sync_all().map_err(DeliveryError::Unknown)?;
        dir.sync_all().map_err(DeliveryError::Unknown)?;
        Ok(Some(Receipt::Written))
    })();
    crate::osutil::unlock_file(&file);
    result
}

#[cfg(not(unix))]
pub(crate) fn has_timeout(
    _directory: &Path,
    _event: Id,
    _timestamp: u64,
) -> Result<bool, DeliveryError> {
    Err(DeliveryError::Unknown(io::Error::new(
        io::ErrorKind::Unsupported,
        "secure receipt unavailable",
    )))
}

#[cfg(not(unix))]
pub(crate) fn accept(_directory: &Path, _record: Record) -> Result<Receipt, DeliveryError> {
    Err(DeliveryError::Unknown(io::Error::new(
        io::ErrorKind::Unsupported,
        "secure local delivery unavailable",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record() -> Record {
        Record {
            version: 1,
            event: Id([1; 16]),
            instance: Id([2; 16]),
            slot: Slot::Timeout,
            state: State::Unknown,
            triggered_at_boot_nanos: None,
        }
    }
    #[test]
    fn strict_parse_rejects_partial_corrupt_and_conflicting_records() {
        let first = record();
        let line = format!("{}\n", serde_json::to_string(&first).unwrap());
        assert_eq!(
            parse_log(format!("{line}{line}").as_bytes()).unwrap().len(),
            1
        );
        assert!(matches!(
            parse_log(line.trim_end().as_bytes()),
            Err(DeliveryError::Corrupt)
        ));
        let invalid = Record {
            state: State::ConfirmedHealthy,
            ..first
        };
        let invalid_line = format!("{}\n", serde_json::to_string(&invalid).unwrap());
        assert!(matches!(
            parse_log(invalid_line.as_bytes()),
            Err(DeliveryError::Corrupt)
        ));
        let other = Record {
            instance: Id([3; 16]),
            ..first
        };
        let conflict = format!("{line}{}\n", serde_json::to_string(&other).unwrap());
        assert!(matches!(
            parse_log(conflict.as_bytes()),
            Err(DeliveryError::Conflict)
        ));
    }
    #[cfg(unix)]
    #[test]
    fn lock_contention_partial_tail_and_unsafe_files_are_not_acknowledged() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!(
            "freehand-gap-delivery-boundaries-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(accept(&dir, record()).unwrap(), Receipt::Written);
        let path = dir.join("health-events.jsonl");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        crate::osutil::lock_file(&file, true, false).unwrap();
        assert!(matches!(accept(&dir, record()), Err(DeliveryError::Busy)));
        crate::osutil::unlock_file(&file);
        drop(file);
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{partial")
            .unwrap();
        assert!(matches!(
            accept(&dir, record()),
            Err(DeliveryError::Corrupt)
        ));
        std::fs::remove_file(&path).unwrap();
        let target = dir.join("target");
        std::fs::write(&target, b"untouched").unwrap();
        symlink(&target, &path).unwrap();
        assert!(accept(&dir, record()).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn durable_receipt_is_idempotent_and_rejects_conflicts() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("freehand-gap-delivery-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(accept(&dir, record()).unwrap(), Receipt::Written);
        assert_eq!(accept(&dir, record()).unwrap(), Receipt::AlreadyPresent);
        let other = Record {
            instance: Id([3; 16]),
            ..record()
        };
        assert!(matches!(accept(&dir, other), Err(DeliveryError::Conflict)));
        let text = std::fs::read_to_string(dir.join("health-events.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(!text.contains(dir.to_str().unwrap()));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
