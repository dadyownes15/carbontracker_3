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
    (prop::collection::vec(power, 1..4), prop::option::of(10.0..800.0f64))
        .prop_map(|(powers, grid)| Host { powers, grid })
}

/// What a returning read brings.
#[derive(Debug, Clone, Copy)]
enum Outcome {
    Samples,
    Unchanged,
    Failed,
    Panicked,
}

#[derive(Debug, Clone)]
enum Step {
    /// Start the next span under the `parent`-th open span, or the root.
    Start { parent: Option<usize>, only: Option<usize> },
    Stop(usize),
    Mark(usize),
    /// Time passes; due reads start and overdue ones time out.
    Advance(u64),
    /// The `which`-th read out returns now and is handled `lag` ms later.
    Return { which: usize, outcome: Outcome, lag: u64 },
    Finish,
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
        let start = (prop::option::of(0..open.max(1)), prop::option::of(0..powers))
            .prop_map(move |(parent, only)| Step::Start { parent: parent.filter(|_| open > 0), only });
        let advance = prop_oneof![1..50u64, 50..1_500u64, Just(TIMEOUT_MS + 1)].prop_map(Step::Advance);
        let returned = (0..4usize, outcome, prop_oneof![4 => Just(0u64), 1 => 0..3_000u64])
            .prop_map(|(which, outcome, lag)| Step::Return { which, outcome, lag });
        if open == 0 {
            prop_oneof![4 => start, 4 => advance, 6 => returned, 1 => Just(Step::Finish)].boxed()
        } else {
            prop_oneof![
                4 => start,
                3 => (0..open).prop_map(Step::Stop),
                3 => (0..open).prop_map(Step::Mark),
                4 => advance,
                6 => returned,
                1 => Just(Step::Finish),
            ]
            .boxed()
        }
    }

    fn preconditions(state: &Reference, step: &Step) -> bool {
        match step {
            Step::Stop(index) | Step::Mark(index) => *index < state.open.len(),
            Step::Start { parent, only } => {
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
            Step::Stop(index) => {
                state.open.remove(*index);
            }
            Step::Mark(_) => {}
            Step::Advance(ms) => state.now += ms,
            Step::Return { lag, .. } => state.now += lag,
            Step::Finish => {
                state.finished = true;
                state.open.clear();
            }
        }
        state
    }
}

/// The tracker state, and what the test saw it do.
struct Driven {
    state: TrackerState,
    base: Instant,
    now: u64,
    host: Host,
    /// Reads out, oldest first: provider and when it started.
    out: Vec<(ProviderId, u64)>,
    /// When each provider's latest read started.
    last_start: HashMap<ProviderId, u64>,
    settled: HashSet<SpanId>,
    /// Each started span's parent.
    parents: HashMap<SpanId, Option<SpanId>>,
    ended: Option<crate::domain::SessionReport>,
    /// Per provider, whether a read of it ever landed samples.
    sampled: HashSet<ProviderId>,
    opened_at: u64,
    finished_at: Option<u64>,
    /// Providers whose read landed timed out in the latest input.
    timed_out: HashSet<ProviderId>,
    /// The reference's open spans before the step being applied.
    open: Vec<usize>,
    /// What this case exercised.
    seen: Seen,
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
                        !self.out.iter().any(|(p, _)| *p == provider),
                        "AC/MEAS-50: a second read of {provider:?} while one is out"
                    );
                    if let (Some(&last), Some(cooldown)) = (self.last_start.get(&provider), self.cooldown(provider)) {
                        assert!(self.now >= last + cooldown, "AC/MEAS-49: {provider:?} read inside its cooldown");
                    }
                    self.last_start.insert(provider, self.now);
                    self.out.push((provider, self.now));
                }
                TrackerEffect::ReadLanded { outcomes } => {
                    let provider = outcomes.keys().next().expect("a read lands for every source it serves").provider();
                    if outcomes.values().any(|o| matches!(o, Observation::Failed(Failure::TimedOut))) {
                        self.timed_out.insert(provider);
                        self.seen.timed_out = 1;
                    }
                    if outcomes.values().any(|o| matches!(o, Observation::Samples(_))) {
                        self.sampled.insert(provider);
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
                    assert!(self.settled.insert(span), "AC/PROF-33: {span:?} settled twice");
                    self.seen.settled = 1;
                    let mut child_settled_after = self.parents.iter().filter(|(_, p)| **p == Some(span));
                    assert!(
                        child_settled_after.all(|(child, _)| self.settled.contains(child)),
                        "AC/PROF-33: {span:?} settled before a child"
                    );
                }
                TrackerEffect::SessionEnded(report) => {
                    assert!(self.ended.is_none(), "the session ended twice");
                    self.ended = Some(report);
                }
                TrackerEffect::SpanStarted { span, parent, .. } => {
                    if parent.is_some() {
                        self.seen.nested = 1;
                    }
                    self.parents.insert(span, Some(parent.unwrap_or(SpanId::ROOT)));
                }
                _ => {}
            }
        }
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
            // A read that timed out never returns as far as the model knows.
            self.state.handle_timeout(deadline);
            self.out.retain(|&(_, started)| started + TIMEOUT_MS > deadline_ms);
            self.drain();
        }
        self.now = ms;
    }

    fn command(&mut self, command: TrackerCommand) {
        let reads = self.last_start.len() + self.out.len();
        let cuts = matches!(command, TrackerCommand::Stop { .. } | TrackerCommand::Mark { .. });
        let out_before = self.out.len();
        self.state.handle_command(command, self.instant(self.now));
        self.drain();
        // A cut while every read is out or cooling starts nothing: it shares.
        if cuts && self.out.len() == out_before && reads > 0 {
            self.seen.shared = 1;
        }
    }

    fn return_read(&mut self, which: usize, outcome: Outcome, lag: u64) {
        if self.out.is_empty() {
            return self.advance_to(self.now + lag);
        }
        let (provider, started) = self.out.remove(which % self.out.len());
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
        let in_time = returned <= started + TIMEOUT_MS;
        self.timed_out.clear();
        self.state.handle_read(ReadResult { provider, returned_at: self.instant(returned), outcome: response }, self.instant(self.now));
        self.drain();
        if in_time {
            assert!(!self.timed_out.contains(&provider), "AC/MEAS-98: a read back in time was timed out");
            if lag > 0 && self.now > started + TIMEOUT_MS {
                self.seen.late_but_in_time = 1;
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
        let state = TrackerState::open(catalog, samplers, PowerUsageEffectiveness::default(), at(0), base);
        let mut driven = Driven {
            state,
            base,
            now: 0,
            host,
            out: Vec::new(),
            last_start: HashMap::new(),
            settled: HashSet::new(),
            parents: HashMap::new(),
            ended: None,
            sampled: HashSet::new(),
            opened_at: 0,
            finished_at: None,
            timed_out: HashSet::new(),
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
            Step::Start { parent, only } => {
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
                let command = TrackerCommand::Start { id: SpanId::new(id), name: format!("span {id}"), parent, sources, at: at(driven.now) };
                driven.command(command);
            }
            Step::Stop(index) | Step::Mark(index) => {
                let span = SpanId::new(driven.open[index]);
                let command = if matches!(step, Step::Stop(_)) {
                    TrackerCommand::Stop { id: span, work: Work::default(), at: at(driven.now) }
                } else {
                    TrackerCommand::Mark { id: span, work: Work::default(), at: at(driven.now) }
                };
                driven.command(command);
            }
            Step::Advance(ms) => {
                let to = driven.now + ms;
                driven.advance_to(to);
            }
            Step::Return { which, outcome, lag } => driven.return_read(which, outcome, lag),
            Step::Finish => {
                if driven.finished_at.is_none() && driven.ended.is_none() {
                    driven.finished_at = Some(driven.now);
                }
                driven.state.handle_finish(at(driven.now), driven.instant(driven.now));
                driven.drain();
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
    /// ends with every joule the world drew (AC/TST-15, AC/TST-17).
    fn teardown(mut driven: Driven, _reference: Reference) {
        if driven.finished_at.is_none() {
            driven.finished_at = Some(driven.now);
            driven.state.handle_finish(at(driven.now), driven.instant(driven.now));
            driven.drain();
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
        let duration_s = (finished_at - driven.opened_at) as f64 / 1_000.0;
        // Every provider that ever answered with samples bills the session's
        // whole length at its constant draw, held flat at either end.
        let expected: f64 = driven
            .host
            .powers
            .iter()
            .enumerate()
            .filter(|(index, _)| driven.sampled.contains(&ProviderId(index + 1)))
            .map(|(_, power)| power.watts * duration_s)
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
        });
        assert!(
            (measured - expected).abs() <= 1e-6 * expected.max(1.0),
            "AC/TST-15: measured {measured} J, the world drew {expected} J over {duration_s} s"
        );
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
    });
}
