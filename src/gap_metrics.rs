//! Opt-in, best-effort local gap observations. No identifiers or content are stored.
//! Retention/deletion policy is not established; this module never deletes files.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_BYTES: u64 = 1024 * 1024;
// Events contain enums only and are much smaller than this.  The limit also
// bounds work done for a malformed event before it is rejected.
const MAX_LINE_BYTES: usize = 4096;
const MAX_REPORT_BYTES: usize = MAX_BYTES as usize;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AliasFamily {
    Command,
    Timeout,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AliasSource {
    Cmd,
    Script,
    Timeout,
    TimeoutSeconds,
    TimeoutUnderscoreSeconds,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AliasOutcome {
    Equal,
    UnequalDispatched,
    Rejected,
    Unknown,
    Conflict,
    Invalid,
    /// Kept for compatibility with events emitted by older callers.
    CanonicalOverride,
    /// The canonical key was present alongside an alias.  This is distinct
    /// from Conflict, which means multiple aliases were supplied.
    CanonicalPresent,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AliasEvent {
    pub(crate) family: AliasFamily,
    pub(crate) source: AliasSource,
    pub(crate) outcome: AliasOutcome,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Observation {
    Yes,
    No,
    Unknown,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Delivery {
    NotSent,
    Unknown,
    Sent,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutputEvent {
    pub(crate) byte_cap: Observation,
    pub(crate) char_truncated: Observation,
    pub(crate) judge_omitted: Observation,
    pub(crate) delivery: Delivery,
}

/// Operating system at the timeout trigger; no process identity is retained.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TimeoutPlatform {
    Linux,
    Windows,
    Other,
}

/// Cleanup is intentionally not inferred by the timeout recorder.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CleanupStatus {
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TimeoutEvent {
    pub(crate) platform: TimeoutPlatform,
    pub(crate) cleanup_status: CleanupStatus,
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "kind",
    content = "event",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Event {
    Alias(AliasEvent),
    Output(OutputEvent),
    Timeout(TimeoutEvent),
    HttpResponse(HttpResponseEvent),
}

/// An HTTP response was observed by the client. This is not model delivery,
/// request inclusion, successful completion, or acknowledgement of any result.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct HttpResponseEvent {
    pub(crate) status_class: HttpStatusClass,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HttpStatusClass {
    Informational,
    Success,
    Redirect,
    ClientError,
    ServerError,
    Other,
}
impl HttpResponseEvent {
    pub(crate) fn observed(status: u16) -> Self {
        let status_class = match status {
            100..=199 => HttpStatusClass::Informational,
            200..=299 => HttpStatusClass::Success,
            300..=399 => HttpStatusClass::Redirect,
            400..=499 => HttpStatusClass::ClientError,
            500..=599 => HttpStatusClass::ServerError,
            _ => HttpStatusClass::Other,
        };
        Self { status_class }
    }
}

/// A disabled instance performs no filesystem access. Failures are deliberately
/// not observable by the tool caller; reports must always label completeness unknown.
pub(crate) struct GapMetrics {
    path: Option<PathBuf>,
    stopped: Mutex<bool>,
}
impl GapMetrics {
    pub(crate) fn from_env() -> Self {
        Self::from_path(std::env::var_os("FREEHAND_GAP_METRICS_FILE").map(PathBuf::from))
    }
    fn from_path(path: Option<PathBuf>) -> Self {
        Self {
            path: path.filter(|p| p.is_absolute()),
            stopped: Mutex::new(false),
        }
    }
    pub(crate) fn enabled(&self) -> bool {
        self.path.is_some()
    }
    pub(crate) fn record_alias(&self, event: AliasEvent) {
        self.record(Event::Alias(event));
    }
    pub(crate) fn record_output(&self, event: OutputEvent) {
        self.record(Event::Output(event));
    }
    pub(crate) fn record_timeout(&self, event: TimeoutEvent) {
        self.record(Event::Timeout(event));
    }
    pub(crate) fn record_http_response(&self, event: HttpResponseEvent) {
        self.record(Event::HttpResponse(event));
    }
    fn record(&self, event: Event) {
        let Some(path) = &self.path else { return };
        let Ok(mut stopped) = self.stopped.try_lock() else {
            return;
        };
        if *stopped {
            return;
        }
        let Ok(mut line) = serde_json::to_vec(&event) else {
            *stopped = true;
            return;
        };
        line.push(b'\n');
        if line.len() > MAX_LINE_BYTES {
            *stopped = true;
            return;
        }
        if let Err(error) = append(path, &line) {
            // Contention drops this event only; a later event may succeed.
            if error.kind() != std::io::ErrorKind::WouldBlock {
                *stopped = true;
            }
        }
    }
}

/// Optional, separate pseudonymous stream. An ID names one creation attempt,
/// not immutable bytes: other writers may modify the file at any time.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct ArchiveGeneration([u8; 16]);

impl ArchiveGeneration {
    pub(crate) fn new() -> Option<Self> {
        use ring::rand::SecureRandom;
        let mut bytes = [0; 16];
        ring::rand::SystemRandom::new().fill(&mut bytes).ok()?;
        Some(Self(bytes))
    }
}

#[derive(Serialize)]
struct ArchiveGenerationEvent {
    version: u8,
    kind: &'static str,
    generation: ArchiveGeneration,
    output: OutputEvent,
    /// This event does not establish a stable archive or a read observation.
    immutable: Observation,
}

/// Aggregate the separate archive stream without exposing pseudonymous IDs.
/// Counts are recorded lines, not unique files or evidence of a reread.
pub(crate) fn archive_report_json(jsonl: &str) -> serde_json::Value {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct EventV1 {
        version: u8,
        kind: String,
        generation: ArchiveGeneration,
        output: OutputEvent,
        immutable: Observation,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CaptureV1 {
        version: u8,
        kind: String,
        event_id: ArchiveGeneration,
        snapshot_id: String,
        output: OutputEvent,
        source_stability: Observation,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ReadV1 {
        version: u8,
        kind: String,
        event_id: ArchiveGeneration,
        snapshot_id: Option<String>,
        outcome: SnapshotReadOutcome,
    }
    fn valid_snapshot_id(id: &str) -> bool {
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
    let mut end = jsonl.len().min(MAX_REPORT_BYTES);
    while !jsonl.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = end < jsonl.len();
    let mut observed = 0u64;
    let mut corrupt = 0u64;
    let mut bytes = 0u64;
    let mut chars = 0u64;
    let mut judge = 0u64;
    let mut delivery_unknown = 0u64;
    let mut snapshot_captures = 0u64;
    let mut snapshot_read_success = 0u64;
    let mut snapshot_read_rejected = 0u64;
    for line in jsonl[..end].split_inclusive('\n') {
        if !line.ends_with('\n') || line.len() > MAX_LINE_BYTES {
            corrupt += 1;
            continue;
        }
        match serde_json::from_str::<EventV1>(line) {
            Ok(event)
                if event.version == 1
                    && event.kind == "archive_generation"
                    && event.immutable == Observation::Unknown
                    && event.output.delivery == Delivery::Unknown =>
            {
                let _ = event.generation;
                observed += 1;
                bytes += u64::from(event.output.byte_cap == Observation::Yes);
                chars += u64::from(event.output.char_truncated == Observation::Yes);
                judge += u64::from(event.output.judge_omitted == Observation::Yes);
                delivery_unknown += 1;
            }
            _ => {
                if let Ok(event) = serde_json::from_str::<CaptureV1>(line) {
                    if event.version == 1
                        && event.kind == "snapshot_capture"
                        && valid_snapshot_id(&event.snapshot_id)
                        && event.source_stability == Observation::Unknown
                        && event.output.delivery == Delivery::Unknown
                    {
                        let _ = event.event_id;
                        snapshot_captures += 1;
                        continue;
                    }
                }
                if let Ok(event) = serde_json::from_str::<ReadV1>(line) {
                    let valid_id = event.snapshot_id.as_deref().is_some_and(valid_snapshot_id);
                    if event.version == 1
                        && event.kind == "snapshot_read"
                        && ((event.outcome == SnapshotReadOutcome::Success && valid_id)
                            || (event.outcome == SnapshotReadOutcome::Rejected
                                && event.snapshot_id.is_none()))
                    {
                        let _ = event.event_id;
                        match event.outcome {
                            SnapshotReadOutcome::Success => snapshot_read_success += 1,
                            SnapshotReadOutcome::Rejected => snapshot_read_rejected += 1,
                        }
                        continue;
                    }
                }
                corrupt += 1;
            }
        }
    }
    serde_json::json!({
        "scope": "recorded_archive_and_snapshot_events_only",
        "observed_events": observed,
        "byte_cap_yes": bytes,
        "char_truncated_yes": chars,
        "judge_omitted_yes": judge,
        "delivery_unknown": delivery_unknown,
        "snapshot_captures_observed": snapshot_captures,
        "snapshot_read_successes_observed": snapshot_read_success,
        "snapshot_read_rejections_observed": snapshot_read_rejected,
        "corrupt_lines": corrupt,
        "input_truncated": truncated,
        "global_completeness_unknown": true,
        "production_reread_rate": null,
        "service_health_rate": null,
    })
}

#[derive(Serialize)]
struct SnapshotCaptureEvent<'a> {
    version: u8,
    kind: &'static str,
    event_id: ArchiveGeneration,
    snapshot_id: &'a str,
    output: OutputEvent,
    source_stability: Observation,
}

#[derive(Serialize)]
struct SnapshotReadEvent<'a> {
    version: u8,
    kind: &'static str,
    event_id: ArchiveGeneration,
    snapshot_id: Option<&'a str>,
    outcome: SnapshotReadOutcome,
}
#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SnapshotReadOutcome {
    Success,
    Rejected,
}

pub(crate) struct ArchiveMetrics {
    path: Option<PathBuf>,
}
impl ArchiveMetrics {
    pub(crate) fn from_env() -> Self {
        let path = std::env::var_os("FREEHAND_GAP_ARCHIVE_FILE").map(PathBuf::from);
        let legacy = std::env::var_os("FREEHAND_GAP_METRICS_FILE").map(PathBuf::from);
        Self::from_paths(path, legacy)
    }
    fn from_paths(path: Option<PathBuf>, legacy: Option<PathBuf>) -> Self {
        // Separate basenames are required. This also rejects aliases such as
        // /a/events and /a/./events; append rejects hard links and symlinks.
        let path = path.filter(|p| {
            p.is_absolute() && legacy.as_ref().and_then(|l| l.file_name()) != p.file_name()
        });
        Self { path }
    }
    pub(crate) fn enabled(&self) -> bool {
        self.path.is_some()
    }
    fn append_event(&self, event: &impl Serialize) {
        let Some(path) = &self.path else { return };
        let Ok(mut line) = serde_json::to_vec(event) else {
            return;
        };
        line.push(b'\n');
        if line.len() <= MAX_LINE_BYTES {
            let _ = append(path, &line);
        }
    }
    pub(crate) fn record_snapshot(&self, id: &str, output: OutputEvent) {
        let Some(event_id) = ArchiveGeneration::new() else {
            return;
        };
        self.append_event(&SnapshotCaptureEvent {
            version: 1,
            kind: "snapshot_capture",
            event_id,
            snapshot_id: id,
            output,
            source_stability: Observation::Unknown,
        });
    }
    pub(crate) fn record_snapshot_read(&self, id: Option<&str>, outcome: SnapshotReadOutcome) {
        if !self.enabled() {
            return;
        }
        let Some(event_id) = ArchiveGeneration::new() else {
            return;
        };
        // Never persist arbitrary tool arguments, even on rejected attempts.
        let id = id.filter(|id| {
            id.len() == 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        self.append_event(&SnapshotReadEvent {
            version: 1,
            kind: "snapshot_read",
            event_id,
            snapshot_id: id,
            outcome,
        });
    }
    pub(crate) fn record(&self, generation: ArchiveGeneration, output: OutputEvent) {
        let Some(path) = &self.path else { return };
        let event = ArchiveGenerationEvent {
            version: 1,
            kind: "archive_generation",
            generation,
            output,
            immutable: Observation::Unknown,
        };
        let Ok(mut line) = serde_json::to_vec(&event) else {
            return;
        };
        line.push(b'\n');
        if line.len() <= MAX_LINE_BYTES {
            let _ = append(path, &line);
        }
    }
}

#[cfg(unix)]
fn append(path: &Path, line: &[u8]) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Error, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    // Resolve each directory by descriptor, never following symlinks. Reject
    // dot components rather than attempting to interpret their meaning.
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "absolute path required",
        ));
    }
    let parts: Vec<_> = components.collect();
    if parts.is_empty() || parts.iter().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(Error::new(ErrorKind::InvalidInput, "invalid metrics path"));
    }
    let root = unsafe {
        libc::open(
            c"/".as_ptr().cast(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root < 0 {
        return Err(Error::last_os_error());
    }
    let mut dir = unsafe { File::from_raw_fd(root) };
    for part in &parts[..parts.len() - 1] {
        let Component::Normal(name) = part else {
            unreachable!()
        };
        let name = CString::new(name.as_bytes())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid path"))?;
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
            return Err(Error::last_os_error());
        }
        let next = unsafe { File::from_raw_fd(fd) };
        let md = next.metadata()?;
        // A sticky system directory such as /tmp is safe as an ancestor: the
        // final private directory is still opened by descriptor and every
        // component rejects symlinks.  Writable non-sticky ancestors are not.
        let writable_by_others = md.mode() & 0o022 != 0;
        let sticky = md.mode() & 0o1000 != 0;
        if writable_by_others && !sticky {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "unsafe metrics ancestor",
            ));
        }
        // Reject special permission bits on a directory owned by this user;
        // they do not provide any benefit for an append-only local file.
        if md.uid() == unsafe { libc::geteuid() } && md.mode() & 0o7000 != 0 && !sticky {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "unsafe metrics ancestor",
            ));
        }
        dir = next;
    }
    let md = dir.metadata()?;
    if md.uid() != unsafe { libc::geteuid() } || md.mode() & 0o0077 != 0 {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "unsafe metrics directory",
        ));
    }
    let Component::Normal(name) = parts[parts.len() - 1] else {
        unreachable!()
    };
    let name = CString::new(name.as_bytes())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid path"))?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY
                | libc::O_APPEND
                | libc::O_CREAT
                | libc::O_NOFOLLOW
                | libc::O_CLOEXEC
                | libc::O_NONBLOCK,
            0o600,
        )
    };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(Error::last_os_error());
    }
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o7177 != 0
        || metadata.nlink() != 1
    {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "unsafe metrics file",
        ));
    }
    if metadata
        .len()
        .checked_add(line.len() as u64)
        .is_none_or(|n| n > MAX_BYTES)
    {
        return Err(Error::other("metrics file full"));
    }
    // One write keeps a bounded JSONL event whole when several processes
    // append concurrently.  Do not retry: this path is deliberately best
    // effort and must never turn a transient filesystem condition into a wait.
    let written = unsafe { libc::write(fd, line.as_ptr().cast(), line.len()) };
    if written < 0 {
        return Err(Error::last_os_error());
    }
    if written as usize != line.len() {
        return Err(Error::new(ErrorKind::WriteZero, "short metrics write"));
    }
    Ok(())
}
#[cfg(not(unix))]
fn append(_path: &Path, _line: &[u8]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "secure metrics storage unavailable",
    ))
}

/// Counts apply only to parsed, recorded events, not to all calls.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub(crate) struct AliasCounts {
    pub(crate) equal: u64,
    pub(crate) unequal_dispatched: u64,
    pub(crate) rejected: u64,
    pub(crate) unknown: u64,
    pub(crate) conflict: u64,
    pub(crate) invalid: u64,
    pub(crate) canonical_override: u64,
    pub(crate) canonical_present: u64,
}
impl AliasCounts {
    pub(crate) fn denominator(&self) -> u64 {
        self.equal + self.unequal_dispatched
    }
    /// None means N/A, not zero percent.
    pub(crate) fn failure_rate(&self) -> Option<f64> {
        let denominator = self.denominator();
        (denominator != 0).then_some(self.unequal_dispatched as f64 / denominator as f64)
    }
    pub(crate) fn recorded(&self) -> u64 {
        self.denominator()
            + self.rejected
            + self.unknown
            + self.conflict
            + self.invalid
            + self.canonical_override
            + self.canonical_present
    }
    /// Number of parsed events in this observation sample.  It is the
    /// denominator for coverage, while `denominator` is only valid comparisons.
    pub(crate) fn sample_denominator(&self) -> u64 {
        self.recorded()
    }
    /// Compatibility spelling for report consumers.
    pub(crate) fn observation_denominator(&self) -> u64 {
        self.sample_denominator()
    }
    /// Unknown comparison outcomes in the observation sample.
    pub(crate) fn unknown_count(&self) -> u64 {
        self.unknown
    }
    /// Total canonical-key-present observations, including the legacy spelling.
    pub(crate) fn canonical_present_count(&self) -> u64 {
        self.canonical_override + self.canonical_present
    }
    /// Fraction of recorded alias events with a known comparison.
    pub(crate) fn coverage(&self) -> Option<f64> {
        let total = self.recorded();
        (total != 0).then(|| self.denominator() as f64 / total as f64)
    }
    fn add(&mut self, outcome: AliasOutcome) {
        *match outcome {
            AliasOutcome::Equal => &mut self.equal,
            AliasOutcome::UnequalDispatched => &mut self.unequal_dispatched,
            AliasOutcome::Rejected => &mut self.rejected,
            AliasOutcome::Unknown => &mut self.unknown,
            AliasOutcome::Conflict => &mut self.conflict,
            AliasOutcome::Invalid => &mut self.invalid,
            AliasOutcome::CanonicalOverride => &mut self.canonical_override,
            AliasOutcome::CanonicalPresent => &mut self.canonical_present,
        } += 1;
    }
}
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub(crate) struct ObservationCounts {
    pub(crate) yes: u64,
    pub(crate) no: u64,
    pub(crate) unknown: u64,
}
impl ObservationCounts {
    fn add(&mut self, v: Observation) {
        *match v {
            Observation::Yes => &mut self.yes,
            Observation::No => &mut self.no,
            Observation::Unknown => &mut self.unknown,
        } += 1;
    }
}
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub(crate) struct TimeoutCounts {
    pub(crate) triggered: u64,
    pub(crate) linux: u64,
    pub(crate) windows: u64,
    pub(crate) other: u64,
    pub(crate) cleanup_unknown: u64,
}
impl TimeoutCounts {
    fn add(&mut self, event: TimeoutEvent) {
        self.triggered += 1;
        match event.platform {
            TimeoutPlatform::Linux => self.linux += 1,
            TimeoutPlatform::Windows => self.windows += 1,
            TimeoutPlatform::Other => self.other += 1,
        }
        match event.cleanup_status {
            CleanupStatus::Unknown => self.cleanup_unknown += 1,
        }
    }
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub(crate) struct OutputCounts {
    pub(crate) total: u64,
    /// Recorded results with either confirmed byte or character truncation, counted once.
    pub(crate) truncated_total: u64,
    pub(crate) byte_cap: ObservationCounts,
    pub(crate) char_truncated: ObservationCounts,
    pub(crate) judge_omitted: ObservationCounts,
    pub(crate) sent: u64,
    pub(crate) not_sent: u64,
    pub(crate) delivery_unknown: u64,
    /// Confirmed sent with at least one confirmed byte/character truncation.
    pub(crate) candidates: u64,
    /// Potential candidates whose delivery or truncation status is unknown.
    pub(crate) candidate_unknown: u64,
    /// No read observation exists in this phase: every confirmed candidate is unknown.
    pub(crate) reread_unknown: u64,
}
impl OutputCounts {
    /// Number of stored output observations, including observations whose
    /// delivery or truncation state is unknown.
    pub(crate) fn observation_sample_denominator(&self) -> u64 {
        self.total
    }
    /// Compatibility spelling for report consumers.
    pub(crate) fn observation_denominator(&self) -> u64 {
        self.observation_sample_denominator()
    }
    /// Unknown dimensions in the stored output sample.  This is intentionally
    /// a dimension count, not an inferred event count.
    pub(crate) fn unknown_observations(&self) -> u64 {
        self.byte_cap.unknown
            + self.char_truncated.unknown
            + self.judge_omitted.unknown
            + self.delivery_unknown
    }
    /// Compatibility spelling for report consumers.
    pub(crate) fn unknown_count(&self) -> u64 {
        self.unknown_observations()
    }
}
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct GapReport {
    pub(crate) command: AliasCounts,
    pub(crate) timeout: AliasCounts,
    pub(crate) cmd: AliasCounts,
    pub(crate) script: AliasCounts,
    pub(crate) timeout_source: AliasCounts,
    pub(crate) timeout_seconds: AliasCounts,
    pub(crate) timeout_underscore_seconds: AliasCounts,
    pub(crate) output: OutputCounts,
    pub(crate) timeouts: TimeoutCounts,
    pub(crate) http_responses_observed: u64,
    pub(crate) corrupt_lines: u64,
    /// The input was larger than the bounded report reader accepted.
    pub(crate) input_truncated: bool,
    /// Number of complete input lines that were not examined after the bound.
    pub(crate) globally_missing_lines: u64,
    /// Always true: loss, absent producers, full files and crashes are not measurable here.
    pub(crate) global_completeness_unknown: bool,
    /// Additive explicit name for the unquantifiable events missing from the
    /// stored sample; retained separately from per-event `unknown` outcomes.
    pub(crate) global_missing_unknown: bool,
}
impl Default for GapReport {
    fn default() -> Self {
        Self {
            command: AliasCounts::default(),
            timeout: AliasCounts::default(),
            cmd: AliasCounts::default(),
            script: AliasCounts::default(),
            timeout_source: AliasCounts::default(),
            timeout_seconds: AliasCounts::default(),
            timeout_underscore_seconds: AliasCounts::default(),
            output: OutputCounts::default(),
            timeouts: TimeoutCounts::default(),
            http_responses_observed: 0,
            corrupt_lines: 0,
            input_truncated: false,
            globally_missing_lines: 0,
            global_completeness_unknown: true,
            global_missing_unknown: true,
        }
    }
}
/// Serialize the pure, recorded-events-only report for a read-only CLI.
/// A null rate or coverage means its denominator is zero, not zero percent.
pub(crate) fn report_json(jsonl: &str) -> serde_json::Value {
    let r = report(jsonl);
    let summary = |c: &AliasCounts| {
        serde_json::json!({
            "counts": c, "valid_denominator": c.denominator(),
            "observation_sample_denominator": c.sample_denominator(),
            "observation_denominator": c.observation_denominator(),
            "failure_rate": c.failure_rate(), "comparison_coverage": c.coverage(),
            "recorded": c.recorded(), "unknown": c.unknown_count(),
            "canonical_present": c.canonical_present_count()
        })
    };
    let mut output = serde_json::to_value(&r.output).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(fields) = output.as_object_mut() {
        fields.insert(
            "observation_sample_denominator".into(),
            serde_json::json!(r.output.observation_sample_denominator()),
        );
        fields.insert(
            "observation_denominator".into(),
            serde_json::json!(r.output.observation_denominator()),
        );
        fields.insert(
            "unknown_observations".into(),
            serde_json::json!(r.output.unknown_observations()),
        );
        fields.insert(
            "unknown".into(),
            serde_json::json!(r.output.unknown_count()),
        );
    }
    serde_json::json!({
        "global_completeness_unknown": r.global_completeness_unknown,
        "global_missing_unknown": r.global_missing_unknown,
        "corrupt_lines": r.corrupt_lines,
        "input_truncated": r.input_truncated,
        "globally_missing_lines": r.globally_missing_lines,
        "alias_by_family": { "command": summary(&r.command), "timeout": summary(&r.timeout) },
        "alias_by_source": { "cmd": summary(&r.cmd), "script": summary(&r.script),
            "timeout": summary(&r.timeout_source), "timeout_seconds": summary(&r.timeout_seconds),
            "timeout_underscore_seconds": summary(&r.timeout_underscore_seconds) },
        "output": output,
        "http_responses_observed": r.http_responses_observed,
        "timeouts": {
            "triggered": r.timeouts.triggered,
            "by_platform": { "linux": r.timeouts.linux, "windows": r.timeouts.windows, "other": r.timeouts.other },
            "cleanup_status": { "unknown": r.timeouts.cleanup_unknown }
        }
    })
}

/// Pure JSONL aggregation; no inference of missing events or archive reads.
pub(crate) fn report(jsonl: &str) -> GapReport {
    let mut r = GapReport {
        global_completeness_unknown: true,
        global_missing_unknown: true,
        ..GapReport::default()
    };
    // Stored files are bounded, and a bounded reader prevents a caller from
    // turning this pure reporting helper into an unbounded parser.
    let (input, truncated) = if jsonl.len() > MAX_REPORT_BYTES {
        let mut end = MAX_REPORT_BYTES;
        while end > 0 && !jsonl.is_char_boundary(end) {
            end -= 1;
        }
        (&jsonl[..end], true)
    } else {
        (jsonl, false)
    };
    r.input_truncated = truncated;
    for line in input.split_inclusive('\n') {
        // An unterminated tail could be a partial append, even when it parses;
        // oversized lines are rejected before deserialization as well.
        if !line.ends_with('\n') || line.len() > MAX_LINE_BYTES {
            r.corrupt_lines += 1;
            continue;
        }
        match serde_json::from_str::<Event>(line) {
            Ok(Event::Alias(e))
                if matches!(
                    (e.family, e.source),
                    (AliasFamily::Command, AliasSource::Cmd | AliasSource::Script)
                        | (
                            AliasFamily::Timeout,
                            AliasSource::Timeout
                                | AliasSource::TimeoutSeconds
                                | AliasSource::TimeoutUnderscoreSeconds
                        )
                ) =>
            {
                match e.family {
                    AliasFamily::Command => &mut r.command,
                    AliasFamily::Timeout => &mut r.timeout,
                }
                .add(e.outcome);
                match e.source {
                    AliasSource::Cmd => &mut r.cmd,
                    AliasSource::Script => &mut r.script,
                    AliasSource::Timeout => &mut r.timeout_source,
                    AliasSource::TimeoutSeconds => &mut r.timeout_seconds,
                    AliasSource::TimeoutUnderscoreSeconds => &mut r.timeout_underscore_seconds,
                }
                .add(e.outcome);
            }
            Ok(Event::Timeout(e)) => r.timeouts.add(e),
            Ok(Event::HttpResponse(_)) => r.http_responses_observed += 1,
            Ok(Event::Output(e)) => {
                let o = &mut r.output;
                o.total += 1;
                o.byte_cap.add(e.byte_cap);
                o.char_truncated.add(e.char_truncated);
                o.judge_omitted.add(e.judge_omitted);
                match e.delivery {
                    Delivery::Sent => o.sent += 1,
                    Delivery::NotSent => o.not_sent += 1,
                    Delivery::Unknown => o.delivery_unknown += 1,
                }
                let trunc = e.byte_cap == Observation::Yes || e.char_truncated == Observation::Yes;
                if trunc {
                    o.truncated_total += 1;
                }
                let possible = trunc
                    || e.byte_cap == Observation::Unknown
                    || e.char_truncated == Observation::Unknown;
                if e.delivery == Delivery::Sent && trunc {
                    o.candidates += 1;
                    o.reread_unknown += 1;
                } else if e.delivery != Delivery::NotSent && possible {
                    o.candidate_unknown += 1;
                }
            }
            _ => r.corrupt_lines += 1,
        }
    }
    if truncated {
        // The tail may be a partial line; count it as one unexamined/lost
        // observation rather than pretending its contents were observed.
        r.globally_missing_lines = jsonl[input.len()..]
            .split_inclusive('\n')
            .filter(|line| !line.is_empty())
            .count() as u64;
        r.global_missing_unknown = true;
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "freehand-gap-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&p).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self(p)
        }
        fn file(&self) -> PathBuf {
            self.0.join("metrics")
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn alias(outcome: AliasOutcome) -> AliasEvent {
        AliasEvent {
            family: AliasFamily::Command,
            source: AliasSource::Cmd,
            outcome,
        }
    }
    fn output(
        byte_cap: Observation,
        char_truncated: Observation,
        delivery: Delivery,
    ) -> OutputEvent {
        OutputEvent {
            byte_cap,
            char_truncated,
            judge_omitted: Observation::Unknown,
            delivery,
        }
    }
    #[cfg(unix)]
    #[test]
    fn archive_events_are_separate_random_and_content_free() {
        let t = TempDir::new();
        let old = t.file();
        assert!(!ArchiveMetrics::from_paths(Some(old.clone()), Some(old.clone())).enabled());
        let alias = t.0.join(".").join("metrics");
        assert!(!ArchiveMetrics::from_paths(Some(alias), Some(old)).enabled());
        assert!(!ArchiveMetrics::from_paths(Some(PathBuf::from("relative")), None).enabled());
        let path = t.0.join("archives");
        let m = ArchiveMetrics::from_paths(Some(path.clone()), None);
        let first = ArchiveGeneration::new().unwrap();
        let second = ArchiveGeneration::new().unwrap();
        let event = output(Observation::Yes, Observation::No, Delivery::Unknown);
        m.record(first, event);
        m.record(second, event);
        let text = fs::read_to_string(path).unwrap();
        let events: Vec<serde_json::Value> = text
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(events.len(), 2);
        assert_ne!(events[0]["generation"], events[1]["generation"]);
        assert_eq!(events[0]["generation"].as_array().unwrap().len(), 16);
        assert_eq!(events[0]["immutable"], "unknown");
        assert_eq!(events[0]["output"]["delivery"], "unknown");
        assert!(!text.contains(t.0.to_str().unwrap()));
    }

    #[test]
    fn disabled_and_relative_paths_do_nothing() {
        GapMetrics::from_path(None).record_alias(alias(AliasOutcome::Equal));
        assert!(GapMetrics::from_path(Some(PathBuf::from("relative")))
            .path
            .is_none());
    }
    #[cfg(unix)]
    #[test]
    fn writes_only_typed_values_and_reports_counts() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new();
        let path = t.file();
        let m = GapMetrics::from_path(Some(path.clone()));
        m.record_alias(alias(AliasOutcome::Equal));
        m.record_alias(alias(AliasOutcome::UnequalDispatched));
        m.record_output(output(Observation::Yes, Observation::Yes, Delivery::Sent));
        m.record_output(output(
            Observation::Unknown,
            Observation::No,
            Delivery::Unknown,
        ));
        let text = fs::read_to_string(&path).unwrap();
        for sentinel in [
            "PRIVATE_COMMAND_SENTINEL",
            "PRIVATE_OUTPUT_SENTINEL",
            "PRIVATE_ID_SENTINEL",
            t.0.to_str().unwrap(),
        ] {
            assert!(!text.contains(sentinel));
        }
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let r = report(&text);
        assert_eq!(r.command.denominator(), 2);
        assert_eq!(r.command.failure_rate(), Some(0.5));
        assert_eq!(r.output.total, 2);
        assert_eq!(r.output.truncated_total, 1);
        assert_eq!(r.output.byte_cap.yes, 1);
        assert_eq!(r.output.char_truncated.yes, 1);
        assert_eq!(r.output.judge_omitted.unknown, 2);
        assert_eq!(r.output.candidates, 1);
        assert_eq!(r.output.reread_unknown, 1);
        assert_eq!(r.output.candidate_unknown, 1);
        assert_eq!(r.output.delivery_unknown, 1);
        assert!(r.global_completeness_unknown);
        assert_eq!(r.corrupt_lines, 0);
    }
    #[cfg(unix)]
    #[test]
    fn records_bash_timeout_without_raw_details_and_reports_it_separately() {
        let t = TempDir::new();
        let path = t.file();
        let metrics = GapMetrics::from_path(Some(path.clone()));
        metrics.record_timeout(TimeoutEvent {
            platform: TimeoutPlatform::Linux,
            cleanup_status: CleanupStatus::Unknown,
        });

        let text = fs::read_to_string(path).unwrap();
        assert_eq!(
            text,
            "{\"kind\":\"timeout\",\"event\":{\"platform\":\"linux\",\"cleanup_status\":\"unknown\"}}\n"
        );
        for raw in ["echo secret", "/private/path", "pid=1234"] {
            assert!(!text.contains(raw));
        }

        let r = report(&text);
        assert_eq!(r.timeouts.triggered, 1);
        assert_eq!(r.timeouts.linux, 1);
        assert_eq!(r.timeouts.cleanup_unknown, 1);
        assert_eq!(r.command.recorded(), 0);
        assert_eq!(r.output.total, 0);
        let json = report_json(&text);
        assert_eq!(json["timeouts"]["triggered"], 1);
        assert_eq!(json["timeouts"]["by_platform"]["linux"], 1);
        assert_eq!(json["timeouts"]["cleanup_status"]["unknown"], 1);
        assert!(json["timeouts"]["failure_rate"].is_null());
    }

    #[test]
    fn reports_unknown_zero_denominator_and_corruption() {
        let r = report(concat!(
            "{\"kind\":\"alias\",\"event\":{\"family\":\"timeout\",\"source\":\"timeout_seconds\",\"outcome\":\"rejected\"}}\n",
            "{\"kind\":\"alias\",\"event\":{\"family\":\"timeout\",\"source\":\"timeout\",\"outcome\":\"unknown\"}}\n",
            "{\"kind\":\"alias\",\"event\":{\"family\":\"timeout\",\"source\":\"timeout\",\"outcome\":\"invalid\"}}\n",
            "{\"kind\":\"alias\",\"event\":{\"family\":\"timeout\",\"source\":\"timeout\",\"outcome\":\"conflict\"}}\n",
            "{\"kind\":\"alias\",\"event\":{\"family\":\"timeout\",\"source\":\"cmd\",\"outcome\":\"equal\"}}\n",
            "{broken\n"));
        assert_eq!(r.timeout.denominator(), 0);
        assert_eq!(r.timeout.failure_rate(), None);
        assert_eq!(
            (
                r.timeout.rejected,
                r.timeout.unknown,
                r.timeout.invalid,
                r.timeout.conflict
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(r.corrupt_lines, 2);
        assert!(r.global_completeness_unknown);
        assert_eq!(report("").command.failure_rate(), None);
        assert_eq!(report("{\"kind\":\"output\"}").corrupt_lines, 1);
        assert!(GapReport::default().global_completeness_unknown);
    }
    #[cfg(unix)]
    #[test]
    fn rejects_symlink_permissions_nonregular_and_full() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let t = TempDir::new();
        let path = t.file();
        let target = t.0.join("target");
        fs::write(&target, "sentinel").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &path).unwrap();
        GapMetrics::from_path(Some(path.clone())).record_alias(alias(AliasOutcome::Equal));
        assert_eq!(fs::read_to_string(&target).unwrap(), "sentinel");
        fs::remove_file(&path).unwrap();
        fs::write(&path, "sentinel").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        GapMetrics::from_path(Some(path.clone())).record_alias(alias(AliasOutcome::Equal));
        assert_eq!(fs::read_to_string(&path).unwrap(), "sentinel");
        fs::remove_file(&path).unwrap();
        GapMetrics::from_path(Some(t.0.clone())).record_alias(alias(AliasOutcome::Equal));
        fs::write(&path, vec![b'x'; MAX_BYTES as usize]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let m = GapMetrics::from_path(Some(path.clone()));
        m.record_alias(alias(AliasOutcome::Equal));
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_BYTES);
        assert!(*m.stopped.lock().unwrap());
    }
    #[cfg(unix)]
    #[test]
    fn concurrent_instances_append_whole_lines() {
        let t = TempDir::new();
        let path = t.file();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let p = path.clone();
                std::thread::spawn(move || {
                    let m = GapMetrics::from_path(Some(p));
                    for _ in 0..50 {
                        m.record_alias(alias(AliasOutcome::Equal));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let r = report(&fs::read_to_string(path).unwrap());
        assert!(r.command.equal > 0 && r.command.equal <= 200);
        assert_eq!(r.corrupt_lines, 0);
    }
    #[test]
    fn source_breakdown_and_json_keep_unknowns_separate() {
        let text = concat!(
            "{\"kind\":\"alias\",\"event\":{\"family\":\"command\",\"source\":\"cmd\",\"outcome\":\"canonical_override\"}}\n",
            "{\"kind\":\"alias\",\"event\":{\"family\":\"command\",\"source\":\"script\",\"outcome\":\"equal\"}}\n",
            "{\"kind\":\"alias\",\"event\":{\"family\":\"command\",\"source\":\"cmd\",\"outcome\":\"conflict\"}}\n",
            "{\"kind\":\"alias\",\"event\":{\"family\":\"command\",\"source\":\"cmd\",\"outcome\":\"equal\",\"raw_id\":\"secret\"}}\n"
        );
        let r = report(text);
        assert_eq!(
            (r.command.canonical_override, r.cmd.conflict, r.script.equal),
            (1, 1, 1)
        );
        assert_eq!(r.cmd.failure_rate(), None);
        assert_eq!(r.command.coverage(), Some(1.0 / 3.0));
        assert_eq!(r.corrupt_lines, 1);
        let j = report_json(text);
        assert!(j["alias_by_source"]["cmd"]["failure_rate"].is_null());
        assert_eq!(j["alias_by_source"]["script"]["recorded"], 1);
        assert!(report_json("")["alias_by_family"]["command"]["comparison_coverage"].is_null());
    }
    #[test]
    fn canonical_presence_conflict_and_sample_denominator_are_distinct() {
        let text = concat!(
            "{\"kind\":\"alias\",\"event\":{\"family\":\"command\",\"source\":\"cmd\",\"outcome\":\"canonical_present\"}}\n",
            "{\"kind\":\"alias\",\"event\":{\"family\":\"command\",\"source\":\"script\",\"outcome\":\"conflict\"}}\n",
            "{\"kind\":\"alias\",\"event\":{\"family\":\"command\",\"source\":\"cmd\",\"outcome\":\"unknown\"}}\n"
        );
        let r = report(text);
        assert_eq!(r.command.sample_denominator(), 3);
        assert_eq!(r.command.denominator(), 0);
        assert_eq!(r.command.canonical_present, 1);
        assert_eq!(r.command.conflict, 1);
        assert_eq!(r.command.unknown_count(), 1);
        assert_eq!(r.cmd.canonical_present_count(), 1);
        assert_eq!(r.script.conflict, 1);
        let json = report_json(text);
        assert_eq!(
            json["alias_by_family"]["command"]["observation_sample_denominator"],
            3
        );
        assert_eq!(json["alias_by_family"]["command"]["unknown"], 1);
        assert_eq!(json["alias_by_family"]["command"]["canonical_present"], 1);
    }

    #[test]
    fn bounded_report_marks_input_loss_without_parsing_a_partial_line() {
        let mut text = String::with_capacity(MAX_REPORT_BYTES + 8);
        text.push_str("{broken\n");
        text.extend(std::iter::repeat_n('x', MAX_REPORT_BYTES + 1));
        let r = report(&text);
        assert!(r.input_truncated);
        assert!(r.global_missing_unknown);
        assert!(r.corrupt_lines >= 2);
        assert_eq!(report_json(&text)["input_truncated"], true);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_hardlinks_parent_symlinks_and_public_directories() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let t = TempDir::new();
        let target = t.0.join("target");
        fs::write(&target, "sentinel").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&target, t.file()).unwrap();
        GapMetrics::from_path(Some(t.file())).record_alias(alias(AliasOutcome::Equal));
        assert_eq!(fs::read_to_string(&target).unwrap(), "sentinel");
        let link = t.0.join("link");
        symlink(&t.0, &link).unwrap();
        GapMetrics::from_path(Some(link.join("new"))).record_alias(alias(AliasOutcome::Equal));
        assert!(!t.0.join("new").exists());
        let public = t.0.join("public");
        fs::create_dir(&public).unwrap();
        fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
        GapMetrics::from_path(Some(public.join("new"))).record_alias(alias(AliasOutcome::Equal));
        assert!(!public.join("new").exists());
    }
    #[cfg(unix)]
    #[test]
    fn busy_lock_drops_event_without_waiting_and_allows_retry() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new();
        let path = t.file();
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert_eq!(
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let m = GapMetrics::from_path(Some(path.clone()));
        let start = std::time::Instant::now();
        m.record_alias(alias(AliasOutcome::Equal));
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        drop(f);
        m.record_alias(alias(AliasOutcome::Equal));
        assert_eq!(report(&fs::read_to_string(path).unwrap()).command.equal, 1);
    }
}
