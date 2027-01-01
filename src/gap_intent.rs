//! Sender-side durable delivery intentions and conservative receipt reconciliation.
//! A failed write or sync leaves the outcome unknown; retries rescan and sync.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

const MAX_LOG_BYTES: usize = 1024 * 1024;
const MAX_LINE_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Intent,
    Lost,
    Delivered,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum IntentError {
    #[error("log is busy")]
    Busy,
    #[error("conflicting or invalid state transition")]
    Conflict,
    #[error("invalid log")]
    Corrupt,
    #[error("log size limit exceeded")]
    Full,
    #[error("unsafe path or permissions")]
    Unsafe,
    #[error("I/O outcome unknown")]
    Unknown(#[source] io::Error),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    event: String,
    state: State,
}

fn valid_event(event: &str) -> bool {
    event.len() == 32
        && event
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// The map retains the terminal state (or Intent). Intent must precede either
// terminal state, and replaying an already persisted state is harmless.
fn parse_log(input: &[u8]) -> Result<BTreeMap<String, State>, IntentError> {
    if input.len() > MAX_LOG_BYTES {
        return Err(IntentError::Full);
    }
    let mut events = BTreeMap::new();
    for line in input.split_inclusive(|b| *b == b'\n') {
        if line.last() != Some(&b'\n') || line.len() > MAX_LINE_BYTES {
            return Err(IntentError::Corrupt);
        }
        let record: Record = serde_json::from_slice(line).map_err(|_| IntentError::Corrupt)?;
        if record.version != 1 || !valid_event(&record.event) {
            return Err(IntentError::Corrupt);
        }
        match (events.get(&record.event).copied(), record.state) {
            (None, State::Intent) => {
                events.insert(record.event, State::Intent);
            }
            (None, _) => return Err(IntentError::Conflict),
            (Some(_), State::Intent) => {}
            (Some(State::Intent), state) => {
                events.insert(record.event, state);
            }
            (Some(existing), state) if existing == state => {}
            (Some(_), _) => return Err(IntentError::Conflict),
        }
    }
    Ok(events)
}

/// Append only legal transitions, under an exclusive lock, and sync both file
/// and directory before confirming. The caller must create a private directory.
#[cfg(unix)]
pub(crate) fn append(directory: &Path, event: &str, state: State) -> Result<(), IntentError> {
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    if !valid_event(event) || !directory.is_absolute() {
        return Err(IntentError::Unsafe);
    }
    let mut parts = directory.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(IntentError::Unsafe);
    }
    // SAFETY: open returns an owned descriptor or a negative error indicator.
    let fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(IntentError::Unknown(io::Error::last_os_error()));
    }
    // SAFETY: fd is newly opened and owned here.
    let mut dir = unsafe { File::from_raw_fd(fd) };
    for component in parts {
        let Component::Normal(part) = component else {
            return Err(IntentError::Unsafe);
        };
        let name = CString::new(part.as_bytes()).map_err(|_| IntentError::Unsafe)?;
        // SAFETY: dir and name remain valid for openat; no symlinks are followed.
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
            return Err(IntentError::Unknown(io::Error::last_os_error()));
        }
        // SAFETY: fd is newly opened and owned here.
        let next = unsafe { File::from_raw_fd(fd) };
        let meta = next.metadata().map_err(IntentError::Unknown)?;
        if meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0 {
            return Err(IntentError::Unsafe);
        }
        dir = next;
    }
    let meta = dir.metadata().map_err(IntentError::Unknown)?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7077 != 0 {
        return Err(IntentError::Unsafe);
    }
    // SAFETY: dir is open and the filename is a static NUL-terminated string.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c"delivery-intents.jsonl".as_ptr(),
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
        return Err(IntentError::Unknown(io::Error::last_os_error()));
    }
    // SAFETY: fd is newly opened and owned here.
    let mut file = unsafe { File::from_raw_fd(fd) };
    if let Err(error) = crate::osutil::lock_file(&file, true, false) {
        return if error.kind() == io::ErrorKind::WouldBlock {
            Err(IntentError::Busy)
        } else {
            Err(IntentError::Unknown(error))
        };
    }
    let result = (|| {
        let meta = file.metadata().map_err(IntentError::Unknown)?;
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o7177 != 0
            || meta.nlink() != 1
        {
            return Err(IntentError::Unsafe);
        }
        if meta.len() > MAX_LOG_BYTES as u64 {
            return Err(IntentError::Full);
        }
        file.seek(SeekFrom::Start(0))
            .map_err(IntentError::Unknown)?;
        let mut input = Vec::new();
        (&mut file)
            .take(MAX_LOG_BYTES as u64 + 1)
            .read_to_end(&mut input)
            .map_err(IntentError::Unknown)?;
        let events = parse_log(&input)?;
        let existing = events.get(event).copied();
        let already = match (existing, state) {
            (None, State::Intent) => false,
            (None, _) => return Err(IntentError::Conflict),
            (Some(_), State::Intent) => true,
            (Some(State::Intent), _) => false,
            (Some(previous), next) if previous == next => true,
            (Some(_), _) => return Err(IntentError::Conflict),
        };
        if !already {
            let mut line = serde_json::to_vec(&Record {
                version: 1,
                event: event.to_owned(),
                state,
            })
            .map_err(|_| IntentError::Corrupt)?;
            line.push(b'\n');
            if line.len() > MAX_LINE_BYTES || input.len() + line.len() > MAX_LOG_BYTES {
                return Err(IntentError::Full);
            }
            file.write_all(&line).map_err(IntentError::Unknown)?;
        }
        // Re-sync even on a retry: the previous write may have preceded a crash
        // or a failed sync, and must not be assumed durable.
        file.sync_all().map_err(IntentError::Unknown)?;
        dir.sync_all().map_err(IntentError::Unknown)?;
        Ok(())
    })();
    crate::osutil::unlock_file(&file);
    result
}

#[cfg(not(unix))]
pub(crate) fn append(_directory: &Path, _event: &str, _state: State) -> Result<(), IntentError> {
    Err(IntentError::Unknown(io::Error::new(
        io::ErrorKind::Unsupported,
        "secure local intent log unavailable",
    )))
}

/// The denominator is only persisted intents. A timeout receipt proves local
/// delivery; an acknowledgement alone does not. Conflicting evidence is unknown.
pub(crate) fn report_json(
    intent_bytes: &[u8],
    health_bytes: &[u8],
) -> Result<serde_json::Value, IntentError> {
    let intents = parse_log(intent_bytes)?;
    // Reuse the receiver's strict bounded parser and cross-record checks before
    // extracting only event IDs and timeout slots. No instance IDs are emitted.
    crate::gap_delivery::report_json(health_bytes).map_err(|_| IntentError::Corrupt)?;
    let mut health = BTreeMap::<String, bool>::new();
    for line in health_bytes.split_inclusive(|b| *b == b'\n') {
        let record: crate::gap_delivery::Record =
            serde_json::from_slice(line).map_err(|_| IntentError::Corrupt)?;
        use std::fmt::Write as _;
        let mut event = String::with_capacity(32);
        for byte in record.event.0 {
            let _ = write!(&mut event, "{byte:02x}");
        }
        let timeout = health.entry(event).or_default();
        *timeout |= record.slot == crate::gap_delivery::Slot::Timeout;
    }
    let mut delivered = 0usize;
    let mut lost = 0usize;
    let mut unknown = 0usize;
    let mut conflicts = 0usize;
    let mut events = Vec::new();
    for (event, state) in &intents {
        let timeout = health.get(event).copied().unwrap_or(false);
        let conflict = timeout && *state == State::Lost;
        let status = if conflict {
            conflicts += 1;
            unknown += 1;
            "unknown"
        } else if timeout {
            delivered += 1;
            "delivered"
        } else if *state == State::Lost {
            lost += 1;
            "lost"
        } else {
            unknown += 1;
            "unknown"
        };
        events.push(serde_json::json!({"event": event, "status": status, "sender_state": state, "receiver_timeout": timeout, "conflict": conflict, "intent": true}));
    }
    let outside: BTreeSet<_> = health
        .keys()
        .filter(|event| !intents.contains_key(*event))
        .collect();
    for event in &outside {
        events.push(serde_json::json!({"event": event, "status": "unknown", "sender_state": null, "receiver_timeout": health[*event], "conflict": false, "intent": false}));
    }
    let total = intents.len();
    Ok(serde_json::json!({
        "schema": "freehand-gap-delivery-report-v1",
        "scope": "persisted_intents_only",
        "events": events,
        "intents": total,
        "delivered": delivered,
        "lost": lost,
        "unknown": unknown,
        "conflicts": conflicts,
        "determinable_denominator": delivered + lost,
        "delivery_loss_rate": if delivered + lost == 0 { None } else { Some(lost as f64 / (delivered + lost) as f64) },
        "determinable_intent_coverage": if total == 0 { None } else { Some((delivered + lost) as f64 / total as f64) },
        "outside_intent": outside.len(),
        "outside_intent_status": "unknown",
        "overall_unknown": null,
        "overall_coverage": null,
        "overall_completeness_unknown": true
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "000102030405060708090a0b0c0d0e0f";
    const B: &str = "101112131415161718191a1b1c1d1e1f";
    const C: &str = "202122232425262728292a2b2c2d2e2f";

    fn line(event: &str, state: State) -> String {
        format!(
            "{}\n",
            serde_json::to_string(&Record {
                version: 1,
                event: event.into(),
                state
            })
            .unwrap()
        )
    }

    fn health(
        event: [u8; 16],
        slot: crate::gap_delivery::Slot,
        state: crate::gap_delivery::State,
    ) -> String {
        let record = crate::gap_delivery::Record {
            version: 1,
            event: crate::gap_delivery::Id(event),
            instance: crate::gap_delivery::Id([99; 16]),
            slot,
            state,
            triggered_at_boot_nanos: None,
        };
        format!("{}\n", serde_json::to_string(&record).unwrap())
    }

    #[cfg(unix)]
    struct PrivateDir(std::path::PathBuf);
    #[cfg(unix)]
    impl PrivateDir {
        fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt;
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "freehand-intent-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }
    #[cfg(unix)]
    impl Drop for PrivateDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    #[cfg(unix)]
    fn persist_retries_and_conflicting_transitions() {
        let dir = PrivateDir::new();
        assert!(matches!(
            append(&dir.0, A, State::Lost),
            Err(IntentError::Conflict)
        ));
        append(&dir.0, A, State::Intent).unwrap();
        append(&dir.0, A, State::Intent).unwrap();
        append(&dir.0, A, State::Lost).unwrap();
        append(&dir.0, A, State::Lost).unwrap();
        append(&dir.0, A, State::Intent).unwrap();
        assert!(matches!(
            append(&dir.0, A, State::Delivered),
            Err(IntentError::Conflict)
        ));
        let contents = std::fs::read(dir.0.join("delivery-intents.jsonl")).unwrap();
        assert_eq!(
            contents,
            format!("{}{}", line(A, State::Intent), line(A, State::Lost)).as_bytes()
        );
        assert_eq!(parse_log(&contents).unwrap()[A], State::Lost);
        assert!(matches!(
            append(&dir.0, &A.to_uppercase(), State::Intent),
            Err(IntentError::Unsafe)
        ));
    }

    #[test]
    #[cfg(unix)]
    fn delivered_retry_after_reopen_is_durable_and_terminal() {
        let dir = PrivateDir::new();
        append(&dir.0, B, State::Intent).unwrap();
        append(&dir.0, B, State::Delivered).unwrap();
        // Each call reopens and rescans, as it would after a process restart.
        append(&dir.0, B, State::Delivered).unwrap();
        assert!(matches!(
            append(&dir.0, B, State::Lost),
            Err(IntentError::Conflict)
        ));
        let contents = std::fs::read(dir.0.join("delivery-intents.jsonl")).unwrap();
        assert_eq!(
            contents,
            format!("{}{}", line(B, State::Intent), line(B, State::Delivered)).as_bytes()
        );
        assert_eq!(parse_log(&contents).unwrap()[B], State::Delivered);
    }

    #[test]
    #[cfg(unix)]
    fn reject_unsafe_directory_symlink_and_hard_link() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = PrivateDir::new();
        let target = dir.0.join("private");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let alias = dir.0.join("alias");
        symlink(&target, &alias).unwrap();
        assert!(append(&alias, A, State::Intent).is_err());
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            append(&target, A, State::Intent),
            Err(IntentError::Unsafe)
        ));
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        append(&target, A, State::Intent).unwrap();
        std::fs::hard_link(
            target.join("delivery-intents.jsonl"),
            dir.0.join("other-link"),
        )
        .unwrap();
        assert!(matches!(
            append(&target, B, State::Intent),
            Err(IntentError::Unsafe)
        ));
    }

    #[test]
    #[cfg(unix)]
    fn reject_unsafe_files_lock_contention_and_corruption() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = PrivateDir::new();
        let file = dir.0.join("delivery-intents.jsonl");
        symlink("/dev/null", &file).unwrap();
        assert!(append(&dir.0, A, State::Intent).is_err());
        std::fs::remove_file(&file).unwrap();
        append(&dir.0, A, State::Intent).unwrap();
        let lock = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        crate::osutil::lock_file(&lock, true, false).unwrap();
        assert!(matches!(
            append(&dir.0, B, State::Intent),
            Err(IntentError::Busy)
        ));
        crate::osutil::unlock_file(&lock);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            append(&dir.0, B, State::Intent),
            Err(IntentError::Unsafe)
        ));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&file, b"{partial").unwrap();
        assert!(matches!(
            append(&dir.0, B, State::Intent),
            Err(IntentError::Corrupt)
        ));
    }

    #[test]
    fn report_reconciles_receipts_without_leaking_instances() {
        use crate::gap_delivery::{Slot, State as HealthState};
        let intent = format!(
            "{}{}{}{}{}",
            line(A, State::Intent),
            line(A, State::Lost),
            line(B, State::Intent),
            line(B, State::Delivered),
            line(C, State::Intent)
        );
        let a = std::array::from_fn(|i| i as u8);
        let b = std::array::from_fn(|i| i as u8 + 16);
        let outside = [77; 16];
        let receipts = format!(
            "{}{}{}",
            health(a, Slot::Timeout, HealthState::Unknown),
            health(b, Slot::Timeout, HealthState::Unknown),
            health(outside, Slot::Baseline, HealthState::Unknown)
        );
        let report = report_json(intent.as_bytes(), receipts.as_bytes()).unwrap();
        assert_eq!(report["intents"], 3);
        assert_eq!(report["delivered"], 1);
        assert_eq!(report["lost"], 0);
        assert_eq!(report["unknown"], 2);
        assert_eq!(report["conflicts"], 1);
        assert_eq!(report["determinable_intent_coverage"], 1.0 / 3.0);
        assert_eq!(report["determinable_denominator"], 1);
        assert_eq!(report["delivery_loss_rate"], 0.0);
        assert_eq!(report["outside_intent"], 1);
        assert!(report["overall_coverage"].is_null());
        assert_eq!(report["events"][0]["status"], "unknown");
        assert_eq!(report["events"][0]["conflict"], true);
        assert_eq!(report["events"][1]["status"], "delivered");
        assert!(!report.to_string().contains("99,99"));
    }

    #[test]
    fn lost_and_ack_without_timeout_are_distinct_and_empty_is_null() {
        use crate::gap_delivery::{Slot, State as HealthState};
        let intent = format!(
            "{}{}{}{}",
            line(A, State::Intent),
            line(A, State::Lost),
            line(B, State::Intent),
            line(B, State::Delivered)
        );
        let b = std::array::from_fn(|i| i as u8 + 16);
        let receipt = health(b, Slot::Baseline, HealthState::ConfirmedHealthy);
        let report = report_json(intent.as_bytes(), receipt.as_bytes()).unwrap();
        assert_eq!(report["lost"], 1);
        assert_eq!(report["unknown"], 1);
        assert_eq!(report["delivered"], 0);
        assert_eq!(report["determinable_intent_coverage"], 0.5);
        assert_eq!(report["delivery_loss_rate"], 1.0);
        let empty = report_json(b"", b"").unwrap();
        assert!(empty["determinable_intent_coverage"].is_null());
        assert!(empty["delivery_loss_rate"].is_null());
    }

    #[test]
    fn corrupt_or_conflicting_logs_fail_closed() {
        let intent = line(A, State::Intent);
        let bad_inputs = ["\n".to_owned(), intent.trim_end().to_owned(), line(&A.to_uppercase(), State::Intent), line(A, State::Lost), format!("{}{}{}", intent, line(A, State::Lost), line(A, State::Delivered)), "{\"version\":1,\"event\":\"000102030405060708090a0b0c0d0e0f\",\"state\":\"intent\",\"extra\":1}\n".to_owned()];
        for bad in bad_inputs {
            assert!(report_json(bad.as_bytes(), b"").is_err());
        }
        assert!(report_json(intent.as_bytes(), b"{}\n").is_err());
        assert!(report_json(intent.as_bytes(), b"{broken").is_err());
        assert!(report_json(&vec![b'x'; MAX_LOG_BYTES + 1], b"").is_err());
        assert!(report_json(b"", &vec![b'x'; MAX_LOG_BYTES + 1]).is_err());
    }
}
