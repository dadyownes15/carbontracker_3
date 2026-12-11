//! The model suite: generated sessions through the tracker state, one input
//! at a time, with time as input (AC/TST-31). The world is constant, so
//! what the session should measure is known by construction (AC/TST-22).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::*;
use crate::domain::{
    Cooldown, Failure, Fidelity, GridLocation, IntensityUnit, Observation, PowerDomain, PowerScope,
    PowerUsageEffectiveness, ProviderError, ProviderId, Sample, SampleKind, SourceCatalog, SourceDescription,
    SourceId, SourceSelection, SpanId, Timestamp, TrackerCommand, Work,
};
use crate::ports::outbound::ProviderResponse;

const TIMEOUT_MS: u64 = 2_000;
const GRID: ProviderId = ProviderId(100);

fn at(ms: u64) -> Timestamp {
    chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::milliseconds(ms as i64)
}

fn at_us(us: u64) -> Timestamp {
    chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::microseconds(us as i64)
}

/// Microseconds since the epoch: every stamp the test gives is a whole µs.
fn micros(at: Timestamp) -> u64 {
    (at - chrono::DateTime::UNIX_EPOCH).num_microseconds().expect("in range") as u64
}

/// One power provider of the generated host: one source drawing `watts`.
#[derive(Debug, Clone)]
struct PowerProvider {
    cooldown_ms: Option<u64>,
    watts: f64,
    domain: PowerDomain,
}

#[derive(Debug, Clone)]
struct Host {
    powers: Vec<PowerProvider>,
    /// A grid intensity paired with every power source, in g/kWh.
    grid: Option<f64>,
    pue: f64,
}

impl Host {
    fn source(index: usize) -> SourceId {
        SourceId::new(ProviderId(index + 1), 0)
    }
}

fn host() -> impl Strategy<Value = Host> {
    let domain = prop_oneof![Just(PowerDomain::Gpu), Just(PowerDomain::Cpu), Just(PowerDomain::Ram)];
    let cooldown = prop_oneof![
        4 => prop_oneof![Just(100u64), Just(1_000), Just(50)].prop_map(Some),
        1 => Just(None),
    ];
    let power = (cooldown, 1.0..400.0f64, domain)
        .prop_map(|(cooldown_ms, watts, domain)| PowerProvider { cooldown_ms, watts, domain });
    let pue = prop_oneof![Just(1.0), Just(1.2), Just(PowerUsageEffectiveness::UPTIME_2023.get())];
    (prop::collection::vec(power, 1..4), prop::option::of(10.0..800.0f64), pue)
        .prop_map(|(powers, grid, pue)| Host { powers, grid, pue })
}

/// What a returning read brings.
#[derive(Debug, Clone, Copy)]
enum Outcome {
    Samples,
    Unchanged,
    Failed,
    Panicked,
}

/// A command, and the finish, carry `offset`: the caller stamps it that many
/// µs past the current millisecond, so a start can land within 1 ms of the
/// cut before it, or a cut before the latest one (AC/PROF-6, AC/PROF-53).
#[derive(Debug, Clone)]
enum Step {
    /// Start the next span under the `parent`-th open span, or the root.
    Start { parent: Option<usize>, only: Option<usize>, offset: u64 },
    Stop(usize, u64),
    Mark(usize, u64),
    /// Time passes; due reads start and overdue ones time out.
    Advance(u64),
    /// The `which`-th read out, timed out or not, returns now and is handled
    /// `lag` ms later.
    Return { which: usize, outcome: Outcome, lag: u64 },
    Finish(u64),
}

#[derive(Debug, Clone)]
struct Reference {
    host: Host,
    now: u64,
    next_id: usize,
    /// Open spans, by id.
    open: Vec<usize>,
    finished: bool,
}

struct Model;

impl ReferenceStateMachine for Model {
    type State = Reference;
    type Transition = Step;

    fn init_state() -> BoxedStrategy<Reference> {
        host().prop_map(|host| Reference { host, now: 0, next_id: 1, open: Vec::new(), finished: false }).boxed()
    }

    fn transitions(state: &Reference) -> BoxedStrategy<Step> {
        let open = state.open.len();
        let powers = state.host.powers.len();
        let outcome = prop_oneof![
            12 => Just(Outcome::Samples),
            2 => Just(Outcome::Unchanged),
            2 => Just(Outcome::Failed),
            1 => Just(Outcome::Panicked),
        ];
        let offset = || prop_oneof![3 => Just(0u64), 3 => 1..999u64, 1 => Just(999u64), 1 => Just(1_000u64)];
        let start = (prop::option::of(0..open.max(1)), prop::option::of(0..powers), offset())
            .prop_map(move |(parent, only, offset)| Step::Start { parent: parent.filter(|_| open > 0), only, offset });
        let advance = prop_oneof![1..50u64, 50..1_500u64, Just(TIMEOUT_MS + 1)].prop_map(Step::Advance);
        let returned = (0..4usize, outcome, prop_oneof![4 => Just(0u64), 1 => 0..3_000u64])
            .prop_map(|(which, outcome, lag)| Step::Return { which, outcome, lag });
        let finish = offset().prop_map(Step::Finish);
        if open == 0 {
            prop_oneof![4 => start, 4 => advance, 6 => returned, 1 => finish].boxed()
        } else {
            prop_oneof![
                4 => start,
                3 => (0..open, offset()).prop_map(|(index, offset)| Step::Stop(index, offset)),
                3 => (0..open, offset()).prop_map(|(index, offset)| Step::Mark(index, offset)),
                4 => advance,
                6 => returned,
                1 => finish,
            ]
            .boxed()
        }
    }

    fn preconditions(state: &Reference, step: &Step) -> bool {
        match step {
            Step::Stop(index, _) | Step::Mark(index, _) => *index < state.open.len(),
            Step::Start { parent, only, .. } => {
                parent.is_none_or(|p| p < state.open.len()) && only.is_none_or(|o| o < state.host.powers.len())
            }
            _ => true,
        }
    }

    fn apply(mut state: Reference, step: &Step) -> Reference {
        match step {
            Step::Start { .. } => {
                if !state.finished {
                    state.open.push(state.next_id);
                }
                state.next_id += 1;
            }
            // A stop closes the span's open descendants too; the model does
            // not track the tree, so it forgets only the span: commands on a
            // closed descendant are refused, which is fine.
            Step::Stop(index, _) => {
                state.open.remove(*index);
            }
            Step::Mark(..) => {}
            Step::Advance(ms) => state.now += ms,
            Step::Return { lag, .. } => state.now += lag,
            Step::Finish(_) => {
                state.finished = true;
                state.open.clear();
            }
        }
        state
    }
}

/// A read the tracker asked for that has not come back.
#[derive(Debug, Clone, Copy)]
struct Out {
    provider: ProviderId,
    /// When it started, in ms.
    started: u64,
    /// Past its timeout: it landed timed out, and may still come back.
    abandoned: bool,
}

/// The tracker state, and what the test saw it do.
struct Driven {
    state: TrackerState,
    base: Instant,
    now: u64,
    host: Host,
    /// Reads out, oldest first, the abandoned ones included.
    out: Vec<Out>,
    /// When each provider's latest read started.
    last_start: HashMap<ProviderId, u64>,
    settled: HashSet<SpanId>,
    /// Each started span's parent: every span whose start was not refused.
    parents: HashMap<SpanId, Option<SpanId>>,
    /// Each started span's selection.
    selections: HashMap<SpanId, SourceSelection>,
    ended: Option<crate::domain::SessionReport>,
    /// Per provider, whether a read of it ever landed samples.
    sampled: HashSet<ProviderId>,
    /// Providers never to be read again: one panicked, or a `Never` one
    /// answered its source with samples.
    exhausted: HashSet<ProviderId>,
    /// In µs, like the cuts.
    opened_at: u64,
    /// Where the finish was placed, in µs.
    finished_at: Option<u64>,
    /// The latest cut placed, in µs, from what the tracker announced.
    latest_cut: u64,
    /// The stamp of the command being handled, in µs.
    stamp: Option<u64>,
    /// Providers whose read landed timed out in the latest input.
    timed_out: HashSet<ProviderId>,
    /// How many reads have landed.
    landings: usize,
    /// The reference's open spans before the step being applied.
    open: Vec<usize>,
    /// What this case exercised.
    seen: Seen,
}

/// Every figure in `usage` is non-negative.
fn assert_non_negative(usage: &crate::domain::accounting::Usage, what: &str) {
    assert!(usage.energy.get() >= 0.0, "AC/TST-28: {what} used {} J", usage.energy.get());
    if let Some(grams) = usage.emissions {
        assert!(grams.get() >= 0.0, "AC/TST-28: {what} emitted {} g", grams.get());
    }
}

impl Driven {
    fn instant(&self, ms: u64) -> Instant {
        self.base + Duration::from_millis(ms)
    }

    /// Take every effect, checking each as it comes.
    fn drain(&mut self) {
        while let Some(effect) = self.state.poll_effect() {
            match effect {
                TrackerEffect::StartRead(provider) => {
                    assert!(
                        !self.exhausted.contains(&provider),
                        "AC/MEAS-57, AC/MEAS-15, AC/MEAS-58: {provider:?} read again once exhausted"
                    );
                    assert!(
                        !self.out.iter().any(|read| read.provider == provider),
                        "AC/MEAS-50: a second read of {provider:?} while one is out"
                    );
                    if let (Some(&last), Some(cooldown)) = (self.last_start.get(&provider), self.cooldown(provider)) {
                        assert!(self.now >= last + cooldown, "AC/MEAS-49: {provider:?} read inside its cooldown");
                    }
                    self.last_start.insert(provider, self.now);
                    self.out.push(Out { provider, started: self.now, abandoned: false });
                }
                TrackerEffect::ReadLanded { outcomes } => {
                    self.landings += 1;
                    let provider = outcomes.keys().next().expect("a read lands for every source it serves").provider();
                    if outcomes.values().any(|o| matches!(o, Observation::Failed(Failure::TimedOut))) {
                        self.timed_out.insert(provider);
                        self.seen.timed_out = 1;
                        // Abandoned, not forgotten: it may still come back.
                        if let Some(read) = self.out.iter_mut().find(|read| read.provider == provider) {
                            read.abandoned = true;
                        }
                    }
                    if outcomes.values().any(|o| matches!(o, Observation::Samples(_))) {
                        self.sampled.insert(provider);
                    }
                    if outcomes.values().any(|o| matches!(o, Observation::Failed(Failure::Panicked(_))))
                        || (self.cooldown(provider).is_none()
                            && outcomes.values().all(|o| matches!(o, Observation::Samples(_))))
                    {
                        self.exhausted.insert(provider);
                    }
                    for observation in outcomes.values() {
                        assert!(
                            !matches!(
                                observation,
                                Observation::Skipped(_) | Observation::Failed(Failure::Stalled | Failure::Retired)
                            ),
                            "AC/MEAS-103: {observation:?} announced"
                        );
                    }
                }
                TrackerEffect::SpanSettled(report) => {
                    let span = report.span_id;
                    assert!(span != SpanId::ROOT, "AC/TST-16: the root settled as a span");
                    assert!(self.parents.contains_key(&span), "AC/TST-16: {span:?} settled but never started");
                    assert!(self.settled.insert(span), "AC/PROF-33: {span:?} settled twice");
                    self.seen.settled = 1;
                    let mut child_settled_after = self.parents.iter().filter(|(_, p)| **p == Some(span));
                    assert!(
                        child_settled_after.all(|(child, _)| self.settled.contains(child)),
                        "AC/PROF-33: {span:?} settled before a child"
                    );
                    if let Some(SourceSelection::Sources(selected)) = self.selections.get(&span) {
                        for (source, usage) in &report.per_source {
                            assert!(
                                selected.contains(source) || usage.energy.get() == 0.0,
                                "AC/TST-28, AC/PROF-20, AC/PROF-27: {span:?} selected {selected:?} and was billed {} J on {source:?}",
                                usage.energy.get()
                            );
                        }
                    }
                    for usage in report.per_source.values().chain([&report.total, &report.exclusive]) {
                        assert_non_negative(usage, &format!("{span:?}"));
                    }
                }
                TrackerEffect::SessionEnded(report) => {
                    assert!(self.ended.is_none(), "the session ended twice");
                    for usage in report.per_source.values().chain([&report.total, &report.claimed, &report.unclaimed]) {
                        assert_non_negative(usage, "the session");
                    }
                    self.ended = Some(report);
                }
                TrackerEffect::SpanStarted { span, parent, selection, at, .. } => {
                    self.placed(at, true);
                    if parent.is_some() {
                        self.seen.nested = 1;
                    }
                    self.parents.insert(span, Some(parent.unwrap_or(SpanId::ROOT)));
                    self.selections.insert(span, selection);
                }
                TrackerEffect::SpanStopped { at, .. } | TrackerEffect::Marked { at, .. } => self.placed(at, false),
                _ => {}
            }
        }
    }

    /// Check where the command being handled placed its cut, and make it
    /// the latest. A start stamped before the latest cut, or less than 1 ms
    /// after it, is placed at it; a stop or mark stamped before it is moved
    /// up to it; anything else is placed where stamped.
    fn placed(&mut self, at: Timestamp, start: bool) {
        let stamp = self.stamp.take().expect("a cut is announced only for a command");
        let latest = self.latest_cut;
        let expected = if start && stamp < latest + 1_000 { latest } else { stamp.max(latest) };
        if start && stamp > latest && stamp < latest + 1_000 {
            self.seen.joined = 1;
        }
        if stamp < latest {
            self.seen.moved_up = 1;
        }
        assert_eq!(
            micros(at),
            expected,
            "AC/PROF-6, AC/PROF-53: a {} stamped at {stamp} µs, the latest cut at {latest} µs",
            if start { "start" } else { "stop or mark" }
        );
        self.latest_cut = expected;
    }

    fn cooldown(&self, provider: ProviderId) -> Option<u64> {
        if provider == GRID {
            return Some(60_000);
        }
        self.host.powers[provider.0 - 1].cooldown_ms
    }

    /// Let time reach `ms`, handling each deadline on the way in order.
    fn advance_to(&mut self, ms: u64) {
        while let Some(deadline) = self.state.poll_timeout() {
            let deadline_ms = deadline.saturating_duration_since(self.base).as_millis() as u64;
            if deadline_ms > ms {
                break;
            }
            self.now = self.now.max(deadline_ms);
            self.state.handle_timeout(deadline);
            self.drain();
            for read in &self.out {
                assert_eq!(
                    read.abandoned,
                    read.started + TIMEOUT_MS <= deadline_ms,
                    "AC/MEAS-56: {:?}, started at {} ms, at {deadline_ms} ms",
                    read.provider,
                    read.started
                );
            }
        }
        self.now = ms;
    }

    /// Hand in `command`, stamped `stamp` µs.
    fn command(&mut self, command: TrackerCommand, stamp: u64) {
        let reads = self.last_start.len() + self.out.len();
        let cuts = matches!(command, TrackerCommand::Stop { .. } | TrackerCommand::Mark { .. });
        let out_before = self.out.len();
        self.stamp = Some(stamp);
        self.state.handle_command(command, self.instant(self.now));
        self.drain();
        self.stamp = None;
        // A cut while every read is out or cooling starts nothing: it shares.
        if cuts && self.out.len() == out_before && reads > 0 {
            self.seen.shared = 1;
        }
    }

    /// The finish, stamped `stamp` µs: placed like a stop (AC/PROF-6).
    fn finish(&mut self, stamp: u64) {
        if self.finished_at.is_none() {
            let placed = stamp.max(self.latest_cut);
            self.finished_at = Some(placed);
            self.latest_cut = placed;
        }
        self.state.handle_finish(at_us(stamp), self.instant(self.now));
        self.drain();
    }

    fn return_read(&mut self, which: usize, outcome: Outcome, lag: u64) {
        if self.out.is_empty() {
            return self.advance_to(self.now + lag);
        }
        let Out { provider, started, abandoned } = self.out.remove(which % self.out.len());
        let returned = self.now;
        let response = match outcome {
            Outcome::Panicked => ReadOutcome::Panicked("boom".to_owned()),
            Outcome::Failed => ReadOutcome::Read(Err(ProviderError::Unavailable("gone".to_owned()))),
            Outcome::Unchanged => ReadOutcome::Read(Ok(ProviderResponse::new())),
            Outcome::Samples => {
                let mut response = ProviderResponse::new();
                let value = if provider == GRID { self.host.grid.unwrap() } else { self.host.powers[provider.0 - 1].watts };
                let source = if provider == GRID { SourceId::new(GRID, 0) } else { Host::source(provider.0 - 1) };
                response.samples(source, vec![Sample::new(at(returned), value)]);
                ReadOutcome::Read(Ok(response))
            }
        };
        // Handled `lag` later, before any deadline still waiting (AC/MEAS-98).
        self.now += lag;
        let in_time = !abandoned && returned <= started + TIMEOUT_MS;
        self.timed_out.clear();
        let landings = self.landings;
        self.state.handle_read(ReadResult { provider, returned_at: self.instant(returned), outcome: response }, self.instant(self.now));
        self.drain();
        if in_time {
            assert!(!self.timed_out.contains(&provider), "AC/MEAS-98: a read back in time was timed out");
            if lag > 0 && self.now > started + TIMEOUT_MS {
                self.seen.late_but_in_time = 1;
            }
        }
        if abandoned {
            // It landed timed out already: its result is dropped, but a
            // panic still drops its provider (AC/MEAS-56, AC/MEAS-57).
            assert_eq!(self.landings, landings, "AC/MEAS-56: an abandoned read of {provider:?} landed when it came back");
            self.seen.late_return = 1;
            if matches!(outcome, Outcome::Panicked) {
                self.exhausted.insert(provider);
                self.seen.late_panic = 1;
            }
        }
        if matches!(outcome, Outcome::Panicked) {
            self.seen.panicked = 1;
        }
        let now = self.now;
        self.advance_to(now);
    }
}

struct TrackerStateTest;

impl StateMachineTest for TrackerStateTest {
    type SystemUnderTest = Driven;
    type Reference = Model;

    fn init_test(reference: &Reference) -> Driven {
        let host = reference.host.clone();
        let mut descriptions = HashMap::new();
        let mut pairs = HashMap::new();
        let mut samplers = HashMap::new();
        for (index, power) in host.powers.iter().enumerate() {
            let source = Host::source(index);
            descriptions.insert(
                source,
                SourceDescription::Power {
                    device_name: format!("{:?} {index}", power.domain),
                    domain: power.domain,
                    scope: PowerScope::DeviceTotal,
                    sample_kind: SampleKind::Instant,
                    fidelity: Fidelity::Measured,
                },
            );
            let cooldown = power.cooldown_ms.map_or(Cooldown::Never, |ms| Cooldown::After(Duration::from_millis(ms)));
            samplers.insert(
                source.provider(),
                SamplerConfig {
                    role: Role::Power,
                    cooldown,
                    timeout: Duration::from_millis(TIMEOUT_MS),
                    watchdog: Duration::from_millis(power.cooldown_ms.unwrap_or(0).max(5_000)),
                    serves: vec![source],
                },
            );
            if host.grid.is_some() {
                pairs.insert(source, SourceId::new(GRID, 0));
            }
        }
        if host.grid.is_some() {
            descriptions.insert(
                SourceId::new(GRID, 0),
                SourceDescription::Intensity {
                    location: Some(GridLocation::Global),
                    fidelity: Fidelity::Measured,
                    unit: IntensityUnit::GramsCo2eq,
                },
            );
            samplers.insert(
                GRID,
                SamplerConfig {
                    role: Role::Intensity,
                    cooldown: Cooldown::After(Duration::from_secs(60)),
                    timeout: Duration::from_millis(TIMEOUT_MS),
                    watchdog: Duration::from_secs(60),
                    serves: vec![SourceId::new(GRID, 0)],
                },
            );
        }
        let base = Instant::now();
        let catalog = SourceCatalog { descriptions, pairs };
        let pue = PowerUsageEffectiveness::new(host.pue).expect("at least 1");
        let state = TrackerState::open(catalog, samplers, pue, at(0), base);
        let mut driven = Driven {
            state,
            base,
            now: 0,
            host,
            out: Vec::new(),
            last_start: HashMap::new(),
            settled: HashSet::new(),
            parents: HashMap::new(),
            selections: HashMap::new(),
            ended: None,
            sampled: HashSet::new(),
            exhausted: HashSet::new(),
            opened_at: 0,
            finished_at: None,
            latest_cut: 0,
            stamp: None,
            timed_out: HashSet::new(),
            landings: 0,
            open: Vec::new(),
            seen: Seen::default(),
        };
        driven.drain();
        // The opening reads bring the probe's answer back at once
        // (AC/MEAS-37), so every series has a sample before any cut.
        while !driven.out.is_empty() {
            driven.return_read(0, Outcome::Samples, 0);
        }
        driven
    }

    fn apply(mut driven: Driven, reference: &Reference, step: Step) -> Driven {
        match step {
            Step::Start { parent, only, offset } => {
                // The reference already applied the step: the new span is the
                // last opened, unless it was refused after the finish.
                let id = reference.next_id - 1;
                let open_before: Vec<usize> =
                    reference.open.iter().copied().filter(|&open| open != id).collect();
                let parent = parent.and_then(|p| open_before.get(p)).map(|&p| SpanId::new(p));
                let sources = match only {
                    Some(index) => SourceSelection::Sources(vec![Host::source(index)]),
                    None => SourceSelection::All,
                };
                let stamp = driven.now * 1_000 + offset;
                let command = TrackerCommand::Start { id: SpanId::new(id), name: format!("span {id}"), parent, sources, at: at_us(stamp) };
                driven.command(command, stamp);
            }
            Step::Stop(index, offset) | Step::Mark(index, offset) => {
                let span = SpanId::new(driven.open[index]);
                let stamp = driven.now * 1_000 + offset;
                let command = if matches!(step, Step::Stop(..)) {
                    TrackerCommand::Stop { id: span, work: Work::default(), at: at_us(stamp) }
                } else {
                    TrackerCommand::Mark { id: span, work: Work::default(), at: at_us(stamp) }
                };
                driven.command(command, stamp);
            }
            Step::Advance(ms) => {
                let to = driven.now + ms;
                driven.advance_to(to);
            }
            Step::Return { which, outcome, lag } => driven.return_read(which, outcome, lag),
            Step::Finish(offset) => {
                let stamp = driven.now * 1_000 + offset;
                driven.finish(stamp);
            }
        }
        driven.open = reference.open.clone();
        driven
    }

    fn check_invariants(driven: &Driven, _reference: &Reference) {
        if let Some(report) = &driven.ended {
            let claimed = report.claimed.energy.get();
            let unclaimed = report.unclaimed.energy.get();
            let total = report.total.energy.get();
            assert!((claimed + unclaimed - total).abs() <= 1e-6 * total.max(1.0), "AC/PROF-52");
        }
    }

    /// Finish, let every read come back with samples, and check the session
    /// ends with every joule the world drew (AC/TST-15, AC/TST-17), its
    /// emissions at the grid's intensity (AC/TST-29), and every span settled
    /// (AC/TST-16).
    fn teardown(mut driven: Driven, _reference: Reference) {
        if driven.finished_at.is_none() {
            let stamp = driven.now * 1_000;
            driven.finish(stamp);
        }
        let mut steps = 0;
        while driven.ended.is_none() {
            steps += 1;
            assert!(steps < 1_000, "AC/TST-17: the session never ended");
            if driven.out.is_empty() {
                let next = driven.state.poll_timeout().expect("something to wait for");
                let ms = next.saturating_duration_since(driven.base).as_millis() as u64;
                driven.advance_to(ms.max(driven.now));
            } else {
                driven.return_read(0, Outcome::Samples, 0);
            }
        }
        let report = driven.ended.take().expect("ended");
        let finished_at = driven.finished_at.expect("finished");
        assert_eq!(
            report.duration,
            Duration::from_micros(finished_at - driven.opened_at),
            "AC/PROF-6, AC/PROF-53: the finish placed at the latest of its stamp and the latest cut"
        );
        let started: HashSet<SpanId> = driven.parents.keys().copied().collect();
        assert_eq!(driven.settled, started, "AC/TST-16: every span started settles once");
        let duration_s = (finished_at - driven.opened_at) as f64 / 1e6;
        // Every provider that ever answered with samples bills the session's
        // whole length at its constant draw, held flat at either end, times
        // the PUE (AC/PROF-44).
        let expected: f64 = driven
            .host
            .powers
            .iter()
            .enumerate()
            .filter(|(index, _)| driven.sampled.contains(&ProviderId(index + 1)))
            .map(|(_, power)| power.watts * duration_s * driven.host.pue)
            .sum();
        let measured = report.total.energy.get();
        let seen = std::mem::take(&mut driven.seen);
        see(|total| {
            total.settled += seen.settled;
            total.timed_out += seen.timed_out;
            total.panicked += seen.panicked;
            total.shared += seen.shared;
            total.nested += seen.nested;
            total.late_but_in_time += seen.late_but_in_time;
            total.late_return += seen.late_return;
            total.late_panic += seen.late_panic;
            total.joined += seen.joined;
            total.moved_up += seen.moved_up;
        });
        assert!(
            (measured - expected).abs() <= 1e-6 * expected.max(1.0),
            "AC/TST-15: measured {measured} J, the world drew {expected} J over {duration_s} s"
        );
        // Energy and emissions are both after the PUE, so their ratio is
        // the intensity (AC/PROF-44).
        let emissions = report.total.emissions.map(|grams| grams.get());
        match driven.host.grid {
            Some(intensity) if driven.sampled.contains(&GRID) => {
                let expected = measured * intensity / 3.6e6;
                let grams = emissions.expect("AC/TST-29: emissions absent with a constant intensity");
                assert!(
                    (grams - expected).abs() <= 1e-6 * expected + 1e-12,
                    "AC/TST-29: {grams} g from {measured} J at {intensity} g/kWh, not {expected} g"
                );
            }
            Some(_) => {}
            None => assert!(
                emissions.is_none() || (measured == 0.0 && emissions == Some(0.0)),
                "AC/TST-29: {emissions:?} g from {measured} J with no intensity"
            ),
        }
    }
}

/// 256 cases, or `PROPTEST_CASES`.
fn config() -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES").ok().and_then(|cases| cases.parse().ok()).unwrap_or(256);
    ProptestConfig { cases, ..ProptestConfig::default() }
}

prop_state_machine! {
    #![proptest_config(config())]

    #[test]
    fn generated_sessions_hold_every_rule(sequential 1..60 => TrackerStateTest);
}

/// What the generated cases exercised, counted across a run.
#[derive(Default, Debug)]
struct Seen {
    cases: usize,
    settled: usize,
    timed_out: usize,
    panicked: usize,
    shared: usize,
    nested: usize,
    late_but_in_time: usize,
    /// A read came back after it timed out.
    late_return: usize,
    /// ... with a panic.
    late_panic: usize,
    /// A start stamped less than 1 ms after the latest cut joined it.
    joined: usize,
    /// A cut stamped before the latest cut was moved up to it.
    moved_up: usize,
}

thread_local! {
    static SEEN: std::cell::RefCell<Seen> = std::cell::RefCell::new(Seen::default());
}

fn see(count: impl FnOnce(&mut Seen)) {
    SEEN.with(|seen| count(&mut seen.borrow_mut()));
}

/// AC/TST-33: the cases that make the properties mean something turn up
/// often enough.
#[test]
fn the_generated_sessions_exercise_every_case_that_matters() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    for _ in 0..400 {
        let (initial, transitions, _) =
            Model::sequential_strategy(1..60).new_tree(&mut runner).expect("generates").current();
        see(|seen| seen.cases += 1);
        TrackerStateTest::test_sequential(ProptestConfig::default(), initial, transitions, None);
    }
    SEEN.with(|seen| {
        let seen = seen.borrow();
        let share = |count: usize| count as f64 / seen.cases as f64;
        assert!(share(seen.settled) > 0.5, "spans settling: {seen:?}");
        assert!(share(seen.timed_out) > 0.05, "timeouts: {seen:?}");
        assert!(share(seen.panicked) > 0.05, "panics: {seen:?}");
        assert!(share(seen.shared) > 0.2, "cuts sharing a read: {seen:?}");
        assert!(share(seen.nested) > 0.1, "children: {seen:?}");
        assert!(share(seen.late_but_in_time) > 0.02, "reads handled late but back in time: {seen:?}");
        assert!(share(seen.late_return) > 0.2, "reads back after their timeout: {seen:?}");
        assert!(share(seen.late_panic) > 0.02, "reads panicking after their timeout: {seen:?}");
        assert!(share(seen.joined) > 0.2, "starts joined to the cut before: {seen:?}");
        assert!(share(seen.moved_up) > 0.2, "cuts moved up to the latest: {seen:?}");
    });
}
