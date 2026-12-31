//! In-memory simulation of independent, opt-in local service monitoring.
//!
//! This is not wired into Freehand and performs no discovery, probing, I/O,
//! token generation, authentication, or authorization. Identity/health
//! protocols and authorization are **not yet specified**. Callers must supply
//! pre-registered random opaque tokens and independently verified, consistent
//! assertions, and notify every relevant interruption before taking new samples;
//! equality of tokens (or PID/port) is not proof of identity or health.
//! This model does not authenticate assertions or reconcile conflicting evidence
//! across events, and must not be used as a production monitor.
//! Three healthy point samples are not evidence of continuous health.
//!
//! Times are caller-supplied monotonic milliseconds in one monitor epoch.
//! A sample must be submitted in its approved ±20% window; late submissions
//! are unknown, not retroactive evidence. Report pending/missing windows and
//! explicit interruptions rather than extrapolating observations. A real
//! collector would need approved delivery, clocks, identity, probe and restart
//! protocols; this model does not establish any of those guarantees.

use std::collections::{BTreeMap, BTreeSet};

macro_rules! token {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        pub struct $name(pub [u8; 16]);
    };
}
token!(SessionToken);
token!(InstanceToken);
token!(EventToken);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Point {
    OneSecond,
    TenSeconds,
    SixtySeconds,
}
impl Point {
    pub const ALL: [Point; 3] = [Point::OneSecond, Point::TenSeconds, Point::SixtySeconds];
    fn index(self) -> usize {
        match self {
            Self::OneSecond => 0,
            Self::TenSeconds => 1,
            Self::SixtySeconds => 2,
        }
    }
    fn offset(self) -> u64 {
        match self {
            Self::OneSecond => 1_000,
            Self::TenSeconds => 10_000,
            Self::SixtySeconds => 60_000,
        }
    }
}

/// These values are assertions by the caller, not conclusions drawn from IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// An independent check verified both health and the original identity.
    Healthy {
        instance: InstanceToken,
    },
    /// An independent check verified that the original instance exited.
    Exited {
        instance: InstanceToken,
    },
    /// An independent check verified replacement of the original instance.
    Replaced {
        original: InstanceToken,
        replacement: InstanceToken,
    },
    Unknown(UnknownReason),
    Censored(CensorReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnknownReason {
    ProbeFailure,
    IdentityUnconfirmed,
    MonitorFailure,
    DeliveryLost,
    Late,
    MissingWindow,
    Pending,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CensorReason {
    ActiveStop,
    MonitorRestart,
    SystemRestart,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Indeterminate {
    Unknown(UnknownReason),
    Censored(CensorReason),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Healthy,
    FailedExit,
    FailedReplacement,
    Indeterminate(Indeterminate),
}

/// Why a known timeout is outside the baseline-and-confirmed sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Exclusion {
    UnregisteredTarget,
    NoPriorBaseline,
    DeliveryUnconfirmed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Confirmed,
    Unconfirmed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    TimeWentBackwards,
    EpochClosed,
    InstanceRetired,
    InvalidInterruptionScope,
    TimeOverflow,
    DuplicateSession,
    DuplicateInstance,
    UnknownSession,
    UnknownInstance,
    DuplicateEvent,
    UnknownEvent,
    TimeoutAlreadyRecorded,
    TimeoutNotRecorded,
    TooEarly,
    AlreadyObserved,
    IneligibleEvent,
    WrongInstance,
    InvalidReplacement,
    DuplicatePopulationEvent,
    PopulationMissingObservedEvent,
}

#[derive(Clone, Copy, Debug)]
struct Instance {
    session: SessionToken,
    baseline_at: Option<u64>,
    retired: bool,
}
#[derive(Clone, Debug)]
struct Event {
    instance: InstanceToken,
    registered_target: bool,
    registered_at: u64,
    timeout: Option<Timeout>,
}
#[derive(Clone, Debug)]
struct Timeout {
    at: u64,
    exclusion: Option<Exclusion>,
    points: [Option<Outcome>; 3],
}

/// A single monitor epoch. Use a new value after monitor restart, and explicitly
/// censor outstanding windows before losing access to the old value. This
/// model has no persistence or cross-restart delivery guarantees.
#[derive(Default)]
pub struct Monitor {
    now: u64,
    closed: bool,
    sessions: BTreeSet<SessionToken>,
    instances: BTreeMap<InstanceToken, Instance>,
    events: BTreeMap<EventToken, Event>,
}
impl Monitor {
    pub fn new() -> Self {
        Self::default()
    }
    fn check_time(&self, now: u64) -> Result<(), Error> {
        if self.closed {
            Err(Error::EpochClosed)
        } else if now < self.now {
            Err(Error::TimeWentBackwards)
        } else {
            Ok(())
        }
    }
    /// Advance the logical clock; this alone never creates observations.
    pub fn advance(&mut self, now: u64) -> Result<(), Error> {
        self.check_time(now)?;
        self.now = now;
        Ok(())
    }
    pub fn register_session(&mut self, token: SessionToken, now: u64) -> Result<(), Error> {
        self.check_time(now)?;
        if !self.sessions.insert(token) {
            return Err(Error::DuplicateSession);
        }
        self.now = now;
        Ok(())
    }
    pub fn register_instance(
        &mut self,
        session: SessionToken,
        instance: InstanceToken,
        now: u64,
    ) -> Result<(), Error> {
        self.check_time(now)?;
        if !self.sessions.contains(&session) {
            return Err(Error::UnknownSession);
        }
        if self.instances.contains_key(&instance) {
            return Err(Error::DuplicateInstance);
        }
        self.instances.insert(
            instance,
            Instance {
                session,
                baseline_at: None,
                retired: false,
            },
        );
        self.now = now;
        Ok(())
    }
    /// Assert a successful, independently verified baseline, not merely a token match.
    pub fn verified_baseline(
        &mut self,
        session: SessionToken,
        instance: InstanceToken,
        now: u64,
    ) -> Result<(), Error> {
        self.check_time(now)?;
        let entry = self
            .instances
            .get_mut(&instance)
            .ok_or(Error::UnknownInstance)?;
        if entry.session != session {
            return Err(Error::WrongInstance);
        }
        if entry.retired {
            return Err(Error::InstanceRetired);
        }
        if entry.baseline_at.is_none() {
            entry.baseline_at = Some(now);
        }
        self.now = now;
        Ok(())
    }
    /// Pre-register a unique event token. Unregistered targets remain excluded
    /// even if registered later; their existence is not inferred by this API.
    pub fn register_event(
        &mut self,
        event: EventToken,
        session: SessionToken,
        instance: InstanceToken,
        now: u64,
    ) -> Result<(), Error> {
        self.check_time(now)?;
        if self.events.contains_key(&event) {
            return Err(Error::DuplicateEvent);
        }
        let registered_target = self
            .instances
            .get(&instance)
            .is_some_and(|i| i.session == session);
        self.events.insert(
            event,
            Event {
                instance,
                registered_target,
                registered_at: now,
                timeout: None,
            },
        );
        self.now = now;
        Ok(())
    }
    /// Record one timeout. A non-confirmed delivery is represented for simulation
    /// only (e.g. from an independent enumerator) and is never eligible.
    pub fn timeout(
        &mut self,
        event: EventToken,
        now: u64,
        delivery: Delivery,
    ) -> Result<(), Error> {
        self.check_time(now)?;
        now.checked_add(72_000).ok_or(Error::TimeOverflow)?;
        let e = self.events.get_mut(&event).ok_or(Error::UnknownEvent)?;
        if e.timeout.is_some() {
            return Err(Error::TimeoutAlreadyRecorded);
        }
        if now <= e.registered_at {
            return Err(Error::TooEarly);
        }
        let baseline = self.instances.get(&e.instance).and_then(|i| i.baseline_at);
        let exclusion = if !e.registered_target {
            Some(Exclusion::UnregisteredTarget)
        } else if !matches!(baseline, Some(t) if t < now) {
            Some(Exclusion::NoPriorBaseline)
        } else if delivery != Delivery::Confirmed {
            Some(Exclusion::DeliveryUnconfirmed)
        } else {
            None
        };
        e.timeout = Some(Timeout {
            at: now,
            exclusion,
            points: [None; 3],
        });
        self.now = now;
        Ok(())
    }
    /// Accept a point observation within ±20% of its target. A first late
    /// submission marks the window unknown; no later submission can fix it.
    pub fn observe(
        &mut self,
        event: EventToken,
        point: Point,
        now: u64,
        evidence: Evidence,
    ) -> Result<(), Error> {
        self.check_time(now)?;
        let e = self.events.get_mut(&event).ok_or(Error::UnknownEvent)?;
        let t = e.timeout.as_mut().ok_or(Error::TimeoutNotRecorded)?;
        if t.exclusion.is_some() {
            return Err(Error::IneligibleEvent);
        }
        let offset = point.offset();
        let window_start = t.at + offset - offset / 5;
        let window_end = t.at + offset + offset / 5;
        if now < window_start {
            return Err(Error::TooEarly);
        }
        let slot = &mut t.points[point.index()];
        if slot.is_some() {
            return Err(Error::AlreadyObserved);
        }
        let outcome = if now > window_end {
            Outcome::Indeterminate(Indeterminate::Unknown(UnknownReason::Late))
        } else {
            match evidence {
                Evidence::Healthy { instance } if instance == e.instance => Outcome::Healthy,
                Evidence::Exited { instance } if instance == e.instance => Outcome::FailedExit,
                Evidence::Replaced {
                    original,
                    replacement,
                } if original == e.instance && replacement != original => {
                    Outcome::FailedReplacement
                }
                Evidence::Replaced {
                    original,
                    replacement,
                } if original == e.instance && replacement == original => {
                    return Err(Error::InvalidReplacement)
                }
                Evidence::Healthy { .. } | Evidence::Exited { .. } | Evidence::Replaced { .. } => {
                    return Err(Error::WrongInstance)
                }
                Evidence::Unknown(reason) => Outcome::Indeterminate(Indeterminate::Unknown(reason)),
                Evidence::Censored(reason) => {
                    Outcome::Indeterminate(Indeterminate::Censored(reason))
                }
            }
        };
        *slot = Some(outcome);
        self.now = now;
        Ok(())
    }
    /// Censor only this event, without asserting an instance/monitor state.
    /// For actual instance-wide stops or monitor/system restarts, use the
    /// matching batch method so concurrent events and baselines are handled.
    /// Earlier missing windows remain missing; existing results are immutable.
    pub fn interrupt(
        &mut self,
        event: EventToken,
        now: u64,
        reason: CensorReason,
    ) -> Result<(), Error> {
        self.check_time(now)?;
        let e = self.events.get_mut(&event).ok_or(Error::UnknownEvent)?;
        let t = e.timeout.as_mut().ok_or(Error::TimeoutNotRecorded)?;
        if t.exclusion.is_some() {
            return Err(Error::IneligibleEvent);
        }
        Self::censor_windows(t, now, reason);
        self.now = now;
        Ok(())
    }
    /// Apply an interruption to all eligible outstanding events on an instance.
    /// Only ActiveStop is accepted; the instance is retired and its baseline
    /// invalidated. A subsequent instance needs a new token and fresh baseline.
    pub fn interrupt_instance(
        &mut self,
        instance: InstanceToken,
        now: u64,
        reason: CensorReason,
    ) -> Result<(), Error> {
        self.check_time(now)?;
        if reason != CensorReason::ActiveStop {
            return Err(Error::InvalidInterruptionScope);
        }
        let target = self
            .instances
            .get_mut(&instance)
            .ok_or(Error::UnknownInstance)?;
        target.baseline_at = None;
        target.retired = true;
        for event in self
            .events
            .values_mut()
            .filter(|event| event.instance == instance)
        {
            if let Some(t) = &mut event.timeout {
                if t.exclusion.is_none() {
                    Self::censor_windows(t, now, reason);
                }
            }
        }
        self.now = now;
        Ok(())
    }
    /// Apply a monitor/system restart to all eligible outstanding events and
    /// close this epoch. Create and freshly register a new monitor afterward.
    pub fn interrupt_all(&mut self, now: u64, reason: CensorReason) -> Result<(), Error> {
        self.check_time(now)?;
        if reason == CensorReason::ActiveStop {
            return Err(Error::InvalidInterruptionScope);
        }
        for event in self.events.values_mut() {
            if let Some(t) = &mut event.timeout {
                if t.exclusion.is_none() {
                    Self::censor_windows(t, now, reason);
                }
            }
        }
        self.now = now;
        self.closed = true;
        Ok(())
    }
    fn censor_windows(t: &mut Timeout, now: u64, reason: CensorReason) {
        for point in Point::ALL {
            let slot = &mut t.points[point.index()];
            if slot.is_none() && now <= t.at + point.offset() + point.offset() / 5 {
                *slot = Some(Outcome::Indeterminate(Indeterminate::Censored(reason)));
            }
        }
    }
    fn outcome(&self, t: &Timeout, point: Point) -> Outcome {
        t.points[point.index()].unwrap_or_else(|| {
            Outcome::Indeterminate(Indeterminate::Unknown(
                if self.now > t.at + point.offset() + point.offset() / 5 {
                    UnknownReason::MissingWindow
                } else {
                    UnknownReason::Pending
                },
            ))
        })
    }
    /// Excluded or not-yet-triggered events return None, not success/failure.
    pub fn point_outcome(&self, event: EventToken, point: Point) -> Option<Outcome> {
        let t = self.events.get(&event)?.timeout.as_ref()?;
        if t.exclusion.is_some() {
            None
        } else {
            Some(self.outcome(t, point))
        }
    }
    /// The caller may assert a complete independent enumeration of all timeout
    /// event tokens. Without that assertion, population size and coverage are
    /// unknown, even though the locally enumerable eligible sample is reported.
    /// Enumeration is an input assertion, not something this model can verify.
    pub fn report(&self, population: Population<'_>) -> Result<Report, Error> {
        let recorded: Vec<_> = self
            .events
            .iter()
            .filter_map(|(id, e)| e.timeout.as_ref().map(|t| (*id, e, t)))
            .collect();
        let (total, unseen) = match population {
            Population::Unknown => (None, None),
            Population::Enumerated(ids) => {
                let mut unique = BTreeSet::new();
                for id in ids {
                    if !unique.insert(*id) {
                        return Err(Error::DuplicatePopulationEvent);
                    }
                }
                if recorded.iter().any(|(id, _, _)| !unique.contains(id)) {
                    return Err(Error::PopulationMissingObservedEvent);
                }
                (Some(unique.len()), Some(unique.len() - recorded.len()))
            }
        };
        let mut exclusions = BTreeMap::new();
        let mut eligible_instances = BTreeSet::new();
        let mut point_instances = [BTreeSet::new(), BTreeSet::new(), BTreeSet::new()];
        let mut joint_instances = BTreeSet::new();
        let mut points = [Metric::default(), Metric::default(), Metric::default()];
        let mut joint = Metric::default();
        let mut eligible = 0;
        for (_, event, t) in &recorded {
            if let Some(reason) = t.exclusion {
                *exclusions.entry(reason).or_insert(0) += 1;
                continue;
            }
            eligible += 1;
            eligible_instances.insert(event.instance);
            let outcomes = Point::ALL.map(|point| self.outcome(t, point));
            for (idx, (metric, outcome)) in points.iter_mut().zip(outcomes).enumerate() {
                metric.add(outcome);
                if !matches!(outcome, Outcome::Indeterminate(_)) {
                    point_instances[idx].insert(event.instance);
                }
            }
            // A joint event is valid only if ALL points are determinate, even
            // if a failure at one point would already falsify the conjunction.
            let reasons: BTreeSet<_> = outcomes
                .iter()
                .filter_map(|outcome| match outcome {
                    Outcome::Indeterminate(reason) => Some(*reason),
                    _ => None,
                })
                .collect();
            if !reasons.is_empty() {
                joint.unknown += 1;
                // Multiple distinct reasons can apply to one joint event.
                for reason in reasons {
                    *joint.reasons.entry(reason).or_insert(0) += 1;
                }
            } else {
                joint_instances.insert(event.instance);
                if outcomes.iter().all(|o| *o == Outcome::Healthy) {
                    joint.healthy += 1;
                } else {
                    joint.failed += 1;
                }
            }
        }
        Ok(Report {
            recorded: recorded.len(),
            eligible_events: eligible,
            eligible_instances: eligible_instances.len(),
            point_denominator_instances: point_instances.map(|set| set.len()),
            joint_denominator_instances: joint_instances.len(),
            exclusions,
            points,
            joint,
            population: PopulationCoverage {
                total,
                unseen,
                eligible_coverage: total.and_then(|n| ratio(eligible, n)),
            },
        })
    }
}

/// `Enumerated` must be a complete independent inventory, including events
/// missing from this monitor (unregistered or lost). Empty is not unknown.
pub enum Population<'a> {
    Unknown,
    Enumerated(&'a [EventToken]),
}
#[derive(Clone, Debug, PartialEq)]
pub struct PopulationCoverage {
    pub total: Option<usize>,
    /// Events in the independent inventory but absent from this monitor.
    pub unseen: Option<usize>,
    /// Eligible confirmed baseline events / complete population; None if
    /// unknown or empty. This is sample coverage, not a population health rate.
    pub eligible_coverage: Option<f64>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metric {
    pub healthy: usize,
    pub failed: usize,
    pub unknown: usize,
    /// For the joint metric one event can contribute to several reasons.
    pub reasons: BTreeMap<Indeterminate, usize>,
}
impl Metric {
    fn add(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Healthy => self.healthy += 1,
            Outcome::FailedExit | Outcome::FailedReplacement => self.failed += 1,
            Outcome::Indeterminate(reason) => {
                self.unknown += 1;
                *self.reasons.entry(reason).or_insert(0) += 1;
            }
        }
    }
    pub fn denominator(&self) -> usize {
        self.healthy + self.failed
    }
    pub fn health_rate(&self) -> Option<f64> {
        ratio(self.healthy, self.denominator())
    }
    /// Fraction of eligible sample with a determinate outcome, not overall coverage.
    pub fn coverage(&self) -> Option<f64> {
        ratio(self.denominator(), self.denominator() + self.unknown)
    }
    pub fn unknown_rate(&self) -> Option<f64> {
        ratio(self.unknown, self.denominator() + self.unknown)
    }
}
fn ratio(numerator: usize, denominator: usize) -> Option<f64> {
    if denominator == 0 {
        None
    } else {
        Some(numerator as f64 / denominator as f64)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub recorded: usize,
    pub eligible_events: usize,
    /// Deduplicated by pre-registered instance token, not by event token.
    pub eligible_instances: usize,
    /// Unique instances among determinate events at each sampling point.
    pub point_denominator_instances: [usize; 3],
    /// Unique instances among events with all three points determinate.
    pub joint_denominator_instances: usize,
    pub exclusions: BTreeMap<Exclusion, usize>,
    /// In the order 1, 10, 60 seconds.
    pub points: [Metric; 3],
    pub joint: Metric,
    pub population: PopulationCoverage,
}
impl Report {
    /// Determinate event fraction of the complete population, when known.
    /// All excluded and unseen events count as non-determinate.
    pub fn population_point_coverage(&self, point: Point) -> Option<f64> {
        self.population
            .total
            .and_then(|n| ratio(self.points[point.index()].denominator(), n))
    }
    pub fn population_joint_coverage(&self) -> Option<f64> {
        self.population
            .total
            .and_then(|n| ratio(self.joint.denominator(), n))
    }
    pub fn population_point_unknown(&self, point: Point) -> Option<usize> {
        self.population
            .total
            .map(|n| n - self.points[point.index()].denominator())
    }
    pub fn population_joint_unknown(&self) -> Option<usize> {
        self.population.total.map(|n| n - self.joint.denominator())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn s(n: u8) -> SessionToken {
        SessionToken([n; 16])
    }
    fn i(n: u8) -> InstanceToken {
        InstanceToken([n; 16])
    }
    fn e(n: u8) -> EventToken {
        EventToken([n; 16])
    }
    fn setup() -> Monitor {
        let mut m = Monitor::new();
        m.register_session(s(1), 1).unwrap();
        m.register_instance(s(1), i(1), 2).unwrap();
        m.verified_baseline(s(1), i(1), 3).unwrap();
        m
    }
    fn register_timeout(m: &mut Monitor, event: u8, at: u64) {
        m.register_event(e(event), s(1), i(1), at - 1).unwrap();
        m.timeout(e(event), at, Delivery::Confirmed).unwrap();
    }
    fn healthy() -> Evidence {
        Evidence::Healthy { instance: i(1) }
    }
    fn u(reason: UnknownReason) -> Outcome {
        Outcome::Indeterminate(Indeterminate::Unknown(reason))
    }
    fn c(reason: CensorReason) -> Outcome {
        Outcome::Indeterminate(Indeterminate::Censored(reason))
    }

    #[test]
    fn baselines_and_registration_are_strictly_prior_and_frozen() {
        let mut m = Monitor::new();
        m.register_session(s(1), 1).unwrap();
        m.register_instance(s(1), i(1), 2).unwrap();
        m.register_event(e(1), s(1), i(1), 3).unwrap();
        m.timeout(e(1), 4, Delivery::Confirmed).unwrap();
        m.verified_baseline(s(1), i(1), 5).unwrap();
        m.register_event(e(2), s(1), i(1), 6).unwrap();
        m.timeout(e(2), 7, Delivery::Unconfirmed).unwrap();
        m.register_event(e(3), s(1), i(9), 8).unwrap();
        m.register_instance(s(1), i(9), 9).unwrap();
        m.verified_baseline(s(1), i(9), 10).unwrap();
        m.timeout(e(3), 11, Delivery::Confirmed).unwrap();
        m.register_instance(s(1), i(2), 11).unwrap();
        m.register_event(e(4), s(1), i(2), 12).unwrap();
        m.verified_baseline(s(1), i(2), 13).unwrap();
        m.timeout(e(4), 13, Delivery::Confirmed).unwrap();
        let report = m
            .report(Population::Enumerated(&[e(1), e(2), e(3), e(4), e(5)]))
            .unwrap();
        assert_eq!(report.exclusions[&Exclusion::NoPriorBaseline], 2);
        assert_eq!(report.exclusions[&Exclusion::DeliveryUnconfirmed], 1);
        assert_eq!(report.exclusions[&Exclusion::UnregisteredTarget], 1);
        assert_eq!(report.population.unseen, Some(1));
        assert_eq!(report.population.eligible_coverage, Some(0.0));
        assert_eq!(report.points[0].health_rate(), None);
        assert_eq!(report.points[0].coverage(), None);
        assert_eq!(
            m.observe(e(1), Point::OneSecond, 804, healthy()),
            Err(Error::IneligibleEvent)
        );
        assert_eq!(
            m.timeout(e(5), 1004, Delivery::Confirmed),
            Err(Error::UnknownEvent)
        );
    }
    #[test]
    fn independent_events_dedupe_and_concurrent_timeouts() {
        let mut m = setup();
        m.register_event(e(1), s(1), i(1), 4).unwrap();
        assert_eq!(
            m.register_event(e(1), s(1), i(1), 4),
            Err(Error::DuplicateEvent)
        );
        m.register_event(e(2), s(1), i(1), 4).unwrap();
        m.timeout(e(1), 5, Delivery::Confirmed).unwrap();
        assert_eq!(
            m.timeout(e(1), 5, Delivery::Confirmed),
            Err(Error::TimeoutAlreadyRecorded)
        );
        m.timeout(e(2), 5, Delivery::Confirmed).unwrap();
        m.observe(e(1), Point::OneSecond, 1005, healthy()).unwrap();
        assert_eq!(
            m.observe(e(1), Point::OneSecond, 1005, healthy()),
            Err(Error::AlreadyObserved)
        );
        m.observe(
            e(2),
            Point::OneSecond,
            1005,
            Evidence::Exited { instance: i(1) },
        )
        .unwrap();
        let r = m.report(Population::Enumerated(&[e(1), e(2)])).unwrap();
        assert_eq!((r.eligible_events, r.eligible_instances), (2, 1));
        assert_eq!(
            (
                r.points[0].healthy,
                r.points[0].failed,
                r.points[0].denominator()
            ),
            (1, 1, 2)
        );
        assert_eq!(r.points[0].health_rate(), Some(0.5));
        assert_eq!(r.joint.denominator(), 0);
        assert_eq!(r.joint.unknown, 2);
        assert_eq!(
            m.report(Population::Enumerated(&[e(1), e(1)])).unwrap_err(),
            Error::DuplicatePopulationEvent
        );
        assert_eq!(
            m.report(Population::Enumerated(&[e(1)])).unwrap_err(),
            Error::PopulationMissingObservedEvent
        );
    }
    #[test]
    fn identity_replacement_and_exit_need_explicit_evidence() {
        let mut m = setup();
        register_timeout(&mut m, 1, 5);
        assert_eq!(
            m.observe(
                e(1),
                Point::OneSecond,
                1005,
                Evidence::Healthy { instance: i(2) }
            ),
            Err(Error::WrongInstance)
        );
        assert_eq!(
            m.observe(
                e(1),
                Point::OneSecond,
                1005,
                Evidence::Replaced {
                    original: i(1),
                    replacement: i(1)
                }
            ),
            Err(Error::InvalidReplacement)
        );
        m.observe(
            e(1),
            Point::OneSecond,
            1005,
            Evidence::Replaced {
                original: i(1),
                replacement: i(2),
            },
        )
        .unwrap();
        assert_eq!(
            m.point_outcome(e(1), Point::OneSecond),
            Some(Outcome::FailedReplacement)
        );
        m.observe(
            e(1),
            Point::TenSeconds,
            10005,
            Evidence::Unknown(UnknownReason::IdentityUnconfirmed),
        )
        .unwrap();
        m.observe(
            e(1),
            Point::SixtySeconds,
            60005,
            Evidence::Exited { instance: i(1) },
        )
        .unwrap();
        let r = m.report(Population::Unknown).unwrap();
        assert_eq!(
            (r.points[0].failed, r.points[1].unknown, r.points[2].failed),
            (1, 1, 1)
        );
        assert_eq!((r.joint.denominator(), r.joint.unknown), (0, 1));
    }
    #[test]
    fn timeout_rejects_overflow_at_end_of_last_window() {
        let mut m = setup();
        m.register_event(e(1), s(1), i(1), 4).unwrap();
        assert_eq!(
            m.timeout(e(1), u64::MAX - 71_999, Delivery::Confirmed),
            Err(Error::TimeOverflow)
        );
    }

    #[test]
    fn point_window_is_inclusive_and_outside_is_unknown() {
        for (point, early, start, end, late) in [
            (Point::OneSecond, 804, 805, 1205, 1206),
            (Point::TenSeconds, 8004, 8005, 12005, 12006),
            (Point::SixtySeconds, 48004, 48005, 72005, 72006),
        ] {
            for (at, expected) in [
                (start, Outcome::Healthy),
                (end, Outcome::Healthy),
                (late, u(UnknownReason::Late)),
            ] {
                let mut m = setup();
                m.register_event(e(1), s(1), i(1), 4).unwrap();
                m.timeout(e(1), 5, Delivery::Confirmed).unwrap();
                assert_eq!(
                    m.observe(e(1), point, early, healthy()),
                    Err(Error::TooEarly)
                );
                m.observe(e(1), point, at, healthy()).unwrap();
                assert_eq!(m.point_outcome(e(1), point), Some(expected));
            }
        }
    }

    #[test]
    fn unknown_censor_late_missing_and_restart_are_not_failure() {
        let mut m = setup();
        m.register_event(e(1), s(1), i(1), 4).unwrap();
        m.register_event(e(2), s(1), i(1), 4).unwrap();
        m.register_event(e(3), s(1), i(1), 4).unwrap();
        m.timeout(e(1), 5, Delivery::Confirmed).unwrap();
        m.timeout(e(2), 5, Delivery::Confirmed).unwrap();
        m.timeout(e(3), 5, Delivery::Confirmed).unwrap();
        assert_eq!(
            m.observe(e(1), Point::OneSecond, 804, healthy()),
            Err(Error::TooEarly)
        );
        m.observe(
            e(1),
            Point::OneSecond,
            1005,
            Evidence::Unknown(UnknownReason::ProbeFailure),
        )
        .unwrap();
        m.interrupt(e(2), 1005, CensorReason::ActiveStop).unwrap();
        m.interrupt(e(3), 1005, CensorReason::MonitorRestart)
            .unwrap();
        assert_eq!(
            m.point_outcome(e(2), Point::OneSecond),
            Some(c(CensorReason::ActiveStop))
        );
        assert_eq!(
            m.point_outcome(e(3), Point::SixtySeconds),
            Some(c(CensorReason::MonitorRestart))
        );
        m.observe(e(1), Point::TenSeconds, 12006, healthy())
            .unwrap();
        m.advance(72006).unwrap();
        assert_eq!(
            m.point_outcome(e(1), Point::OneSecond),
            Some(u(UnknownReason::ProbeFailure))
        );
        assert_eq!(
            m.point_outcome(e(1), Point::TenSeconds),
            Some(u(UnknownReason::Late))
        );
        assert_eq!(
            m.point_outcome(e(1), Point::SixtySeconds),
            Some(u(UnknownReason::MissingWindow))
        );
        let r = m.report(Population::Unknown).unwrap();
        assert_eq!(r.joint.denominator(), 0);
        assert_eq!(r.joint.unknown, 3);
        assert_eq!(r.points[0].health_rate(), None);
        assert_eq!(r.points[0].coverage(), Some(0.0));
        assert_eq!(r.population.total, None);
        assert_eq!(r.population.unseen, None);
        assert_eq!(r.population.eligible_coverage, None);
    }
    #[test]
    fn calculated_point_and_joint_sample_and_population_coverage() {
        let mut m = setup();
        m.register_instance(s(1), i(2), 3).unwrap();
        m.verified_baseline(s(1), i(2), 3).unwrap();
        for n in 1..=4 {
            m.register_event(e(n), s(1), if n == 4 { i(2) } else { i(1) }, 4)
                .unwrap();
        }
        for n in 1..=4 {
            m.timeout(e(n), 5, Delivery::Confirmed).unwrap();
        }
        for n in 1..=3 {
            m.observe(e(n), Point::OneSecond, 1005, healthy()).unwrap();
        }
        m.observe(
            e(4),
            Point::OneSecond,
            1005,
            Evidence::Unknown(UnknownReason::ProbeFailure),
        )
        .unwrap();
        m.observe(e(1), Point::TenSeconds, 10005, healthy())
            .unwrap();
        m.observe(e(2), Point::TenSeconds, 10005, healthy())
            .unwrap();
        m.observe(
            e(3),
            Point::TenSeconds,
            10005,
            Evidence::Unknown(UnknownReason::MonitorFailure),
        )
        .unwrap();
        m.observe(
            e(4),
            Point::TenSeconds,
            10005,
            Evidence::Healthy { instance: i(2) },
        )
        .unwrap();
        m.observe(e(1), Point::SixtySeconds, 60005, healthy())
            .unwrap();
        m.observe(
            e(2),
            Point::SixtySeconds,
            60005,
            Evidence::Exited { instance: i(1) },
        )
        .unwrap();
        m.observe(e(3), Point::SixtySeconds, 60005, healthy())
            .unwrap();
        m.observe(
            e(4),
            Point::SixtySeconds,
            60005,
            Evidence::Healthy { instance: i(2) },
        )
        .unwrap();
        let r = m
            .report(Population::Enumerated(&[
                e(1),
                e(2),
                e(3),
                e(4),
                e(5),
                e(6),
            ]))
            .unwrap();
        assert_eq!(
            (r.recorded, r.eligible_events, r.eligible_instances),
            (4, 4, 2)
        );
        assert_eq!(
            (r.points[0].healthy, r.points[0].failed, r.points[0].unknown),
            (3, 0, 1)
        );
        assert_eq!(
            (r.points[1].healthy, r.points[1].failed, r.points[1].unknown),
            (3, 0, 1)
        );
        assert_eq!(
            (r.points[2].healthy, r.points[2].failed, r.points[2].unknown),
            (3, 1, 0)
        );
        assert_eq!(r.point_denominator_instances, [1, 2, 2]);
        assert_eq!(r.joint_denominator_instances, 1);
        assert_eq!(r.points[0].denominator(), 3);
        assert_eq!(r.points[0].health_rate(), Some(1.0));
        assert_eq!(r.points[0].unknown_rate(), Some(0.25));
        assert_eq!(r.points[0].coverage(), Some(0.75));
        assert_eq!(r.points[2].health_rate(), Some(0.75));
        assert_eq!(
            (r.joint.healthy, r.joint.failed, r.joint.unknown),
            (1, 1, 2)
        );
        assert_eq!(r.joint.denominator(), 2);
        assert_eq!(r.joint.health_rate(), Some(0.5));
        assert_eq!(r.joint.coverage(), Some(0.5));
        assert_eq!(r.population.unseen, Some(2));
        assert_eq!(r.population.eligible_coverage, Some(4.0 / 6.0));
        assert_eq!(
            r.population_point_coverage(Point::OneSecond),
            Some(3.0 / 6.0)
        );
        assert_eq!(r.population_point_unknown(Point::OneSecond), Some(3));
        assert_eq!(r.population_joint_coverage(), Some(2.0 / 6.0));
        assert_eq!(r.population_joint_unknown(), Some(4));
        let unknown = m.report(Population::Unknown).unwrap();
        assert_eq!(unknown.population_point_coverage(Point::OneSecond), None);
        assert_eq!(unknown.population_joint_unknown(), None);
    }
    #[test]
    fn pending_empty_population_and_system_restart() {
        let mut m = setup();
        let empty = m.report(Population::Enumerated(&[])).unwrap();
        assert_eq!(empty.population.total, Some(0));
        assert_eq!(empty.population.eligible_coverage, None);
        assert_eq!(empty.population_joint_coverage(), None);
        assert_eq!(empty.joint.health_rate(), None);
        register_timeout(&mut m, 1, 5);
        assert_eq!(
            m.point_outcome(e(1), Point::OneSecond),
            Some(u(UnknownReason::Pending))
        );
        m.interrupt(e(1), 6, CensorReason::SystemRestart).unwrap();
        for p in Point::ALL {
            assert_eq!(
                m.point_outcome(e(1), p),
                Some(c(CensorReason::SystemRestart))
            );
        }
        assert_eq!(
            m.observe(e(1), Point::OneSecond, 1005, healthy()),
            Err(Error::AlreadyObserved)
        );
        let r = m.report(Population::Unknown).unwrap();
        assert_eq!(
            r.joint.reasons[&Indeterminate::Censored(CensorReason::SystemRestart)],
            1
        );
        assert_eq!(r.joint.failed, 0);
    }
    #[test]
    fn instance_and_monitor_interruptions_cover_concurrent_events() {
        let mut m = setup();
        m.register_instance(s(1), i(2), 3).unwrap();
        m.verified_baseline(s(1), i(2), 3).unwrap();
        m.register_event(e(1), s(1), i(1), 4).unwrap();
        m.register_event(e(2), s(1), i(1), 4).unwrap();
        m.register_event(e(3), s(1), i(2), 4).unwrap();
        for n in 1..=3 {
            m.timeout(e(n), 5, Delivery::Confirmed).unwrap();
        }
        m.observe(e(1), Point::OneSecond, 1005, healthy()).unwrap();
        m.interrupt_instance(i(1), 1005, CensorReason::ActiveStop)
            .unwrap();
        assert_eq!(
            m.point_outcome(e(1), Point::OneSecond),
            Some(Outcome::Healthy)
        );
        assert_eq!(
            m.point_outcome(e(2), Point::OneSecond),
            Some(c(CensorReason::ActiveStop))
        );
        assert_eq!(
            m.point_outcome(e(1), Point::TenSeconds),
            Some(c(CensorReason::ActiveStop))
        );
        assert_eq!(
            m.point_outcome(e(3), Point::OneSecond),
            Some(u(UnknownReason::Pending))
        );
        assert_eq!(
            m.verified_baseline(s(1), i(1), 1005),
            Err(Error::InstanceRetired)
        );
        m.register_event(e(4), s(1), i(1), 1005).unwrap();
        m.timeout(e(4), 1006, Delivery::Confirmed).unwrap();
        assert_eq!(
            m.report(Population::Unknown).unwrap().exclusions[&Exclusion::NoPriorBaseline],
            1
        );
        m.interrupt_all(1006, CensorReason::MonitorRestart).unwrap();
        assert_eq!(m.advance(1007), Err(Error::EpochClosed));
        assert_eq!(
            m.point_outcome(e(3), Point::OneSecond),
            Some(c(CensorReason::MonitorRestart))
        );
        assert_eq!(
            m.point_outcome(e(3), Point::TenSeconds),
            Some(c(CensorReason::MonitorRestart))
        );
        assert_eq!(
            m.point_outcome(e(2), Point::TenSeconds),
            Some(c(CensorReason::ActiveStop))
        );
    }
    #[test]
    fn timestamps_and_duplicate_registrations_are_checked() {
        let mut m = setup();
        assert_eq!(m.register_session(s(1), 3), Err(Error::DuplicateSession));
        assert_eq!(
            m.register_instance(s(1), i(1), 3),
            Err(Error::DuplicateInstance)
        );
        assert_eq!(
            m.register_instance(s(2), i(2), 3),
            Err(Error::UnknownSession)
        );
        assert_eq!(
            m.verified_baseline(s(2), i(1), 3),
            Err(Error::WrongInstance)
        );
        assert_eq!(m.advance(2), Err(Error::TimeWentBackwards));
        m.register_event(e(1), s(1), i(1), 4).unwrap();
        assert_eq!(
            m.timeout(e(1), 4, Delivery::Confirmed),
            Err(Error::TooEarly)
        );
        assert_eq!(
            m.timeout(e(1), u64::MAX, Delivery::Confirmed),
            Err(Error::TimeOverflow)
        );
        m.verified_baseline(s(1), i(1), 5).unwrap();
        m.timeout(e(1), 5, Delivery::Confirmed).unwrap();
        assert_eq!(m.report(Population::Unknown).unwrap().eligible_events, 1);
    }
}
