//! Durable, content-free accounting for sampled rereads.
//!
//! The ledger deliberately stores no path, command, output, session text, or
//! timestamp.  A record contains only a random candidate identity, a small
//! closed set of states, read evidence, and window/restart boundaries.
//!
//! A report counts only windows that have an end marker and no duplicate or
//! invalid records.  Its `coverage` numerator is the number of candidates with
//! determinate read evidence (`success` or `failure`); its denominator is the
//! number of candidates in valid closed windows.  `success_rate` uses the
//! number of successful reads over the number of determinate read evidences.
//! Both ratios preserve their integer numerator and denominator and return
//! `None` instead of inventing a value when the denominator is zero.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use ring::rand::{SecureRandom, SystemRandom};
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

const SCHEMA_VERSION: u8 = 1;
const CANDIDATE_BYTES: usize = 16;

/// An opaque, randomly generated identity for one sampled candidate.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CandidateId([u8; CANDIDATE_BYTES]);

impl CandidateId {
    /// Generate an identity using the operating system random source.
    pub fn random() -> Result<Self, LedgerError> {
        let mut bytes = [0; CANDIDATE_BYTES];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| LedgerError::RandomIdentityUnavailable)?;
        Ok(Self(bytes))
    }

    /// Construct an identity from exactly 128 bits supplied by the caller.
    pub const fn from_bytes(bytes: [u8; CANDIDATE_BYTES]) -> Self {
        Self(bytes)
    }

    /// Parse the lowercase or uppercase hexadecimal representation emitted by
    /// [`CandidateId::to_hex`].
    pub fn from_hex(value: &str) -> Result<Self, LedgerError> {
        if value.len() != CANDIDATE_BYTES * 2 {
            return Err(LedgerError::InvalidCandidateId);
        }
        let mut bytes = [0; CANDIDATE_BYTES];
        for (index, pair) in value.as_bytes().chunks(2).enumerate() {
            bytes[index] = (hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?;
        }
        Ok(Self(bytes))
    }

    /// Return the stable, content-free representation used in the ledger.
    pub fn to_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut output = String::with_capacity(CANDIDATE_BYTES * 2);
        for byte in self.0 {
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
        output
    }
}

impl Serialize for CandidateId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for CandidateId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::from_hex(&value).map_err(D::Error::custom)
    }
}

fn hex_nibble(byte: u8) -> Result<u8, LedgerError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(LedgerError::InvalidCandidateId),
    }
}

/// The only read outcomes that can be counted as evidence.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadEvidence {
    /// The reread was observed to succeed.
    Success,
    /// The reread was observed to fail.
    Failure,
    /// An observation exists but cannot establish success or failure.
    Unknown,
}

/// Why a candidate has no trustworthy read result.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LossReason {
    Missing,
    Truncated,
    Restarted,
    Unknown,
}

/// State observed while recovering after a process restart.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartStatus {
    Detected,
    Recovered,
    Unknown,
}

/// Why a report cannot treat every byte of the ledger as a valid observation.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataQuality {
    #[default]
    Complete,
    Incomplete,
    Unknown,
    Corrupt,
}

/// A numerator and denominator kept together to prevent ambiguous rates.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Ratio {
    pub numerator: u64,
    pub denominator: u64,
}

impl Ratio {
    /// Return the ratio only when its denominator is non-zero.
    pub fn value(self) -> Option<f64> {
        (self.denominator != 0).then_some(self.numerator as f64 / self.denominator as f64)
    }
}

/// A conservative aggregate of all valid, closed windows in a ledger.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Report {
    /// Number of windows with a valid end marker and no invalid records.
    pub valid_windows: u64,
    /// Denominator for [`Report::coverage`].
    pub candidates: u64,
    /// Candidates with success or failure evidence.
    pub evidenced: u64,
    pub successes: u64,
    pub failures: u64,
    /// Candidates with an explicit unknown read result.
    pub unknown_evidence: u64,
    /// Candidates whose result was explicitly lost.
    pub lost: u64,
    /// Candidates that had no evidence record before the valid window ended.
    pub missing: u64,
    pub zero_candidate_windows: u64,
    /// Windows discarded because a restart interrupted them.
    pub restarted_windows: u64,
    /// Windows still open at end of file.
    pub unclosed_windows: u64,
    /// Valid JSON records rejected because an identity was repeated.
    pub duplicate_records: u64,
    /// Records with invalid JSON or an unsupported schema/event.
    pub corrupt_records: u64,
    /// Records with valid JSON but an impossible sequence.
    pub invalid_records: u64,
    pub quality: DataQuality,
}

impl Report {
    /// Evidence coverage: `evidenced / candidates`.
    pub fn coverage(&self) -> Ratio {
        Ratio {
            numerator: self.evidenced,
            denominator: self.candidates,
        }
    }

    /// Read success rate: `successes / evidenced`.
    pub fn success_rate(&self) -> Ratio {
        Ratio {
            numerator: self.successes,
            denominator: self.evidenced,
        }
    }
}

/// Errors at the persistence/API boundary.  A damaged ledger is reported by
/// [`RereadLedger::report`] but is never made writable automatically.
#[derive(Debug, Error)]
pub enum LedgerError {
    #[error("ledger I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("ledger JSON failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("the ledger contains corrupt or invalid records and is read-only")]
    ReadOnlyCorrupt,
    #[error("cannot {operation}: {reason}")]
    InvalidState {
        operation: &'static str,
        reason: &'static str,
    },
    #[error("candidate identity must be 32 hexadecimal characters")]
    InvalidCandidateId,
    #[error("the operating system random source is unavailable")]
    RandomIdentityUnavailable,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    WindowStarted,
    Candidate {
        candidate_id: CandidateId,
    },
    ReadEvidence {
        candidate_id: CandidateId,
        outcome: ReadEvidence,
    },
    Loss {
        candidate_id: CandidateId,
        reason: LossReason,
    },
    Restart {
        status: RestartStatus,
    },
    WindowEnded,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Record {
    schema_version: u8,
    #[serde(flatten)]
    event: Event,
}

#[derive(Clone, Copy, Debug)]
enum CandidateState {
    Pending,
    Evidence(ReadEvidence),
    Lost(LossReason),
}

#[derive(Debug)]
struct ActiveWindow {
    candidates: BTreeMap<CandidateId, CandidateState>,
    invalid: bool,
}

#[derive(Debug)]
struct Scan {
    report: Report,
    active: Option<ActiveWindow>,
    writable: bool,
}

impl Default for Scan {
    fn default() -> Self {
        Self {
            report: Report {
                quality: DataQuality::Complete,
                ..Report::default()
            },
            active: None,
            writable: true,
        }
    }
}

/// A durable JSONL ledger.  The path is an operational handle only; it is
/// never serialized into a record or returned in a report.
pub struct RereadLedger {
    path: PathBuf,
    scan: Scan,
}

impl RereadLedger {
    /// Open or create a ledger and recover its durable state.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LedgerError> {
        let path = path.as_ref().to_path_buf();
        OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)?;
        let scan = scan_path(&path)?;
        Ok(Self { path, scan })
    }

    /// Start one sequential sampling window.
    pub fn start_window(&mut self) -> Result<(), LedgerError> {
        self.refresh()?;
        self.ensure_writable()?;
        if self.scan.active.is_some() {
            return Err(LedgerError::InvalidState {
                operation: "start a window",
                reason: "another window is open",
            });
        }
        self.append(Event::WindowStarted)
    }

    /// Add one random candidate to the current window.
    pub fn record_candidate(&mut self, candidate_id: CandidateId) -> Result<(), LedgerError> {
        self.refresh()?;
        self.ensure_active("record a candidate")?;
        if self
            .scan
            .active
            .as_ref()
            .is_some_and(|window| window.candidates.contains_key(&candidate_id))
        {
            return Err(LedgerError::InvalidState {
                operation: "record a candidate",
                reason: "candidate identity is duplicated in this window",
            });
        }
        self.append(Event::Candidate { candidate_id })
    }

    /// Append one observed or explicitly unknown read result.
    pub fn record_read(
        &mut self,
        candidate_id: CandidateId,
        outcome: ReadEvidence,
    ) -> Result<(), LedgerError> {
        self.refresh()?;
        self.ensure_candidate_can_be_completed("record read evidence", candidate_id)?;
        self.append(Event::ReadEvidence {
            candidate_id,
            outcome,
        })
    }

    /// Record that a candidate's read evidence was lost without guessing its
    /// outcome.  A loss contributes to the denominator but not coverage.
    pub fn record_loss(
        &mut self,
        candidate_id: CandidateId,
        reason: LossReason,
    ) -> Result<(), LedgerError> {
        self.refresh()?;
        self.ensure_candidate_can_be_completed("record loss", candidate_id)?;
        self.append(Event::Loss {
            candidate_id,
            reason,
        })
    }

    /// Mark an interrupted observation before beginning a new window.  The
    /// interrupted window is excluded from all numerators and denominators.
    pub fn record_restart(&mut self, status: RestartStatus) -> Result<(), LedgerError> {
        self.refresh()?;
        self.ensure_writable()?;
        self.append(Event::Restart { status })
    }

    /// End the current window.  Only ended, non-duplicate windows are counted.
    pub fn end_window(&mut self) -> Result<(), LedgerError> {
        self.refresh()?;
        self.ensure_active("end a window")?;
        self.append(Event::WindowEnded)
    }

    /// Re-scan the durable file and return a conservative aggregate.
    pub fn report(&mut self) -> Result<Report, LedgerError> {
        self.refresh()?;
        Ok(self.scan.report.clone())
    }

    fn ensure_writable(&self) -> Result<(), LedgerError> {
        if self.scan.writable {
            Ok(())
        } else {
            Err(LedgerError::ReadOnlyCorrupt)
        }
    }

    fn ensure_active(&self, operation: &'static str) -> Result<(), LedgerError> {
        self.ensure_writable()?;
        if self.scan.active.is_some() {
            Ok(())
        } else {
            Err(LedgerError::InvalidState {
                operation,
                reason: "no window is open",
            })
        }
    }

    fn ensure_candidate_can_be_completed(
        &self,
        operation: &'static str,
        candidate_id: CandidateId,
    ) -> Result<(), LedgerError> {
        self.ensure_active(operation)?;
        match self
            .scan
            .active
            .as_ref()
            .and_then(|window| window.candidates.get(&candidate_id))
        {
            Some(CandidateState::Pending) => Ok(()),
            Some(CandidateState::Evidence(_) | CandidateState::Lost(_)) => {
                Err(LedgerError::InvalidState {
                    operation,
                    reason: "candidate already has a result",
                })
            }
            None => Err(LedgerError::InvalidState {
                operation,
                reason: "candidate is not in the open window",
            }),
        }
    }

    fn append(&mut self, event: Event) -> Result<(), LedgerError> {
        self.ensure_writable()?;
        let record = Record {
            schema_version: SCHEMA_VERSION,
            event,
        };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(&line)?;
        file.sync_data()?;
        self.refresh()
    }

    fn refresh(&mut self) -> Result<(), LedgerError> {
        self.scan = scan_path(&self.path)?;
        Ok(())
    }
}

/// Aggregate a ledger without keeping a writable handle open.
pub fn aggregate(path: impl AsRef<Path>) -> Result<Report, LedgerError> {
    Ok(scan_path(path.as_ref())?.report)
}

fn scan_path(path: &Path) -> Result<Scan, LedgerError> {
    let file = File::open(path)?;
    scan_reader(BufReader::new(file))
}

fn scan_reader<R: BufRead>(reader: R) -> Result<Scan, LedgerError> {
    let mut scan = Scan::default();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            mark_corrupt(&mut scan);
            break;
        }
        let record = match serde_json::from_str::<Record>(&line) {
            Ok(record) if record.schema_version == SCHEMA_VERSION => record,
            Ok(_) | Err(_) => {
                mark_corrupt(&mut scan);
                break;
            }
        };
        apply_event(&mut scan, record.event);
        if !scan.writable {
            break;
        }
    }
    if scan.active.is_some() {
        scan.report.unclosed_windows += 1;
        scan.report.quality = if scan.report.quality == DataQuality::Corrupt {
            DataQuality::Corrupt
        } else {
            DataQuality::Incomplete
        };
        // Keep the active window in the recovered state. It is excluded from
        // aggregates because only WindowEnded folds candidate states into the
        // report, but the caller can explicitly record a restart and recover.
    }
    Ok(scan)
}

fn mark_corrupt(scan: &mut Scan) {
    scan.report.corrupt_records += 1;
    scan.report.quality = DataQuality::Corrupt;
    scan.writable = false;
    if scan.active.take().is_some() {
        scan.report.unclosed_windows += 1;
    }
}

fn apply_event(scan: &mut Scan, event: Event) {
    match event {
        Event::WindowStarted => {
            if scan.active.is_some() {
                scan.report.unclosed_windows += 1;
                scan.report.invalid_records += 1;
                scan.report.quality = DataQuality::Unknown;
                scan.writable = false;
            }
            scan.active = Some(ActiveWindow {
                candidates: BTreeMap::new(),
                invalid: false,
            });
        }
        Event::Candidate { candidate_id } => match scan.active.as_mut() {
            Some(window) if window.candidates.contains_key(&candidate_id) => {
                window.invalid = true;
                scan.report.duplicate_records += 1;
                scan.report.quality = DataQuality::Unknown;
                scan.writable = false;
            }
            Some(window) => {
                window
                    .candidates
                    .insert(candidate_id, CandidateState::Pending);
            }
            None => mark_invalid(scan),
        },
        Event::ReadEvidence {
            candidate_id,
            outcome,
        } => apply_completion(scan, candidate_id, CandidateState::Evidence(outcome)),
        Event::Loss {
            candidate_id,
            reason,
        } => apply_completion(scan, candidate_id, CandidateState::Lost(reason)),
        Event::Restart { .. } => {
            if scan.active.take().is_some() {
                scan.report.restarted_windows += 1;
            }
        }
        Event::WindowEnded => {
            let Some(window) = scan.active.take() else {
                mark_invalid(scan);
                return;
            };
            if window.invalid {
                scan.report.quality = DataQuality::Unknown;
                return;
            }
            scan.report.valid_windows += 1;
            if window.candidates.is_empty() {
                scan.report.zero_candidate_windows += 1;
            }
            for state in window.candidates.values() {
                scan.report.candidates += 1;
                match state {
                    CandidateState::Pending => scan.report.missing += 1,
                    CandidateState::Evidence(ReadEvidence::Success) => {
                        scan.report.evidenced += 1;
                        scan.report.successes += 1;
                    }
                    CandidateState::Evidence(ReadEvidence::Failure) => {
                        scan.report.evidenced += 1;
                        scan.report.failures += 1;
                    }
                    CandidateState::Evidence(ReadEvidence::Unknown) => {
                        scan.report.unknown_evidence += 1;
                    }
                    CandidateState::Lost(_) => scan.report.lost += 1,
                }
            }
        }
    }
}

fn apply_completion(scan: &mut Scan, candidate_id: CandidateId, state: CandidateState) {
    let Some(window) = scan.active.as_mut() else {
        mark_invalid(scan);
        return;
    };
    match window.candidates.get_mut(&candidate_id) {
        Some(current @ CandidateState::Pending) => *current = state,
        Some(_) => {
            window.invalid = true;
            scan.report.duplicate_records += 1;
            scan.report.quality = DataQuality::Unknown;
            scan.writable = false;
        }
        None => {
            window.invalid = true;
            scan.report.invalid_records += 1;
            scan.report.quality = DataQuality::Unknown;
            scan.writable = false;
        }
    }
}

fn mark_invalid(scan: &mut Scan) {
    scan.report.invalid_records += 1;
    scan.report.quality = DataQuality::Unknown;
    scan.writable = false;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

    fn path(name: &str) -> PathBuf {
        let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "freehand-reread-ledger-{name}-{}-{suffix}.jsonl",
            std::process::id()
        ))
    }

    fn id(number: u8) -> CandidateId {
        CandidateId::from_bytes([number; CANDIDATE_BYTES])
    }

    fn closed_ledger(name: &str) -> (PathBuf, RereadLedger) {
        let path = path(name);
        let ledger = RereadLedger::open(&path).expect("create ledger");
        (path, ledger)
    }

    #[test]
    fn closed_window_reports_numerators_denominators_and_zero_safe_rates() {
        let (path, mut ledger) = closed_ledger("rates");
        ledger.start_window().unwrap();
        ledger.record_candidate(id(1)).unwrap();
        ledger.record_candidate(id(2)).unwrap();
        ledger.record_candidate(id(3)).unwrap();
        ledger.record_read(id(1), ReadEvidence::Success).unwrap();
        ledger.record_read(id(2), ReadEvidence::Failure).unwrap();
        ledger.record_read(id(3), ReadEvidence::Unknown).unwrap();
        ledger.end_window().unwrap();

        let report = ledger.report().unwrap();
        assert_eq!(report.candidates, 3);
        assert_eq!(report.evidenced, 2);
        assert_eq!(report.successes, 1);
        assert_eq!(report.failures, 1);
        assert_eq!(report.unknown_evidence, 1);
        assert_eq!(
            report.coverage(),
            Ratio {
                numerator: 2,
                denominator: 3
            }
        );
        assert_eq!(report.coverage().value(), Some(2.0 / 3.0));
        assert_eq!(
            report.success_rate(),
            Ratio {
                numerator: 1,
                denominator: 2
            }
        );
        assert_eq!(report.success_rate().value(), Some(0.5));
        drop(ledger);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn zero_candidate_window_does_not_invent_coverage() {
        let (path, mut ledger) = closed_ledger("zero");
        ledger.start_window().unwrap();
        ledger.end_window().unwrap();
        let report = ledger.report().unwrap();
        assert_eq!(report.zero_candidate_windows, 1);
        assert_eq!(report.coverage(), Ratio::default());
        assert_eq!(report.coverage().value(), None);
        assert_eq!(report.success_rate().value(), None);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn unclosed_window_is_excluded_after_reopen_until_restart_is_recorded() {
        let (path, mut ledger) = closed_ledger("restart");
        ledger.start_window().unwrap();
        ledger.record_candidate(id(4)).unwrap();
        ledger.record_read(id(4), ReadEvidence::Success).unwrap();
        drop(ledger);

        let mut recovered = RereadLedger::open(&path).unwrap();
        let before = recovered.report().unwrap();
        assert_eq!((before.candidates, before.unclosed_windows), (0, 1));
        recovered.record_restart(RestartStatus::Detected).unwrap();
        recovered.start_window().unwrap();
        recovered.record_candidate(id(5)).unwrap();
        recovered.record_loss(id(5), LossReason::Restarted).unwrap();
        recovered.end_window().unwrap();
        let after = recovered.report().unwrap();
        assert_eq!((after.valid_windows, after.candidates), (1, 1));
        assert_eq!((after.lost, after.restarted_windows), (1, 1));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn duplicate_identity_discards_the_entire_window() {
        let (path, mut ledger) = closed_ledger("duplicate");
        ledger.start_window().unwrap();
        ledger.record_candidate(id(6)).unwrap();
        // Construct the duplicate at the file boundary to verify recovery is
        // conservative even when a writer from another process got there.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        let duplicate = serde_json::to_vec(&Record {
            schema_version: SCHEMA_VERSION,
            event: Event::Candidate {
                candidate_id: id(6),
            },
        })
        .unwrap();
        file.write_all(&duplicate).unwrap();
        file.write_all(b"\n").unwrap();
        file.sync_data().unwrap();
        drop(file);
        let _ = ledger.report().unwrap();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        let end = serde_json::to_vec(&Record {
            schema_version: SCHEMA_VERSION,
            event: Event::WindowEnded,
        })
        .unwrap();
        file.write_all(&end).unwrap();
        file.write_all(b"\n").unwrap();
        file.sync_data().unwrap();
        drop(file);
        let report = aggregate(&path).unwrap();
        assert_eq!((report.valid_windows, report.candidates), (0, 0));
        assert_eq!(report.duplicate_records, 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn corrupt_record_never_becomes_a_success() {
        let (path, mut ledger) = closed_ledger("corrupt");
        ledger.start_window().unwrap();
        ledger.record_candidate(id(7)).unwrap();
        ledger.record_read(id(7), ReadEvidence::Success).unwrap();
        ledger.end_window().unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"kind\":\"read_evidence\",\"outcome\":\"success\"}\n")
            .unwrap();
        let report = aggregate(&path).unwrap();
        assert_eq!((report.successes, report.candidates), (1, 1));
        assert_eq!(report.corrupt_records, 1);
        assert_eq!(report.quality, DataQuality::Corrupt);
        assert!(ledger.start_window().is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn loss_and_missing_are_not_counted_as_evidence() {
        let (path, mut ledger) = closed_ledger("loss");
        ledger.start_window().unwrap();
        ledger.record_candidate(id(8)).unwrap();
        ledger.record_candidate(id(9)).unwrap();
        ledger.record_loss(id(8), LossReason::Missing).unwrap();
        ledger.end_window().unwrap();
        let report = ledger.report().unwrap();
        assert_eq!((report.candidates, report.lost, report.missing), (2, 1, 1));
        assert_eq!(
            report.coverage(),
            Ratio {
                numerator: 0,
                denominator: 2
            }
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn serialized_records_contain_no_operational_content() {
        let (path, mut ledger) = closed_ledger("shape");
        ledger.start_window().unwrap();
        ledger.record_candidate(id(10)).unwrap();
        ledger.record_read(id(10), ReadEvidence::Failure).unwrap();
        ledger.end_window().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("path"));
        assert!(!text.contains("command"));
        assert!(!text.contains("output"));
        assert!(text.contains("candidate_id"));
        assert!(text.contains("read_evidence"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn random_identity_is_fixed_size_and_round_trips() {
        let identity = CandidateId::random().unwrap();
        let hex = identity.to_hex();
        assert_eq!(hex.len(), 32);
        assert_eq!(CandidateId::from_hex(&hex).unwrap(), identity);
    }
}
