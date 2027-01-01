//! Conservative, bounded summaries of the opt-in production read streams.
//! Anonymous closed-window records can attest delivery, but do not cover every
//! read mechanism. Nothing from the input is copied to output.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::Path;

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CANDIDATES: usize = 4096;
const WINDOW_MS: u64 = 600_000;
type Id = [u8; 16];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: String,
    seq: u64,
    payload: Payload,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Payload {
    StreamStart,
    Observation { event: Event },
    ObservationDropped { total: u64 },
    StreamEnd { dropped: u64, open_windows: u64 },
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Fact {
    Yes,
    No,
    Unknown,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Delivery {
    Unknown,
    Sent,
    NotSent,
}
#[derive(Deserialize, Serialize, PartialEq, Eq)]
enum Source {
    ControlledSnapshot,
    LiteralCat,
    BashUnobserved,
}
#[derive(Deserialize, Serialize, PartialEq, Eq)]
enum Outcome {
    Success,
    Failure,
    Unknown,
}
#[derive(Deserialize, Serialize)]
enum Reason {
    NextUser,
    Deadline,
    SessionEnd,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Candidate {
        id: Id,
        at_ms: u64,
        byte_cap: Fact,
        char_truncated: Fact,
        #[serde(rename = "judge_omitted")]
        _judge_omitted: Fact,
        delivery: Delivery,
    },
    CandidateClosed {
        at_ms: u64,
        duration_ms: u64,
        byte_cap: Fact,
        char_truncated: Fact,
        #[serde(rename = "judge_omitted")]
        _judge_omitted: Fact,
        delivery: Delivery,
        controlled_success: bool,
        #[serde(default = "coverage_unknown_by_default")]
        read_coverage_unknown: bool,
        reason: Reason,
    },
    Read {
        #[serde(deserialize_with = "required_option")]
        candidate: Option<Id>,
        at_ms: u64,
        source: Source,
        outcome: Outcome,
    },
    WindowEnd {
        candidate: Id,
        at_ms: u64,
        reason: Reason,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct V2Record {
    schema: String,
    stream_id: String,
    segment: u64,
    seq: u64,
    payload: V2Payload,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum V2Payload {
    SegmentStart,
    SegmentEnd,
    StreamStart,
    Observation { event: Event },
    ObservationDropped { total: u64 },
    StreamEnd { dropped: u64, open_windows: u64 },
}

// Old records did not carry coverage evidence; absence cannot prove coverage.
fn coverage_unknown_by_default() -> bool {
    true
}

// Serde normally treats a missing Option field as null; the writer always
// emits the field, so absence is a damaged record, not an uncorrelated read.
fn required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

struct Candidate {
    id: Option<Id>,
    start: u64,
    end: bool,
    success: bool,
    definite_truncation: bool,
    delivery_sent: bool,
    read_coverage_unknown: bool,
}
#[derive(Default)]
struct Stream {
    candidates: Vec<Candidate>,
    valid: bool,
    has_end: bool,
    dropped: bool,
}

// Preserve recognizable candidates even if another record is corrupt, but
// never turn evidence from a corrupt or incomplete stream into a conclusion.
fn parse(bytes: &[u8]) -> Stream {
    let mut stream = Stream {
        valid: true,
        ..Stream::default()
    };
    let mut by_id = HashMap::<Id, usize>::new();
    let mut last_time = None;
    let mut last_drop = 0u64;
    let mut saw_start = false;
    if bytes.is_empty() || !bytes.ends_with(b"\n") {
        stream.valid = false;
    }
    for (seq, line) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        let record: Record = match serde_json::from_slice(line) {
            Ok(record) => record,
            Err(_) => {
                stream.valid = false;
                continue;
            }
        };
        if record.schema != "freehand-read-observation-v1"
            || record.seq != seq as u64
            || stream.has_end
        {
            stream.valid = false;
        }
        match record.payload {
            Payload::StreamStart => {
                if seq != 0 || saw_start {
                    stream.valid = false;
                }
                saw_start = true;
            }
            Payload::ObservationDropped { total } => {
                if !saw_start || total != last_drop.saturating_add(1) || total == 0 {
                    stream.valid = false;
                }
                last_drop = total;
                stream.dropped = true;
            }
            Payload::StreamEnd {
                dropped,
                open_windows,
            } => {
                if !saw_start
                    || dropped != last_drop
                    || open_windows != stream.candidates.iter().filter(|c| !c.end).count() as u64
                {
                    stream.valid = false;
                }
                stream.dropped |= dropped != 0;
                stream.has_end = true;
            }
            Payload::Observation { event } => {
                if !saw_start {
                    stream.valid = false;
                }
                let time = match &event {
                    Event::Candidate { at_ms, .. }
                    | Event::CandidateClosed { at_ms, .. }
                    | Event::Read { at_ms, .. }
                    | Event::WindowEnd { at_ms, .. } => *at_ms,
                };
                if last_time.is_some_and(|t| time < t) {
                    stream.valid = false;
                }
                last_time = Some(time);
                match event {
                    Event::Candidate {
                        id,
                        at_ms,
                        byte_cap,
                        char_truncated,
                        _judge_omitted: _,
                        delivery,
                    } => {
                        if (byte_cap == Fact::No && char_truncated == Fact::No)
                            || !matches!(delivery, Delivery::Unknown)
                        {
                            stream.valid = false;
                        }
                        if stream.candidates.len() >= MAX_CANDIDATES || by_id.contains_key(&id) {
                            stream.valid = false;
                        } else {
                            by_id.insert(id, stream.candidates.len());
                            stream.candidates.push(Candidate {
                                id: Some(id),
                                start: at_ms,
                                end: false,
                                success: false,
                                definite_truncation: byte_cap == Fact::Yes
                                    || char_truncated == Fact::Yes,
                                delivery_sent: false,
                                read_coverage_unknown: false,
                            });
                        }
                    }
                    Event::CandidateClosed {
                        at_ms,
                        duration_ms,
                        byte_cap,
                        char_truncated,
                        _judge_omitted: _,
                        delivery,
                        controlled_success,
                        read_coverage_unknown,
                        reason,
                    } => {
                        let valid_duration = match reason {
                            Reason::Deadline => duration_ms == WINDOW_MS,
                            Reason::NextUser | Reason::SessionEnd => duration_ms < WINDOW_MS,
                        };
                        if !valid_duration
                            || duration_ms > at_ms
                            || (byte_cap == Fact::No && char_truncated == Fact::No)
                            || matches!(delivery, Delivery::NotSent)
                            || stream.candidates.len() >= MAX_CANDIDATES
                        {
                            stream.valid = false;
                        } else {
                            stream.candidates.push(Candidate {
                                id: None,
                                start: at_ms - duration_ms,
                                end: true,
                                success: controlled_success,
                                definite_truncation: byte_cap == Fact::Yes
                                    || char_truncated == Fact::Yes,
                                delivery_sent: matches!(delivery, Delivery::Sent),
                                read_coverage_unknown,
                            });
                        }
                    }
                    Event::Read {
                        candidate,
                        at_ms,
                        source,
                        outcome,
                    } => {
                        if source != Source::ControlledSnapshot
                            && (candidate.is_some() || outcome != Outcome::Unknown)
                        {
                            stream.valid = false;
                        }
                        if let Some(id) = candidate {
                            if let Some(&index) = by_id.get(&id) {
                                let c = &mut stream.candidates[index];
                                if c.end
                                    || at_ms < c.start
                                    || at_ms >= c.start.saturating_add(WINDOW_MS)
                                {
                                    stream.valid = false;
                                } else if source == Source::ControlledSnapshot
                                    && outcome == Outcome::Success
                                {
                                    c.success = true;
                                }
                            } else {
                                stream.valid = false;
                            }
                        }
                    }
                    Event::WindowEnd {
                        candidate,
                        at_ms,
                        reason,
                    } => {
                        if let Some(&index) = by_id.get(&candidate) {
                            let c = &mut stream.candidates[index];
                            let deadline = c.start.saturating_add(WINDOW_MS);
                            let time_valid = match reason {
                                Reason::Deadline => at_ms == deadline,
                                Reason::NextUser | Reason::SessionEnd => {
                                    at_ms >= c.start && at_ms < deadline
                                }
                            };
                            if c.end || !time_valid {
                                stream.valid = false;
                            }
                            c.end = true;
                        } else {
                            stream.valid = false;
                        }
                    }
                }
            }
        }
    }
    stream.valid &= saw_start && stream.has_end;
    stream
}

fn stream_name(name: &std::ffi::OsStr) -> Option<bool> {
    #[cfg(unix)]
    if name.to_str().is_none() {
        use std::os::unix::ffi::OsStrExt;
        return name
            .as_bytes()
            .starts_with(b"read-observation-")
            .then_some(false);
    }
    let name = name.to_str()?;
    if !name.starts_with("read-observation-") {
        return None;
    }
    let id = name
        .strip_prefix("read-observation-")
        .and_then(|s| s.strip_suffix(".jsonl"));
    Some(id.is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }))
}

fn v2_segment_name(name: &std::ffi::OsStr) -> Option<(String, u64)> {
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStrExt;
        std::str::from_utf8(name.as_bytes()).ok()?.to_owned()
    };
    #[cfg(not(unix))]
    let name = name.to_str()?.to_owned();
    let rest = name
        .strip_prefix("read-observation-")?
        .strip_suffix(".jsonl")?;
    let (id, segment) = rest.split_once('-')?;
    if id.len() != 32
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || segment.len() != 20
        || !segment.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((id.to_owned(), segment.parse().ok()?))
}

// V2 segments carry a stream-wide sequence and explicit segment boundaries.
// Normalize only after proving the chain is complete; a missing or active
// segment makes the resulting logical stream invalid, never a no-read result.
fn parse_v2_segments(stream_id: &str, mut parts: Vec<(u64, Vec<u8>)>) -> Stream {
    parts.sort_by_key(|(segment, _)| *segment);
    let mut payloads = Vec::<Value>::new();
    let mut expected_segment = 0u64;
    let mut expected_seq = 0u64;
    let mut valid = true;

    for (position, (segment, bytes)) in parts.iter().enumerate() {
        if *segment != expected_segment || bytes.is_empty() || !bytes.ends_with(b"\n") {
            valid = false;
        }
        let mut segment_payloads = Vec::<Value>::new();
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            let record: V2Record = match serde_json::from_slice(line) {
                Ok(record) => record,
                Err(_) => {
                    valid = false;
                    continue;
                }
            };
            if record.schema != "freehand-read-observation-v2"
                || record.stream_id != stream_id
                || record.segment != *segment
                || record.seq != expected_seq
            {
                valid = false;
            }
            expected_seq = match expected_seq.checked_add(1) {
                Some(next) => next,
                None => {
                    valid = false;
                    continue;
                }
            };
            let Ok(payload) = serde_json::to_value(record.payload) else {
                valid = false;
                continue;
            };
            segment_payloads.push(payload);
        }
        let first_kind = segment_payloads
            .first()
            .and_then(|p| p.get("kind"))
            .and_then(Value::as_str);
        let last_kind = segment_payloads
            .last()
            .and_then(|p| p.get("kind"))
            .and_then(Value::as_str);
        if first_kind != Some("segment_start")
            || (position + 1 < parts.len() && last_kind != Some("segment_end"))
            || (position + 1 == parts.len() && last_kind != Some("stream_end"))
        {
            valid = false;
        }
        let segment_len = segment_payloads.len();
        for (index, payload) in segment_payloads.into_iter().enumerate() {
            let kind = payload.get("kind").and_then(Value::as_str);
            let last = index + 1 == segment_len;
            if (kind == Some("segment_start") && index != 0)
                || (kind == Some("segment_end") && !last)
                || (kind == Some("stream_end") && (!last || position + 1 < parts.len()))
            {
                valid = false;
            }
            if !matches!(kind, Some("segment_start" | "segment_end")) {
                payloads.push(payload);
            }
        }
        expected_segment = expected_segment.saturating_add(1);
    }

    let mut normalized = Vec::new();
    for (seq, payload) in payloads.into_iter().enumerate() {
        normalized.push(json!({
            "schema": "freehand-read-observation-v1",
            "seq": seq,
            "payload": payload,
        }));
    }
    let bytes = normalized
        .into_iter()
        .filter_map(|record| serde_json::to_vec(&record).ok())
        .flat_map(|mut line| {
            line.push(b'\n');
            line
        })
        .collect::<Vec<_>>();
    let mut parsed = parse(&bytes);
    parsed.valid &= valid;
    parsed
}

fn read_file(path: &Path) -> Option<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if fs::symlink_metadata(path).ok()?.file_type().is_symlink() {
        return None;
    }
    let file: File = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    Some(bytes)
}

/// A directory cannot prove that absent streams were ever written. The
/// coverage below is solely a descriptive classification of discovered IDs.
pub(crate) fn report_json(directory: &Path) -> Value {
    let mut streams = Vec::<Stream>::new();
    let mut v2_parts = BTreeMap::<String, Vec<(u64, Vec<u8>)>>::new();
    let mut v2_invalid = HashSet::<String>::new();
    let mut unavailable = 0usize;
    let mut listing_complete = true;
    let mut total_bytes = 0u64;
    match fs::read_dir(directory) {
        Err(_) => listing_complete = false,
        Ok(entries) => {
            for (index, entry) in entries.enumerate() {
                if index >= MAX_ENTRIES {
                    listing_complete = false;
                    break;
                }
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => {
                        listing_complete = false;
                        continue;
                    }
                };
                let v2_name = v2_segment_name(&entry.file_name());
                if v2_name.is_none() {
                    match stream_name(&entry.file_name()) {
                        None => continue,
                        Some(false) => {
                            unavailable += 1;
                            continue;
                        }
                        Some(true) => {}
                    }
                }
                match read_file(&entry.path()) {
                    Some(bytes) => {
                        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                        if total_bytes > MAX_TOTAL_BYTES {
                            listing_complete = false;
                            unavailable += 1;
                            break;
                        }
                        if let Some((id, segment)) = v2_name {
                            v2_parts.entry(id).or_default().push((segment, bytes));
                        } else {
                            streams.push(parse(&bytes));
                        }
                    }
                    None => {
                        if let Some((id, _)) = v2_name {
                            v2_invalid.insert(id);
                        }
                        unavailable += 1;
                    }
                }
            }
        }
    }
    let mut v2_ids: HashSet<String> = v2_parts.keys().cloned().collect();
    v2_ids.extend(v2_invalid.iter().cloned());
    for stream_id in v2_ids {
        let mut stream =
            parse_v2_segments(&stream_id, v2_parts.remove(&stream_id).unwrap_or_default());
        if v2_invalid.contains(&stream_id) {
            stream.valid = false;
        }
        streams.push(stream);
    }
    // Candidate IDs are generated randomly per observer; reuse across files
    // makes both streams ambiguous, including otherwise valid observations.
    let mut owners = HashMap::<Id, usize>::new();
    let mut duplicate_streams = HashSet::<usize>::new();
    for (index, stream) in streams.iter().enumerate() {
        for c in &stream.candidates {
            if let Some(id) = c.id {
                if let Some(previous) = owners.insert(id, index) {
                    duplicate_streams.insert(previous);
                    duplicate_streams.insert(index);
                }
            }
        }
    }
    let mut discovered = 0usize;
    let mut definite = 0usize;
    let mut success = 0usize;
    let mut delivered = 0usize;
    let mut eligible = 0usize;
    let mut unknown = 0usize;
    let mut incomplete = unavailable;
    for (index, stream) in streams.iter().enumerate() {
        let good = stream.valid
            && !stream.dropped
            && !duplicate_streams.contains(&index)
            && stream.candidates.iter().all(|c| c.end);
        if !good || stream.candidates.iter().any(|c| !c.end) {
            incomplete += 1;
        }
        for c in &stream.candidates {
            discovered += 1;
            definite += usize::from(good && c.definite_truncation);
            delivered += usize::from(good && c.delivery_sent);
            let is_eligible = good
                && c.end
                && c.delivery_sent
                && c.definite_truncation
                && !c.read_coverage_unknown;
            eligible += usize::from(is_eligible);
            if is_eligible && c.success {
                success += 1;
            } else if !is_eligible {
                unknown += 1;
            }
        }
    }
    let coverage = if discovered == 0 || incomplete != 0 || !listing_complete {
        None
    } else {
        Some(success as f64 / discovered as f64)
    };
    json!({
        "schema": "freehand-read-report-v1",
        "scope": "discovered_local_read_observation_streams_only",
        "production_reread_rate": null,
        // Arbitrary bash is not covered. Even a confirmed delivery and observed
        // controlled success do not establish adequate read coverage.
        "determinable_reread_rate": (eligible > 0).then_some(success as f64 / eligible as f64),
        "determinable_reread_numerator": success,
        "determinable_reread_denominator": eligible,
        "determinable_reread_coverage": if discovered == 0 || incomplete != 0 || !listing_complete { None } else { Some(eligible as f64 / discovered as f64) },
        "determinable_reread_coverage_definition": "determinable eligible candidates / discovered candidates; null when discovery or evidence is incomplete or no candidates exist; not population coverage",
        "determinable_reread_unknown_candidates": discovered.saturating_sub(eligible),
        "determinable_reread_rate_definition": "verified reread candidates / determinable eligible candidates; eligibility requires confirmed delivery, definite truncation, a complete window and adequate read coverage; ordinary bash coverage is not established, so the denominator is zero and the rate is null",
        "overall_coverage": null,
        "directory_listing_complete": listing_complete,
        "streams_discovered": streams.len() + unavailable,
        "streams_incomplete_or_unknown": incomplete,
        "candidates_discovered": discovered,
        "candidates_definitely_truncated": definite,
        "candidates_truncation_unknown": discovered - definite,
        "delivery_confirmed_candidates": delivered,
        "delivery_eligibility_unknown_candidates": discovered - delivered,
        "controlled_success_candidates": success,
        "unknown_candidates": unknown,
        "determinable_coverage": coverage,
        "determinable_coverage_definition": "candidates with determinable observed controlled success / discovered candidate records; null for incomplete stream discovery or evidence; not delivery or production eligibility coverage, overall_coverage, or read-mechanism coverage",
        "limitations": "Unconfirmed delivery is unknown; arbitrary bash and missing streams are not covered. No observed success does not prove no reread. Corrupt, dropped or unfinished evidence is unknown. Counts can omit lost records and are not population estimates."
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(payloads: &[Value]) -> Vec<u8> {
        payloads
            .iter()
            .enumerate()
            .map(|(seq, payload)| {
                format!(
                    "{}\n",
                    json!({"schema":"freehand-read-observation-v1", "seq":seq, "payload":payload})
                )
            })
            .collect::<String>()
            .into_bytes()
    }

    fn candidate() -> Value {
        json!({"kind":"observation", "event":{"kind":"candidate", "id":[1,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0], "at_ms":0,
            "byte_cap":"yes", "char_truncated":"no", "judge_omitted":"no", "delivery":"unknown"}})
    }
    fn id() -> Value {
        json!([1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    }
    fn start() -> Value {
        json!({"kind":"stream_start"})
    }
    fn end() -> Value {
        json!({"kind":"stream_end", "dropped":0, "open_windows":0})
    }
    fn window() -> Value {
        json!({"kind":"observation", "event":{"kind":"window_end", "candidate":id(), "at_ms":2, "reason":"SessionEnd"}})
    }
    fn read() -> Value {
        json!({"kind":"observation", "event":{"kind":"read", "candidate":id(), "at_ms":1, "source":"ControlledSnapshot", "outcome":"Success"}})
    }

    #[test]
    fn anonymous_closed_candidates_are_reported_conservatively() {
        let closed = |delivery: &str, success: bool, at_ms: u64| {
            json!({"kind":"observation", "event":{
                "kind":"candidate_closed", "at_ms":at_ms, "duration_ms":1,
                "byte_cap":"yes", "char_truncated":"no", "judge_omitted":"no",
                "delivery":delivery, "controlled_success":success, "read_coverage_unknown":false, "reason":"NextUser"
            }})
        };
        let bytes = records(&[
            start(),
            closed("sent", true, 2),
            closed("sent", false, 3),
            closed("unknown", true, 4),
            end(),
        ]);
        let stream = parse(&bytes);
        assert!(stream.valid);
        assert!(stream.candidates[0].delivery_sent);
        assert!(stream.candidates[1].delivery_sent);
        assert!(!stream.candidates[2].delivery_sent);
        assert!(stream.candidates.iter().all(|c| c.id.is_none()));
        let dir =
            std::env::temp_dir().join(format!("freehand-read-report-anon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("read-observation-00000000000000000000000000000000.jsonl"),
            &bytes,
        )
        .unwrap();
        let report = report_json(&dir);
        assert_eq!(report["candidates_discovered"], 3);
        assert_eq!(report["delivery_confirmed_candidates"], 2);
        assert_eq!(report["delivery_eligibility_unknown_candidates"], 1);
        assert_eq!(report["determinable_reread_numerator"], 1);
        assert_eq!(report["determinable_reread_denominator"], 2);
        assert_eq!(report["determinable_reread_rate"], 0.5);
        assert_eq!(report["determinable_reread_unknown_candidates"], 1);
        assert!(report["production_reread_rate"].is_null());
        let mut bad = closed("sent", true, 5);
        bad["event"]["candidate"] = json!(vec![0u8; 16]);
        assert!(!parse(&records(&[start(), bad, end()])).valid);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_closed_candidate_without_coverage_is_unknown() {
        let closed = json!({"kind":"observation", "event": {
            "kind":"candidate_closed", "at_ms":2, "duration_ms":1,
            "byte_cap":"yes", "char_truncated":"no", "judge_omitted":"no",
            "delivery":"sent", "controlled_success":true, "reason":"NextUser"
        }});
        let parsed = parse(&records(&[start(), closed, end()]));
        assert!(parsed.valid);
        assert!(parsed.candidates[0].read_coverage_unknown);
    }

    #[test]
    fn restart_without_stream_end_keeps_confirmed_candidate_unknown() {
        let dir = std::env::temp_dir().join(format!(
            "freehand-read-report-restart-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = records(&[
            start(),
            json!({
                "kind":"observation", "event": {
                    "kind":"candidate_closed", "at_ms":2, "duration_ms":1,
                    "byte_cap":"yes", "char_truncated":"no", "judge_omitted":"no",
                    "delivery":"sent", "controlled_success":false, "reason":"NextUser"
                }
            }),
        ]);
        std::fs::write(
            dir.join("read-observation-00000000000000000000000000000000.jsonl"),
            bytes,
        )
        .unwrap();
        let report = report_json(&dir);
        assert_eq!(report["candidates_discovered"], 1);
        assert_eq!(report["determinable_reread_numerator"], 0);
        assert_eq!(report["determinable_reread_denominator"], 0);
        assert_eq!(report["determinable_reread_unknown_candidates"], 1);
        assert!(report["determinable_reread_rate"].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn v2_records(stream_id: &str, segment: u64, start_seq: u64, payloads: &[Value]) -> Vec<u8> {
        payloads
            .iter()
            .enumerate()
            .map(|(offset, payload)| {
                format!(
                    "{}\n",
                    json!({
                        "schema":"freehand-read-observation-v2",
                        "stream_id":stream_id,
                        "segment":segment,
                        "seq":start_seq + offset as u64,
                        "payload":payload
                    })
                )
            })
            .collect::<String>()
            .into_bytes()
    }

    fn closed_payload(delivery: &str, success: bool, at_ms: u64) -> Value {
        json!({"kind":"candidate_closed", "at_ms":at_ms, "duration_ms":1,
            "byte_cap":"yes", "char_truncated":"no", "judge_omitted":"no",
            "delivery":delivery, "controlled_success":success, "read_coverage_unknown":false, "reason":"NextUser"})
    }

    fn v2_test_report(case: &str, bytes: &[u8], unreadable_segment: bool) -> Value {
        let dir = std::env::temp_dir().join(format!(
            "freehand-read-report-v2-adversarial-{}-{case}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let stream_id = "0123456789abcdef0123456789abcdef";
        let name = |segment: u64| format!("read-observation-{stream_id}-{segment:020}.jsonl");
        std::fs::write(dir.join(name(0)), bytes).unwrap();
        #[cfg(unix)]
        if unreadable_segment {
            std::os::unix::fs::symlink(dir.join(name(0)), dir.join(name(1))).unwrap();
        }
        #[cfg(not(unix))]
        assert!(!unreadable_segment);
        let report = report_json(&dir);
        std::fs::remove_dir_all(dir).unwrap();
        report
    }

    fn v2_adversarial_baseline() -> String {
        String::from_utf8(v2_records(
            "0123456789abcdef0123456789abcdef",
            0,
            0,
            &[
                json!({"kind":"segment_start"}),
                start(),
                json!({"kind":"observation", "event":closed_payload("sent", true, 2)}),
                json!({"kind":"observation", "event":{"kind":"read", "candidate":null,
                    "at_ms":3, "source":"ControlledSnapshot", "outcome":"Success"}}),
                end(),
            ],
        ))
        .unwrap()
    }

    fn assert_v2_unknown(case: &str, bytes: &str, unreadable_segment: bool) {
        let report = v2_test_report(case, bytes.as_bytes(), unreadable_segment);
        assert_eq!(report["candidates_discovered"], 1, "{case}: {report}");
        assert_eq!(
            report["determinable_reread_denominator"], 0,
            "{case}: {report}"
        );
        assert_eq!(
            report["determinable_reread_numerator"], 0,
            "{case}: {report}"
        );
        assert_eq!(
            report["determinable_reread_unknown_candidates"], 1,
            "{case}: {report}"
        );
        assert!(
            report["determinable_reread_rate"].is_null(),
            "{case}: {report}"
        );
        assert!(
            report["streams_incomplete_or_unknown"].as_u64().unwrap() > 0,
            "{case}: {report}"
        );
    }

    #[test]
    fn v2_malformed_records_do_not_enter_determinable_denominator() {
        let baseline = v2_adversarial_baseline();
        let report = v2_test_report("baseline", baseline.as_bytes(), false);
        assert_eq!(report["determinable_reread_denominator"], 1);
        assert_eq!(report["determinable_reread_numerator"], 1);
        let cases = [
            ("duplicate_outer", "\"seq\":3", "\"seq\":3,\"seq\":3"),
            (
                "duplicate_payload",
                "\"event\":{\"kind\":\"read\"",
                "\"event\":{\"kind\":\"read\"",
            ),
            ("duplicate_event", "\"at_ms\":3", "\"at_ms\":3,\"at_ms\":3"),
            (
                "duplicate_event_kind",
                "\"kind\":\"read\"",
                "\"kind\":\"read\",\"kind\":\"read\"",
            ),
            ("unknown_outer", "\"seq\":3", "\"extra\":1,\"seq\":3"),
            (
                "unknown_payload",
                "\"event\":{\"kind\":\"read\"",
                "\"extra\":1,\"event\":{\"kind\":\"read\"",
            ),
            ("unknown_event", "\"at_ms\":3", "\"extra\":1,\"at_ms\":3"),
            (
                "wrong_stream_id",
                "\"stream_id\":\"0123456789abcdef0123456789abcdef\",\"segment\":0,\"seq\":3",
                "\"stream_id\":\"ffffffffffffffffffffffffffffffff\",\"segment\":0,\"seq\":3",
            ),
            ("wrong_seq", "\"seq\":3", "\"seq\":99"),
        ];
        for (case, from, to) in cases {
            assert!(
                baseline.contains(from),
                "missing replacement for {case}: {baseline}"
            );
            let replacement = if case == "duplicate_payload" {
                // Duplicate the payload's event field without changing the recognized candidate.
                let event = "\"event\":{\"kind\":\"read\",\"candidate\":null,\"at_ms\":3,\"source\":\"ControlledSnapshot\",\"outcome\":\"Success\"}";
                assert!(baseline.contains(event));
                baseline.replacen(event, &format!("{event},{event}"), 1)
            } else {
                baseline.replacen(from, to, 1)
            };
            assert_v2_unknown(case, &replacement, false);
        }
    }

    #[test]
    fn v2_extra_segment_boundaries_do_not_enter_determinable_denominator() {
        let id = "0123456789abcdef0123456789abcdef";
        for kind in ["segment_start", "segment_end"] {
            let bytes = v2_records(
                id,
                0,
                0,
                &[
                    json!({"kind":"segment_start"}),
                    start(),
                    json!({"kind":"observation", "event":closed_payload("sent", true, 2)}),
                    json!({"kind":kind}),
                    end(),
                ],
            );
            assert_v2_unknown(kind, std::str::from_utf8(&bytes).unwrap(), false);
        }
    }

    #[cfg(unix)]
    #[test]
    fn v2_unreadable_same_stream_segment_does_not_enter_determinable_denominator() {
        assert_v2_unknown("symlink", &v2_adversarial_baseline(), true);
    }

    #[test]
    fn v2_segments_join_before_qualification() {
        let dir =
            std::env::temp_dir().join(format!("freehand-read-report-v2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stream_id = "0123456789abcdef0123456789abcdef";
        let first = v2_records(
            stream_id,
            0,
            0,
            &[
                json!({"kind":"segment_start"}),
                start(),
                json!({"kind":"observation", "event":closed_payload("sent", true, 2)}),
                json!({"kind":"segment_end"}),
            ],
        );
        let second = v2_records(stream_id, 1, 4, &[json!({"kind":"segment_start"}), end()]);
        std::fs::write(
            dir.join(format!(
                "read-observation-{stream_id}-00000000000000000000.jsonl"
            )),
            first,
        )
        .unwrap();
        std::fs::write(
            dir.join(format!(
                "read-observation-{stream_id}-00000000000000000001.jsonl"
            )),
            second,
        )
        .unwrap();
        let report = report_json(&dir);
        assert_eq!(report["streams_incomplete_or_unknown"], 0);
        assert_eq!(report["candidates_discovered"], 1);
        assert_eq!(report["determinable_reread_numerator"], 1);
        assert_eq!(report["determinable_reread_denominator"], 1);
        assert_eq!(report["determinable_reread_rate"], 1.0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_v2_segment_keeps_success_unknown() {
        let dir = std::env::temp_dir().join(format!(
            "freehand-read-report-v2-gap-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let stream_id = "fedcba9876543210fedcba9876543210";
        let first = v2_records(
            stream_id,
            0,
            0,
            &[
                json!({"kind":"segment_start"}),
                start(),
                json!({"kind":"observation", "event":closed_payload("sent", true, 2)}),
                json!({"kind":"segment_end"}),
            ],
        );
        let third = v2_records(stream_id, 2, 8, &[json!({"kind":"segment_start"}), end()]);
        std::fs::write(
            dir.join(format!(
                "read-observation-{stream_id}-00000000000000000000.jsonl"
            )),
            first,
        )
        .unwrap();
        std::fs::write(
            dir.join(format!(
                "read-observation-{stream_id}-00000000000000000002.jsonl"
            )),
            third,
        )
        .unwrap();
        let report = report_json(&dir);
        assert_eq!(report["candidates_discovered"], 1);
        assert_eq!(report["controlled_success_candidates"], 0);
        assert_eq!(report["streams_incomplete_or_unknown"], 1);
        assert_eq!(report["determinable_reread_numerator"], 0);
        assert_eq!(report["determinable_reread_denominator"], 0);
        assert!(report["determinable_reread_rate"].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn typed_records_require_every_field_and_reject_duplicate_fields() {
        let mut missing = read();
        missing["event"]
            .as_object_mut()
            .unwrap()
            .remove("candidate");
        let parsed = parse(&records(&[start(), candidate(), missing, window(), end()]));
        assert!(!parsed.valid);
        assert_eq!(parsed.candidates.len(), 1);
        let valid = records(&[start(), candidate(), read(), window(), end()]);
        assert!(parse(&valid).valid);
        let duplicated = String::from_utf8(valid)
            .unwrap()
            .replace("\"seq\":0", "\"seq\":0,\"seq\":0");
        assert!(!parse(duplicated.as_bytes()).valid);
    }

    #[test]
    fn invalid_identity_end_metadata_and_unknown_fields_fail_closed() {
        let mut invalid = candidate();
        invalid["event"]["id"] = json!([1, 2]);
        assert!(!parse(&records(&[start(), invalid, window(), end()])).valid);
        let mut extra = candidate();
        extra["event"]["private_content"] = json!("not included");
        assert!(!parse(&records(&[start(), extra, window(), end()])).valid);
        let mut bad_end = end();
        bad_end["open_windows"] = json!(1);
        assert!(!parse(&records(&[start(), candidate(), read(), window(), bad_end])).valid);
        let mut wrong_delivery = candidate();
        wrong_delivery["event"]["delivery"] = json!("sent");
        assert!(!parse(&records(&[start(), wrong_delivery, window(), end()])).valid);
    }

    #[test]
    fn sequence_timestamps_and_unexpected_bash_link_fail_closed() {
        let mut bash = read();
        bash["event"]["source"] = json!("LiteralCat");
        assert!(!parse(&records(&[start(), candidate(), bash, window(), end()])).valid);
        let mut bad_window = window();
        bad_window["event"]["at_ms"] = json!(0);
        assert!(!parse(&records(&[start(), candidate(), read(), bad_window, end()])).valid);
        let valid =
            String::from_utf8(records(&[start(), candidate(), read(), window(), end()])).unwrap();
        let wrong_sequence = valid.replace("\"seq\":2", "\"seq\":3");
        assert!(!parse(wrong_sequence.as_bytes()).valid);
    }
}
