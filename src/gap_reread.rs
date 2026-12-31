//! Closed, in-memory replay of *observed* archive rereads after truncation.
//!
//! This is not an observer or a production metric. It neither executes commands
//! nor stores commands, output, or paths. Tokens are opaque replay identities;
//! the caller must mint one archive identity per logical archive and a fresh
//! generation whenever its contents can change (including append/overwrite).
//! Tokens must not be reconstructed from paths or reused across replay runs.
//!
//! All times are monotonic seconds on the same timeline. The window is
//! [return, min(next user message, return + 600)), with its end excluded.
//! Input completeness and controlled-read coverage are independent assertions,
//! not inferred from the absence of events. Arbitrary bash is not covered.
//! This module intentionally has no production instrumentation or persistence.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

macro_rules! token {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        pub(crate) struct $name(u64);
    };
}
token!(Session);
token!(CandidateId);
token!(Archive);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Generation {
    archive: Archive,
    serial: u64,
}
token!(AttemptId);

/// In-memory identity source. Tokens are unique within this process.
#[derive(Default)]
pub(crate) struct Tokens;
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
impl Tokens {
    fn next(&mut self) -> u64 {
        NEXT_TOKEN
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("replay token space exhausted")
    }
    pub(crate) fn session(&mut self) -> Session {
        Session(self.next())
    }
    pub(crate) fn candidate(&mut self) -> CandidateId {
        CandidateId(self.next())
    }
    pub(crate) fn archive(&mut self) -> Archive {
        Archive(self.next())
    }
    pub(crate) fn generation(&mut self, archive: Archive) -> Generation {
        Generation {
            archive,
            serial: self.next(),
        }
    }
    pub(crate) fn attempt(&mut self) -> AttemptId {
        AttemptId(self.next())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fact {
    Yes,
    No,
    Unknown,
}

/// Sent means both inclusion in the request and actual dispatch were confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Sent,
    NotSent,
    Cancelled,
    MissingResult,
    Unknown,
}

/// Independent evidence, never inferred from a lack of events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Integrity {
    Complete,
    Incomplete,
    Unknown,
}

/// ControlledComplete asserts all relevant reads in this candidate's complete
/// window were recorded by the controlled replay, including failed attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Coverage {
    ControlledComplete,
    Partial,
    ArbitraryBash,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) id: CandidateId,
    pub(crate) session: Session,
    pub(crate) archive: Archive,
    pub(crate) generation: Generation,
    pub(crate) returned_at: Option<u64>,
    pub(crate) delivery: Delivery,
    pub(crate) byte_truncated: Fact,
    pub(crate) char_truncated: Fact,
    pub(crate) judge_omitted: Fact,
    /// Independent confirmation that the complete logical window was observed.
    pub(crate) window: Integrity,
    pub(crate) coverage: Coverage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadOutcome {
    Success,
    Failure,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Read {
    pub(crate) id: AttemptId,
    pub(crate) session: Session,
    /// None means the observer could not identify the archive.
    pub(crate) archive: Option<Archive>,
    pub(crate) generation: Option<Generation>,
    pub(crate) at: Option<u64>,
    pub(crate) outcome: ReadOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Read(Read),
    NextUser { session: Session, at: Option<u64> },
    SessionEnd { session: Session, at: Option<u64> },
    Restart { session: Session, at: Option<u64> },
}

/// Rates have the denominator described by their fields and return None at zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) candidates: usize,
    pub(crate) valid: usize,
    pub(crate) successes: usize,
    pub(crate) attempted: usize,
    pub(crate) unknown: usize,
    /// Independent controlled-read coverage, regardless of other eligibility.
    pub(crate) controlled_covered: usize,
}
impl Counts {
    pub(crate) fn success_rate(self) -> Option<f64> {
        ratio(self.successes, self.valid)
    }
    pub(crate) fn attempt_rate(self) -> Option<f64> {
        ratio(self.attempted, self.valid)
    }
    pub(crate) fn coverage(self) -> Option<f64> {
        ratio(self.valid, self.candidates)
    }
    pub(crate) fn controlled_coverage(self) -> Option<f64> {
        ratio(self.controlled_covered, self.candidates)
    }
}
fn ratio(n: usize, d: usize) -> Option<f64> {
    if d == 0 {
        None
    } else {
        Some(n as f64 / d as f64)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    pub(crate) total: Counts,
    /// Overlapping strata: a dual-truncated candidate appears in both, once in total.
    pub(crate) bytes: Counts,
    pub(crate) chars: Counts,
    pub(crate) byte_stratum_unknown: usize,
    pub(crate) char_stratum_unknown: usize,
    /// Confirmed sent, judge omitted, and definitely neither byte nor char truncated.
    pub(crate) judge_only: usize,
    /// Possible judge-only observations with incomplete judge/truncation facts.
    pub(crate) judge_only_unknown: usize,
    pub(crate) candidate_table_complete: bool,
    pub(crate) event_stream_complete: bool,
    /// Candidate eligibility cannot be resolved from delivery/truncation evidence.
    pub(crate) eligibility_unknown: usize,
    pub(crate) not_sent: usize,
    pub(crate) cancelled: usize,
    pub(crate) missing_result: usize,
    /// Confirmed candidates with an incomplete/unknown window or input stream.
    pub(crate) window_or_stream_unknown: usize,
    /// Confirmed candidates with insufficient controlled-read coverage.
    pub(crate) coverage_unknown: usize,
    /// Confirmed candidates with ambiguous read evidence; categories may overlap.
    pub(crate) read_unknown: usize,
}

#[derive(Default)]
struct Assessment {
    incomplete: bool,
    uncovered: bool,
    ambiguous: bool,
    attempted: bool,
    success: bool,
}
impl Assessment {
    fn valid(&self) -> bool {
        !self.incomplete && !self.uncovered && !self.ambiguous
    }
}

fn assess(c: Candidate, events: &[Event], stream: Integrity) -> Assessment {
    let mut a = Assessment {
        incomplete: stream != Integrity::Complete || c.window != Integrity::Complete,
        uncovered: c.coverage != Coverage::ControlledComplete,
        ..Assessment::default()
    };
    if c.generation.archive != c.archive {
        a.ambiguous = true;
    }
    let Some(start) = c.returned_at else {
        a.incomplete = true;
        return a;
    };
    let Some(mut end) = start.checked_add(600) else {
        a.incomplete = true;
        return a;
    };
    // Resolve the earliest user boundary before checking reads or censoring.
    for event in events {
        if let Event::NextUser { session, at } = *event {
            if session == c.session {
                match at {
                    Some(t) if t >= start => end = end.min(t),
                    None => a.incomplete = true,
                    _ => {}
                }
            }
        }
    }
    for event in events {
        match *event {
            Event::SessionEnd { session, at } | Event::Restart { session, at }
                if session == c.session =>
            {
                match at {
                    Some(t) if t >= start && t < end => a.incomplete = true,
                    None => a.incomplete = true,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    // Detect conflicting reuse of an attempt ID across the entire replay. Exact
    // duplicate records are harmless; a conflicting ID cannot establish a read.
    let mut seen: BTreeMap<AttemptId, Read> = BTreeMap::new();
    let mut conflicts: BTreeMap<AttemptId, ()> = BTreeMap::new();
    for event in events {
        if let Event::Read(r) = *event {
            if let Some(old) = seen.insert(r.id, r) {
                if old != r {
                    conflicts.insert(r.id, ());
                }
            }
        }
    }
    for event in events {
        let Event::Read(r) = *event else { continue };
        if r.session != c.session {
            continue;
        }
        // Known outside-window attempts cannot affect this window.
        if let Some(t) = r.at {
            if t < start || t >= end {
                continue;
            }
        }
        // A different archive is unrelated only if its generation does not
        // contradict that identity. Contradictory tokens cannot prove absence.
        if let Some(archive) = r.archive {
            if archive != c.archive {
                if r.generation.is_some_and(|g| g.archive == c.archive) {
                    a.ambiguous = true;
                }
                continue;
            }
        }
        if conflicts.contains_key(&r.id)
            || r.at.is_none()
            || r.archive.is_none()
            || r.generation != Some(c.generation)
            || r.outcome == ReadOutcome::Unknown
        {
            a.ambiguous = true;
        } else {
            a.attempted = true;
            if r.outcome == ReadOutcome::Success {
                a.success = true;
            }
        }
    }
    a
}

fn add(counts: &mut Counts, a: &Assessment) {
    counts.candidates += 1;
    counts.controlled_covered += usize::from(!a.uncovered);
    if a.valid() {
        counts.valid += 1;
        counts.attempted += usize::from(a.attempted);
        counts.successes += usize::from(a.success);
    } else {
        counts.unknown += 1;
    }
}

/// Deterministic pure replay over a pre-registered candidate table and events.
/// `table` and `stream` independently attest candidate and event completeness.
/// An incomplete table cannot quantify missing candidates and makes all listed
/// candidates unknown. Reported candidate counts are then only observed counts.
/// Repeated identical candidate/attempt records are deduplicated. Conflicting
/// candidate registrations count once as unresolved eligibility.
pub(crate) fn replay(
    candidates: &[Candidate],
    events: &[Event],
    table: Integrity,
    stream: Integrity,
) -> Report {
    let mut report = Report {
        candidate_table_complete: table == Integrity::Complete,
        event_stream_complete: stream == Integrity::Complete,
        ..Report::default()
    };
    let mut unique: BTreeMap<CandidateId, Candidate> = BTreeMap::new();
    let mut conflicts: BTreeMap<CandidateId, ()> = BTreeMap::new();
    for &c in candidates {
        if let Some(old) = unique.insert(c.id, c) {
            if old != c {
                conflicts.insert(c.id, ());
            }
        }
    }
    for (_, c) in unique {
        if conflicts.contains_key(&c.id) {
            report.judge_only_unknown += 1;
            report.eligibility_unknown += 1;
            continue;
        }
        match c.delivery {
            Delivery::NotSent => {
                report.not_sent += 1;
                continue;
            }
            Delivery::Cancelled => {
                report.cancelled += 1;
                continue;
            }
            Delivery::MissingResult => {
                report.missing_result += 1;
                continue;
            }
            Delivery::Unknown => {
                if c.judge_omitted != Fact::No
                    && c.byte_truncated != Fact::Yes
                    && c.char_truncated != Fact::Yes
                {
                    report.judge_only_unknown += 1;
                }
                report.eligibility_unknown += 1;
                continue;
            }
            Delivery::Sent => {}
        }
        if c.byte_truncated != Fact::Yes && c.char_truncated != Fact::Yes {
            if c.judge_omitted != Fact::No
                && (c.judge_omitted == Fact::Unknown
                    || c.byte_truncated == Fact::Unknown
                    || c.char_truncated == Fact::Unknown)
            {
                report.judge_only_unknown += 1;
            }
            if c.byte_truncated == Fact::Unknown || c.char_truncated == Fact::Unknown {
                report.eligibility_unknown += 1;
            } else if c.judge_omitted == Fact::Yes {
                report.judge_only += 1;
            }
            continue;
        }
        let complete = if table == Integrity::Complete && stream == Integrity::Complete {
            Integrity::Complete
        } else {
            Integrity::Unknown
        };
        let a = assess(c, events, complete);
        add(&mut report.total, &a);
        match c.byte_truncated {
            Fact::Yes => add(&mut report.bytes, &a),
            Fact::Unknown => report.byte_stratum_unknown += 1,
            Fact::No => {}
        }
        match c.char_truncated {
            Fact::Yes => add(&mut report.chars, &a),
            Fact::Unknown => report.char_stratum_unknown += 1,
            Fact::No => {}
        }
        report.window_or_stream_unknown += usize::from(a.incomplete);
        report.coverage_unknown += usize::from(a.uncovered);
        report.read_unknown += usize::from(a.ambiguous);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        tokens: Tokens,
        c: Candidate,
    }
    impl Fixture {
        fn new() -> Self {
            let mut tokens = Tokens;
            let session = tokens.session();
            let archive = tokens.archive();
            let generation = tokens.generation(archive);
            let c = Candidate {
                id: tokens.candidate(),
                session,
                archive,
                generation,
                returned_at: Some(100),
                delivery: Delivery::Sent,
                byte_truncated: Fact::Yes,
                char_truncated: Fact::No,
                judge_omitted: Fact::No,
                window: Integrity::Complete,
                coverage: Coverage::ControlledComplete,
            };
            Self { tokens, c }
        }
        fn read(&mut self, at: u64, outcome: ReadOutcome) -> Read {
            Read {
                id: self.tokens.attempt(),
                session: self.c.session,
                archive: Some(self.c.archive),
                generation: Some(self.c.generation),
                at: Some(at),
                outcome,
            }
        }
        fn report(&self, events: &[Event]) -> Report {
            replay(&[self.c], events, Integrity::Complete, Integrity::Complete)
        }
    }

    #[test]
    fn none_at_zero_and_complete_empty_window_is_known_no_attempt() {
        let empty = replay(&[], &[], Integrity::Complete, Integrity::Complete);
        assert_eq!(empty.total.success_rate(), None);
        assert_eq!(empty.total.attempt_rate(), None);
        assert_eq!(empty.total.coverage(), None);
        assert_eq!(empty.total.controlled_coverage(), None);
        let f = Fixture::new();
        let r = f.report(&[]);
        assert_eq!(
            (
                r.total.candidates,
                r.total.valid,
                r.total.successes,
                r.total.attempted,
                r.total.unknown
            ),
            (1, 1, 0, 0, 0)
        );
        assert_eq!(r.total.success_rate(), Some(0.0));
        assert_eq!(r.total.attempt_rate(), Some(0.0));
        assert_eq!(r.total.coverage(), Some(1.0));
    }

    #[test]
    fn attempts_are_deduplicated_and_any_verified_success_wins_over_failures() {
        let mut f = Fixture::new();
        let fail = f.read(110, ReadOutcome::Failure);
        let success = f.read(111, ReadOutcome::Success);
        let events = [
            Event::Read(fail),
            Event::Read(fail),
            Event::Read(success),
            Event::Read(success),
        ];
        let r = replay(
            &[f.c, f.c],
            &events,
            Integrity::Complete,
            Integrity::Complete,
        );
        assert_eq!(
            (
                r.total.candidates,
                r.total.valid,
                r.total.attempted,
                r.total.successes
            ),
            (1, 1, 1, 1)
        );
        let r = f.report(&[Event::Read(fail)]);
        assert_eq!(
            (r.total.valid, r.total.attempted, r.total.successes),
            (1, 1, 0)
        );
    }

    #[test]
    fn unknown_attempt_or_conflict_remains_unknown_even_after_success() {
        let mut f = Fixture::new();
        let success = f.read(110, ReadOutcome::Success);
        let unknown = f.read(111, ReadOutcome::Unknown);
        let r = f.report(&[Event::Read(success), Event::Read(unknown)]);
        assert_eq!((r.total.valid, r.total.unknown, r.read_unknown), (0, 1, 1));
        let conflicting = Read {
            outcome: ReadOutcome::Failure,
            ..success
        };
        for events in [
            [Event::Read(success), Event::Read(conflicting)],
            [Event::Read(conflicting), Event::Read(success)],
        ] {
            let r = f.report(&events);
            assert_eq!((r.total.valid, r.total.unknown, r.read_unknown), (0, 1, 1));
        }
    }

    #[test]
    fn archive_generation_not_path_identity_controls_attribution() {
        let mut f = Fixture::new();
        let original = f.read(110, ReadOutcome::Success);
        let new_generation = f.tokens.generation(f.c.archive);
        let changed = Read {
            generation: Some(new_generation),
            ..original
        };
        let r = f.report(&[Event::Read(changed)]);
        assert_eq!((r.total.valid, r.total.unknown, r.read_unknown), (0, 1, 1));
        let other_archive = f.tokens.archive();
        let other_generation = f.tokens.generation(other_archive);
        let other = Read {
            archive: Some(other_archive),
            generation: Some(other_generation),
            ..original
        };
        assert_eq!(f.report(&[Event::Read(other)]).total.valid, 1);
        let contradictory = Read {
            archive: Some(other_archive),
            ..original
        };
        assert_eq!(f.report(&[Event::Read(contradictory)]).total.unknown, 1);
        f.c.generation = other_generation;
        assert_eq!(f.report(&[]).read_unknown, 1);
    }

    #[test]
    fn ambiguous_archive_generation_or_time_is_not_absence() {
        let mut f = Fixture::new();
        let read = f.read(110, ReadOutcome::Failure);
        for unknown in [
            Read {
                archive: None,
                ..read
            },
            Read {
                generation: None,
                ..read
            },
            Read { at: None, ..read },
        ] {
            let r = f.report(&[Event::Read(unknown)]);
            assert_eq!((r.total.valid, r.total.unknown, r.read_unknown), (0, 1, 1));
        }
    }

    #[test]
    fn window_is_half_open_and_next_user_or_600_seconds_wins() {
        let mut f = Fixture::new();
        let user = Event::NextUser {
            session: f.c.session,
            at: Some(200),
        };
        for (t, success) in [(99, 0), (100, 1), (199, 1), (200, 0), (699, 0), (700, 0)] {
            let read = f.read(t, ReadOutcome::Success);
            assert_eq!(
                f.report(&[user, Event::Read(read)]).total.successes,
                success,
                "time {t}"
            );
        }
        for (t, success) in [(699, 1), (700, 0)] {
            let read = f.read(t, ReadOutcome::Success);
            assert_eq!(f.report(&[Event::Read(read)]).total.successes, success);
        }
        let later_user = Event::NextUser {
            session: f.c.session,
            at: Some(800),
        };
        let read = f.read(700, ReadOutcome::Success);
        assert_eq!(
            f.report(&[later_user, Event::Read(read)]).total.successes,
            0
        );
    }

    #[test]
    fn censoring_restart_and_missing_boundary_are_unknown() {
        let f = Fixture::new();
        let s = f.c.session;
        for e in [
            Event::SessionEnd {
                session: s,
                at: Some(150),
            },
            Event::Restart {
                session: s,
                at: Some(150),
            },
            Event::NextUser {
                session: s,
                at: None,
            },
            Event::SessionEnd {
                session: s,
                at: None,
            },
        ] {
            let r = f.report(&[e]);
            assert_eq!((r.total.unknown, r.window_or_stream_unknown), (1, 1));
        }
        let user = Event::NextUser {
            session: s,
            at: Some(150),
        };
        let end = Event::SessionEnd {
            session: s,
            at: Some(150),
        };
        assert_eq!(f.report(&[end, user]).total.valid, 1);
        let end = Event::Restart {
            session: s,
            at: Some(700),
        };
        assert_eq!(f.report(&[end]).total.valid, 1);
        let mut c = f.c;
        c.returned_at = None;
        assert_eq!(
            replay(&[c], &[], Integrity::Complete, Integrity::Complete)
                .total
                .unknown,
            1
        );
        c.returned_at = Some(u64::MAX);
        assert_eq!(
            replay(&[c], &[], Integrity::Complete, Integrity::Complete)
                .total
                .unknown,
            1
        );
    }

    #[test]
    fn incomplete_independent_signals_and_arbitrary_bash_never_imply_no_read() {
        let mut f = Fixture::new();
        for integrity in [Integrity::Incomplete, Integrity::Unknown] {
            f.c.window = integrity;
            let r = f.report(&[]);
            assert_eq!(
                (r.total.valid, r.total.unknown, r.window_or_stream_unknown),
                (0, 1, 1)
            );
        }
        f.c.window = Integrity::Complete;
        for coverage in [
            Coverage::Partial,
            Coverage::ArbitraryBash,
            Coverage::Unknown,
        ] {
            f.c.coverage = coverage;
            let r = f.report(&[]);
            assert_eq!(
                (
                    r.total.valid,
                    r.coverage_unknown,
                    r.total.controlled_coverage()
                ),
                (0, 1, Some(0.0))
            );
        }
        f.c.coverage = Coverage::ControlledComplete;
        for (table, stream) in [
            (Integrity::Unknown, Integrity::Complete),
            (Integrity::Complete, Integrity::Incomplete),
        ] {
            let r = replay(&[f.c], &[], table, stream);
            assert_eq!((r.total.valid, r.total.unknown), (0, 1));
            assert_eq!(r.candidate_table_complete, table == Integrity::Complete);
            assert_eq!(r.event_stream_complete, stream == Integrity::Complete);
        }
    }

    #[test]
    fn delivery_truncation_judge_only_and_overlap_are_separate() {
        let mut f = Fixture::new();
        f.c.char_truncated = Fact::Yes;
        f.c.judge_omitted = Fact::Yes;
        let r = f.report(&[]);
        assert_eq!(
            (
                r.total.candidates,
                r.bytes.candidates,
                r.chars.candidates,
                r.judge_only
            ),
            (1, 1, 1, 0)
        );
        f.c.byte_truncated = Fact::No;
        f.c.char_truncated = Fact::No;
        let r = f.report(&[]);
        assert_eq!((r.total.candidates, r.judge_only), (0, 1));
        f.c.judge_omitted = Fact::Unknown;
        assert_eq!(f.report(&[]).judge_only_unknown, 1);
        f.c.byte_truncated = Fact::Unknown;
        assert_eq!(f.report(&[]).eligibility_unknown, 1);
        f.c.char_truncated = Fact::Yes;
        let r = f.report(&[]);
        assert_eq!(
            (
                r.total.candidates,
                r.byte_stratum_unknown,
                r.chars.candidates
            ),
            (1, 1, 1)
        );
        for (delivery, expected) in [
            (Delivery::NotSent, (1, 0, 0, 0)),
            (Delivery::Cancelled, (0, 1, 0, 0)),
            (Delivery::MissingResult, (0, 0, 1, 0)),
            (Delivery::Unknown, (0, 0, 0, 1)),
        ] {
            f.c.delivery = delivery;
            let r = f.report(&[]);
            assert_eq!(
                (
                    r.not_sent,
                    r.cancelled,
                    r.missing_result,
                    r.eligibility_unknown
                ),
                expected
            );
            assert_eq!(r.total.candidates, 0);
        }
    }

    #[test]
    fn unknown_delivery_never_hides_possible_judge_only() {
        let mut f = Fixture::new();
        f.c.byte_truncated = Fact::No;
        f.c.char_truncated = Fact::No;
        f.c.judge_omitted = Fact::Yes;
        f.c.delivery = Delivery::Unknown;
        let r = f.report(&[]);
        assert_eq!(
            (r.judge_only, r.judge_only_unknown, r.eligibility_unknown),
            (0, 1, 1)
        );
    }

    #[test]
    fn concurrent_candidates_and_sessions_remain_independent() {
        let mut f = Fixture::new();
        let mut second = f.c;
        second.id = f.tokens.candidate();
        second.returned_at = Some(150);
        let read = f.read(125, ReadOutcome::Success);
        let r = replay(
            &[f.c, second],
            &[Event::Read(read)],
            Integrity::Complete,
            Integrity::Complete,
        );
        assert_eq!(
            (
                r.total.candidates,
                r.total.valid,
                r.total.successes,
                r.total.attempted
            ),
            (2, 2, 1, 1)
        );
        second.session = f.tokens.session();
        let read = f.read(160, ReadOutcome::Success);
        let r = replay(
            &[f.c, second],
            &[Event::Read(read)],
            Integrity::Complete,
            Integrity::Complete,
        );
        assert_eq!((r.total.valid, r.total.successes), (2, 1));
    }

    #[test]
    fn conflicting_candidate_records_never_select_an_arbitrary_version() {
        let f = Fixture::new();
        let other = Candidate {
            delivery: Delivery::NotSent,
            ..f.c
        };
        for cs in [[f.c, other], [other, f.c]] {
            let r = replay(&cs, &[], Integrity::Complete, Integrity::Complete);
            assert_eq!(
                (r.total.candidates, r.not_sent, r.eligibility_unknown),
                (0, 0, 1)
            );
        }
    }

    #[test]
    fn mixed_population_rates_and_strata_are_reproducible() {
        let mut f = Fixture::new();
        let first = f.c;
        let success = f.read(110, ReadOutcome::Success);
        let mut second = first;
        second.id = f.tokens.candidate();
        second.archive = f.tokens.archive();
        second.generation = f.tokens.generation(second.archive);
        second.char_truncated = Fact::Yes;
        let failure = Read {
            id: f.tokens.attempt(),
            archive: Some(second.archive),
            generation: Some(second.generation),
            outcome: ReadOutcome::Failure,
            ..success
        };
        let mut third = first;
        third.id = f.tokens.candidate();
        third.archive = f.tokens.archive();
        third.generation = f.tokens.generation(third.archive);
        third.byte_truncated = Fact::No;
        third.char_truncated = Fact::Yes;
        third.coverage = Coverage::ArbitraryBash;
        let r = replay(
            &[first, second, third],
            &[Event::Read(success), Event::Read(failure)],
            Integrity::Complete,
            Integrity::Complete,
        );
        assert_eq!(
            (
                r.total.candidates,
                r.total.valid,
                r.total.successes,
                r.total.attempted,
                r.total.unknown
            ),
            (3, 2, 1, 2, 1)
        );
        assert_eq!(r.total.success_rate(), Some(0.5));
        assert_eq!(r.total.attempt_rate(), Some(1.0));
        assert_eq!(r.total.coverage(), Some(2.0 / 3.0));
        assert_eq!(r.total.controlled_coverage(), Some(2.0 / 3.0));
        assert_eq!((r.bytes.candidates, r.bytes.successes), (2, 1));
        assert_eq!(
            (r.chars.candidates, r.chars.valid, r.chars.unknown),
            (2, 1, 1)
        );
    }

    #[test]
    fn incomplete_data_cannot_turn_an_observed_success_into_a_valid_result() {
        let mut f = Fixture::new();
        let read = f.read(110, ReadOutcome::Success);
        let events = [Event::Read(read)];
        let r = replay(&[f.c], &events, Integrity::Complete, Integrity::Incomplete);
        assert_eq!(
            (r.total.valid, r.total.successes, r.total.unknown),
            (0, 0, 1)
        );
        assert_eq!(r.total.success_rate(), None);
        let restart = Event::Restart {
            session: f.c.session,
            at: Some(120),
        };
        let r = f.report(&[Event::Read(read), restart]);
        assert_eq!(
            (r.total.valid, r.total.successes, r.total.unknown),
            (0, 0, 1)
        );
    }

    #[test]
    fn tokens_from_distinct_sources_do_not_collide() {
        let mut a = Tokens;
        let mut b = Tokens;
        assert_ne!(a.session(), b.session());
        assert_ne!(a.archive(), b.archive());
    }
}
