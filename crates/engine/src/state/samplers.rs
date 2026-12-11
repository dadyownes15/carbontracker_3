//! When each provider is read, and how far its data reaches.
//!
//! Each provider has a watermark: every cut up to it has been read past. A
//! segment is accounted once the providers it reads reach its end. A read
//! records the latest cut placed when it starts, and lands raising the
//! watermark to it. No requests: a burst of cuts asks for one read.

use std::collections::HashMap;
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
        let outcomes = if result.returned_at > read.started + sampler.config.timeout {
            sampler.fail_all(Failure::TimedOut)
        } else {
            match result.outcome {
                ReadOutcome::Read(read) => {
                    let (outcomes, complete) = observe(&sampler.config.serves, read);
                    if complete && sampler.config.cooldown == Cooldown::Never {
                        sampler.exhausted = true;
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
            sampler.raise(covers);
            // Cuts already waiting on it are covered too, as failed.
            if let Some(wanted) = sampler.wanted_through.take() {
                sampler.raise(wanted);
            }
            landed.push(Landed { provider, outcomes: sampler.fail_all(Failure::TimedOut) });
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
