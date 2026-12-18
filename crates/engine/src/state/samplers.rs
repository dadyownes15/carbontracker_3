//! When each provider is read, and how far its data reaches.
//!
//! Each provider has a watermark: every cut up to it has been read past. A
//! segment is accounted once the providers it reads reach its end. A read
//! records the latest cut placed when it starts, and lands raising the
//! watermark to it. No requests: a burst of cuts asks for one read.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::domain::{Cooldown, Failure, Observation, ProviderError, ProviderId, SourceId, Timestamp};
use crate::ports::outbound::{ProviderResponse, Reading};

/// What a provider's sources are, which decides whether a cut waits for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// A cut waits for a read started after it (AC/MEAS-100).
    Power,
    /// A cut is covered for one cooldown past the last read (AC/MEAS-101).
    Intensity,
}

/// How one provider is read: from the provider and the config.
#[derive(Debug, Clone)]
pub(crate) struct SamplerConfig {
    pub role: Role,
    pub cooldown: Cooldown,
    pub timeout: Duration,
    /// Read when nothing has for this long: `max(readout_interval, cooldown)`.
    pub watchdog: Duration,
    /// The sources it serves, sorted.
    pub serves: Vec<SourceId>,
}

/// A read that came back, as the shell hands it in.
#[derive(Debug)]
pub(crate) struct ReadResult {
    pub provider: ProviderId,
    /// When the read returned: lateness is judged on this (AC/MEAS-98).
    pub returned_at: Instant,
    pub outcome: ReadOutcome,
}

#[derive(Debug)]
pub(crate) enum ReadOutcome {
    Read(Result<ProviderResponse, ProviderError>),
    /// The read panicked, with its message.
    Panicked(String),
}

/// What a read observed, per source it serves.
pub(crate) type Observed = HashMap<SourceId, Observation>;

/// A read that landed: who, and what it observed.
pub(crate) struct Landed {
    pub provider: ProviderId,
    pub outcomes: Observed,
}

struct InFlight {
    started: Instant,
    /// The latest cut when it started: the cuts it covers.
    covers: Timestamp,
    /// Past its timeout: already landed as timed out; its result is dropped.
    abandoned: bool,
}

struct Sampler {
    config: SamplerConfig,
    /// When its latest read started.
    last_start: Option<Instant>,
    in_flight: Option<InFlight>,
    /// Every cut up to here has been read past; `None` until a read lands.
    watermark: Option<Timestamp>,
    /// The latest cut not covered yet, if any.
    wanted_through: Option<Timestamp>,
    /// Never read again: it panicked, or a `Never` provider answered.
    exhausted: bool,
    /// The sources it has answered with samples, over every read: a `Never`
    /// provider is exhausted once this holds every source it serves.
    answered: HashSet<SourceId>,
}

impl Sampler {
    fn reach(&self) -> Option<Timestamp> {
        if self.exhausted {
            return Some(Timestamp::MAX_UTC);
        }
        let watermark = self.watermark?;
        Some(match (self.config.role, self.config.cooldown) {
            (Role::Intensity, Cooldown::After(cooldown)) => {
                watermark + chrono::TimeDelta::from_std(cooldown).unwrap_or(chrono::TimeDelta::MAX)
            }
            _ => watermark,
        })
    }

    fn covers(&self, at: Timestamp) -> bool {
        self.reach().is_some_and(|reach| reach >= at)
    }

    /// Whether a read may start at `now`.
    fn is_due(&self, now: Instant) -> bool {
        !self.exhausted && self.in_flight.is_none() && self.last_start.is_none_or(|_| self.earliest_start().is_some_and(|at| at <= now))
    }

    /// The earliest a new read may start after the last one; `None` if none
    /// may, or none has started yet (then one is due at once).
    fn earliest_start(&self) -> Option<Instant> {
        if self.exhausted || self.in_flight.is_some() {
            return None;
        }
        let last = self.last_start?;
        let watchdog = last + self.config.watchdog;
        if self.wanted_through.is_some() {
            let cooldown = match self.config.cooldown {
                Cooldown::After(cooldown) => cooldown,
                Cooldown::Never => Duration::ZERO,
            };
            Some((last + cooldown).min(watchdog))
        } else {
            Some(watchdog)
        }
    }

    fn raise(&mut self, to: Timestamp) {
        self.watermark = Some(self.watermark.map_or(to, |watermark| watermark.max(to)));
        if self.wanted_through.is_some_and(|wanted| self.covers(wanted)) {
            self.wanted_through = None;
        }
    }

    /// Time out the read that covered up to `covers`: it lands `TimedOut`,
    /// and every cut it covered, and every cut waiting on it, is covered on
    /// held values. One path for a deadline handled first and a read back
    /// past it first, so the order changes nothing (AC/MEAS-56, AC/MEAS-98).
    fn time_out(&mut self, covers: Timestamp) -> Observed {
        self.raise(covers);
        if let Some(wanted) = self.wanted_through.take() {
            self.raise(wanted);
        }
        self.fail_all(Failure::TimedOut)
    }

    fn fail_all(&self, failure: Failure) -> Observed {
        self.config.serves.iter().map(|&source| (source, Observation::Failed(failure.clone()))).collect()
    }
}

/// Every provider's sampler.
pub(crate) struct Samplers {
    samplers: HashMap<ProviderId, Sampler>,
}

impl Samplers {
    /// Every provider unread: each is due a first read at once.
    pub(crate) fn new(providers: HashMap<ProviderId, SamplerConfig>) -> Self {
        let samplers = providers
            .into_iter()
            .map(|(id, config)| {
                let sampler = Sampler {
                    config,
                    last_start: None,
                    in_flight: None,
                    watermark: None,
                    wanted_through: None,
                    exhausted: false,
                    answered: HashSet::new(),
                };
                (id, sampler)
            })
            .collect();
        Self { samplers }
    }

    /// A cut at `at` needs `provider` to reach it. If it does not, ask for a
    /// read; a provider that cannot be read (its read abandoned, or
    /// exhausted) covers it at once, on held values.
    pub(crate) fn want_through(&mut self, provider: ProviderId, at: Timestamp) {
        let Some(sampler) = self.samplers.get_mut(&provider) else { return };
        if sampler.covers(at) {
            return;
        }
        if sampler.in_flight.as_ref().is_some_and(|read| read.abandoned) {
            sampler.raise(at);
            return;
        }
        sampler.wanted_through = Some(sampler.wanted_through.map_or(at, |wanted| wanted.max(at)));
    }

    /// Whether `provider` reaches `at`. A provider not read by this tracker
    /// reaches everything.
    pub(crate) fn covers(&self, provider: ProviderId, at: Timestamp) -> bool {
        self.samplers.get(&provider).is_none_or(|sampler| sampler.covers(at))
    }

    /// Start every read due at `now`, each covering `latest_cut`. Returns
    /// the providers to read.
    pub(crate) fn start_due(&mut self, now: Instant, latest_cut: Timestamp) -> Vec<ProviderId> {
        let mut started: Vec<ProviderId> = Vec::new();
        for (&id, sampler) in &mut self.samplers {
            if sampler.is_due(now) {
                sampler.last_start = Some(now);
                sampler.in_flight = Some(InFlight { started: now, covers: latest_cut, abandoned: false });
                started.push(id);
            }
        }
        started.sort();
        started
    }

    /// Take a read that came back, as of `latest_cut`. Returns what it
    /// observed, or `None` for an abandoned read: it already landed timed
    /// out, so its result is dropped. One that panicked still exhausts its
    /// provider, which went with the panic (AC/MEAS-57).
    pub(crate) fn take_returned(&mut self, result: ReadResult, latest_cut: Timestamp) -> Option<Landed> {
        let sampler = self.samplers.get_mut(&result.provider)?;
        let read = sampler.in_flight.take()?;
        if read.abandoned {
            if matches!(result.outcome, ReadOutcome::Panicked(_)) {
                sampler.exhausted = true;
            }
            return None;
        }
        if result.returned_at > read.started + sampler.config.timeout {
            // Back past its deadline, handled before it: as if the deadline
            // had been handled first, then this result (AC/MEAS-98).
            if matches!(result.outcome, ReadOutcome::Panicked(_)) {
                sampler.exhausted = true;
            }
            return Some(Landed { provider: result.provider, outcomes: sampler.time_out(read.covers) });
        }
        let outcomes = {
            match result.outcome {
                ReadOutcome::Read(read) => {
                    let (outcomes, _) = observe(&sampler.config.serves, read);
                    if sampler.config.cooldown == Cooldown::Never {
                        // Counted over every read, not this one alone (AC/MEAS-15).
                        sampler.answered.extend(outcomes.iter().filter_map(|(&source, observation)| {
                            matches!(observation, Observation::Samples(_)).then_some(source)
                        }));
                        sampler.exhausted = sampler.config.serves.iter().all(|source| sampler.answered.contains(source));
                    }
                    outcomes
                }
                ReadOutcome::Panicked(message) => {
                    sampler.exhausted = true;
                    sampler.fail_all(Failure::Panicked(message))
                }
            }
        };
        // Samples stamped past the cut it covers reach further, never past
        // the latest cut placed now.
        let reached = sampler
            .config
            .serves
            .iter()
            .map(|source| match outcomes.get(source) {
                Some(Observation::Samples(samples)) => samples.iter().map(|s| *s.observed_at()).max(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .and_then(|newest| newest.into_iter().min())
            .map(|newest| newest.min(latest_cut));
        sampler.raise(reached.map_or(read.covers, |reached| reached.max(read.covers)));
        Some(Landed { provider: result.provider, outcomes })
    }

    /// Abandon every read past its timeout at `now`: each lands timed out,
    /// covering what it would have.
    pub(crate) fn expire_overdue(&mut self, now: Instant) -> Vec<Landed> {
        let mut landed = Vec::new();
        for (&provider, sampler) in &mut self.samplers {
            let Some(read) = sampler.in_flight.as_mut() else { continue };
            if read.abandoned || now < read.started + sampler.config.timeout {
                continue;
            }
            read.abandoned = true;
            let covers = read.covers;
            landed.push(Landed { provider, outcomes: sampler.time_out(covers) });
        }
        landed.sort_by_key(|landed| landed.provider);
        landed
    }

    /// The earliest moment [Samplers::start_due] or
    /// [Samplers::expire_overdue] has work.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.samplers
            .values()
            .filter_map(|sampler| match &sampler.in_flight {
                Some(read) if !read.abandoned => Some(read.started + sampler.config.timeout),
                Some(_) => None,
                None => sampler.earliest_start(),
            })
            .min()
    }

    /// `provider`'s cooldown, if it has one.
    pub(crate) fn cooldown(&self, provider: ProviderId) -> Option<Duration> {
        match self.samplers.get(&provider)?.config.cooldown {
            Cooldown::After(cooldown) => Some(cooldown),
            Cooldown::Never => None,
        }
    }
}

/// The observation for each source `serves` lists, from what a read
/// returned, and whether it answered every one of them with samples. A
/// source left out is [Failure::Unanswered]; one it does not serve is
/// dropped; a read that failed as a whole fails every source (AC/MEAS-59).
pub(crate) fn observe(serves: &[SourceId], result: Result<ProviderResponse, ProviderError>) -> (Observed, bool) {
    let response = match result {
        Ok(response) => response,
        Err(error) => {
            let failed = serves.iter().map(|&source| (source, Observation::Failed(Failure::Provider(error.clone()))));
            return (failed.collect(), false);
        }
    };
    let observations: Observed = serves
        .iter()
        .map(|&source| {
            let observation = match response.get(source) {
                Some(Reading::Samples(samples)) if !samples.is_empty() => Observation::Samples(samples.clone()),
                Some(Reading::Samples(_) | Reading::Unchanged) => Observation::Unchanged,
                Some(Reading::Failed(error)) => Observation::Failed(Failure::Provider(error.clone())),
                None => Observation::Failed(Failure::Unanswered),
            };
            (source, observation)
        })
        .collect();
    let complete = observations.values().all(|observation| matches!(observation, Observation::Samples(_)));
    (observations, complete)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Sample;

    const GPU: ProviderId = ProviderId(1);

    /// The GPU's two sources.
    fn served(slot: u16) -> SourceId {
        SourceId::new(GPU, slot)
    }

    /// A source of another provider.
    fn foreign() -> SourceId {
        SourceId::new(ProviderId(9), 0)
    }

    /// `ms` milliseconds after the epoch, on the cuts' clock.
    fn at(ms: i64) -> Timestamp {
        chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::milliseconds(ms)
    }

    fn sample(ms: i64) -> Sample {
        Sample::new(at(ms), 1.0)
    }

    fn serves() -> Vec<SourceId> {
        vec![served(0), served(1)]
    }

    // ── observe ──────────────────────────────────────────────────────────

    /// AC/ENG-46, AC/MEAS-23, AC/MEAS-59
    #[test]
    fn a_source_left_out_is_unanswered_and_a_foreign_one_is_dropped() {
        let mut response = ProviderResponse::new();
        response.samples(served(0), vec![sample(0)]).samples(foreign(), vec![sample(0)]);

        let (observed, complete) = observe(&serves(), Ok(response));
        assert_eq!(
            observed,
            HashMap::from([
                (served(0), Observation::Samples(vec![sample(0)])),
                (served(1), Observation::Failed(Failure::Unanswered)),
            ])
        );
        assert!(!complete);
    }

    /// AC/ENG-46, AC/MEAS-22, AC/MEAS-23, AC/MEAS-59
    #[test]
    fn a_read_that_fails_as_a_whole_fails_every_served_source() {
        let error = ProviderError::Unavailable("driver unloaded".to_owned());
        let (observed, complete) = observe(&serves(), Err(error.clone()));
        let failed = Observation::Failed(Failure::Provider(error));
        assert_eq!(observed, HashMap::from([(served(0), failed.clone()), (served(1), failed)]));
        assert!(!complete);
    }

    /// AC/MEAS-22, AC/ENG-49
    #[test]
    fn a_source_the_provider_failed_fails_alone() {
        let error = ProviderError::Denied("no root".to_owned());
        let mut response = ProviderResponse::new();
        response.samples(served(0), vec![sample(0)]).insert(served(1), Reading::Failed(error.clone()));

        let (observed, complete) = observe(&serves(), Ok(response));
        assert_eq!(
            observed,
            HashMap::from([
                (served(0), Observation::Samples(vec![sample(0)])),
                (served(1), Observation::Failed(Failure::Provider(error))),
            ])
        );
        assert!(!complete);
    }

    /// AC/ENG-47, AC/ENG-48, AC/MEAS-17, AC/MEAS-18: samples are samples;
    /// unchanged, or samples that are empty, are nothing new.
    #[test]
    fn samples_land_as_samples_and_unchanged_or_empty_as_unchanged() {
        for nothing_new in [Reading::Unchanged, Reading::Samples(Vec::new())] {
            let mut response = ProviderResponse::new();
            response.samples(served(0), vec![sample(0), sample(5)]).insert(served(1), nothing_new.clone());

            let (observed, complete) = observe(&serves(), Ok(response));
            assert_eq!(
                observed,
                HashMap::from([
                    (served(0), Observation::Samples(vec![sample(0), sample(5)])),
                    (served(1), Observation::Unchanged),
                ]),
                "{nothing_new:?}"
            );
            assert!(!complete, "{nothing_new:?} answered no samples");
        }
    }

    /// AC/MEAS-15, AC/MEAS-59: a read is complete only when every source it
    /// serves has samples; a foreign entry neither makes nor breaks it.
    #[test]
    fn a_read_is_complete_only_when_every_served_source_has_samples() {
        let mut response = ProviderResponse::new();
        response.samples(served(0), vec![sample(0)]).samples(foreign(), vec![sample(0)]);
        assert!(!observe(&serves(), Ok(response.clone())).1, "one source unanswered");

        response.samples(served(1), vec![sample(0)]);
        let (observed, complete) = observe(&serves(), Ok(response));
        assert!(complete);
        assert_eq!(observed.len(), 2, "the foreign entry is dropped");
    }

    // ── the samplers ─────────────────────────────────────────────────────

    /// One GPU provider serving both sources, read as power.
    fn samplers(cooldown: Cooldown, timeout: Duration, watchdog: Duration) -> Samplers {
        let config = SamplerConfig { role: Role::Power, cooldown, timeout, watchdog, serves: serves() };
        Samplers::new(HashMap::from([(GPU, config)]))
    }

    /// Drives [Samplers] with `Instant`s `ms` after a base.
    struct Clock(Instant);

    impl Clock {
        fn now(&self, ms: u64) -> Instant {
            self.0 + Duration::from_millis(ms)
        }

        /// The GPU read returned at `ms`, answering `response`.
        fn returned(&self, response: Result<ProviderResponse, ProviderError>, ms: u64) -> ReadResult {
            ReadResult { provider: GPU, returned_at: self.now(ms), outcome: ReadOutcome::Read(response) }
        }
    }

    /// Both sources answered with a sample at `ms`.
    fn complete(ms: i64) -> Result<ProviderResponse, ProviderError> {
        let mut response = ProviderResponse::new();
        response.samples(served(0), vec![sample(ms)]).samples(served(1), vec![sample(ms)]);
        Ok(response)
    }

    /// Only the first source answered with a sample at `ms`; the second
    /// had nothing new.
    fn incomplete(ms: i64) -> Result<ProviderResponse, ProviderError> {
        let mut response = ProviderResponse::new();
        response.samples(served(0), vec![sample(ms)]).insert(served(1), Reading::Unchanged);
        Ok(response)
    }

    /// AC/MEAS-62: the watchdog waits while a read is out, and reads as
    /// soon as none is and the period has passed.
    #[test]
    fn the_watchdog_waits_for_a_read_out_and_reads_once_it_returns() {
        let clock = Clock(Instant::now());
        let mut samplers =
            samplers(Cooldown::After(Duration::from_millis(500)), Duration::from_secs(5), Duration::from_secs(1));
        assert_eq!(samplers.start_due(clock.now(0), at(0)), vec![GPU]);

        // Past the watchdog's period, the read is still out: nothing starts,
        // and the next deadline is the read's timeout, not the watchdog.
        assert!(samplers.start_due(clock.now(3_000), at(0)).is_empty());
        assert_eq!(samplers.next_deadline(), Some(clock.now(5_000)));

        assert!(samplers.take_returned(clock.returned(complete(0), 3_000), at(0)).is_some());
        assert_eq!(samplers.next_deadline(), Some(clock.now(1_000)), "the period passed while it was out");
        assert_eq!(samplers.start_due(clock.now(3_000), at(0)), vec![GPU], "read at once");

        // A read that returns inside the period waits for it, exactly.
        assert!(samplers.take_returned(clock.returned(complete(3_000), 3_100), at(0)).is_some());
        assert!(samplers.start_due(clock.now(3_999), at(0)).is_empty());
        assert_eq!(samplers.start_due(clock.now(4_000), at(0)), vec![GPU]);
    }

    /// AC/MEAS-63: ticks missed while nothing woke the samplers are skipped:
    /// one read, and the next a full period after it.
    #[test]
    fn a_missed_watchdog_tick_is_skipped_not_caught_up() {
        let clock = Clock(Instant::now());
        let mut samplers = samplers(Cooldown::After(Duration::ZERO), Duration::from_secs(10), Duration::from_secs(1));
        assert_eq!(samplers.start_due(clock.now(0), at(0)), vec![GPU]);
        samplers.take_returned(clock.returned(complete(0), 10), at(0));

        // Ticks at 1, 2 and 3 s were missed.
        assert_eq!(samplers.start_due(clock.now(3_500), at(0)), vec![GPU]);
        samplers.take_returned(clock.returned(complete(3_500), 3_510), at(0));
        assert!(samplers.start_due(clock.now(3_510), at(0)).is_empty(), "no catching up");
        assert_eq!(samplers.next_deadline(), Some(clock.now(4_500)));
    }

    /// AC/MEAS-15, AC/MEAS-58, AC/MEAS-62, AC/MEAS-65: a `Never` provider
    /// whose read is incomplete is read again at its watchdog; once a read
    /// answers every source with samples, it covers everything and is never
    /// read again.
    #[test]
    fn a_never_provider_is_read_at_its_watchdog_until_complete_then_never() {
        let clock = Clock(Instant::now());
        let mut samplers = samplers(Cooldown::Never, Duration::from_secs(5), Duration::from_secs(1));
        assert_eq!(samplers.start_due(clock.now(0), at(0)), vec![GPU]);
        samplers.take_returned(clock.returned(incomplete(0), 10), at(0));
        assert!(!samplers.covers(GPU, at(10_000)));
        assert_eq!(samplers.next_deadline(), Some(clock.now(1_000)));
        assert!(samplers.start_due(clock.now(999), at(0)).is_empty());
        assert_eq!(samplers.start_due(clock.now(1_000), at(0)), vec![GPU], "read again at its watchdog");

        samplers.take_returned(clock.returned(complete(1_000), 1_010), at(0));
        assert!(samplers.covers(GPU, Timestamp::MAX_UTC), "covers every cut");
        assert_eq!(samplers.next_deadline(), None);
        samplers.want_through(GPU, at(100_000));
        assert!(samplers.start_due(clock.now(100_000), at(100_000)).is_empty(), "never read again");
    }

    /// AC/MEAS-15, AC/MEAS-58, AC/ENG-47, AC/ENG-48: a `Never` provider that
    /// answered one source with samples, then the other while the first
    /// had nothing new, has answered every source with samples.
    #[test]
    fn a_never_provider_that_answered_every_source_across_reads_is_read_no_more() {
        let clock = Clock(Instant::now());
        let mut samplers = samplers(Cooldown::Never, Duration::from_secs(5), Duration::from_secs(1));
        samplers.start_due(clock.now(0), at(0));
        samplers.take_returned(clock.returned(incomplete(0), 10), at(0));
        assert_eq!(samplers.start_due(clock.now(1_000), at(0)), vec![GPU]);
        let mut response = ProviderResponse::new();
        response.insert(served(0), Reading::Unchanged).samples(served(1), vec![sample(1_000)]);
        samplers.take_returned(clock.returned(Ok(response), 1_010), at(0));

        assert!(samplers.covers(GPU, Timestamp::MAX_UTC));
        assert!(samplers.start_due(clock.now(100_000), at(0)).is_empty());
    }

    /// AC/MEAS-56: while a read is abandoned, a cut is covered at once and
    /// starts nothing; its late result is dropped, and reading resumes.
    #[test]
    fn an_abandoned_read_covers_cuts_at_once_and_its_late_result_is_dropped() {
        let clock = Clock(Instant::now());
        let mut samplers =
            samplers(Cooldown::After(Duration::from_secs(1)), Duration::from_secs(2), Duration::from_secs(10));
        assert_eq!(samplers.start_due(clock.now(0), at(0)), vec![GPU]);
        samplers.want_through(GPU, at(100));
        assert!(!samplers.covers(GPU, at(100)));

        let landed = samplers.expire_overdue(clock.now(2_000));
        assert_eq!(landed.len(), 1);
        let timed_out = Observation::Failed(Failure::TimedOut);
        assert_eq!(landed[0].outcomes, HashMap::from([(served(0), timed_out.clone()), (served(1), timed_out)]));
        assert!(samplers.covers(GPU, at(100)), "the cut waiting on it is covered");
        assert_eq!(samplers.next_deadline(), None, "nothing to wait for while it hangs");

        samplers.want_through(GPU, at(3_000));
        assert!(samplers.covers(GPU, at(3_000)), "covered at once, on held values");
        assert!(samplers.start_due(clock.now(3_000), at(3_000)).is_empty(), "no read starts while one is out");

        // The hung read returns: dropped.
        assert!(samplers.take_returned(clock.returned(complete(0), 5_000), at(3_000)).is_none());
        assert!(samplers.covers(GPU, at(3_000)));

        // Reading resumes: a later cut asks for a read, which starts at once.
        samplers.want_through(GPU, at(6_000));
        assert!(!samplers.covers(GPU, at(6_000)));
        assert_eq!(samplers.start_due(clock.now(6_000), at(6_000)), vec![GPU]);
        let landed = samplers.take_returned(clock.returned(complete(6_000), 6_010), at(6_000)).expect("lands");
        assert!(matches!(landed.outcomes[&served(0)], Observation::Samples(_)));
        assert!(samplers.covers(GPU, at(6_000)));
    }
}
