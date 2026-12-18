//! The model suite: generated sessions through the tracker state, one input
//! at a time, with time as input (AC/TST-31).
//!
//! The world is not constant: each read brings a drawn value, a power sample
//! stamped when its read returned or ahead of it, a grid sample when it
//! returned or behind it. The oracle is never a second implementation: it
//! keeps no sampler or ledger of its own, and checks three ways (AC/TST-22).
//!
//! - **Bounds**, after every input: what 08 and 09 allow, not the moment the
//!   code picks. A read never starts inside its cooldown or beside another; a
//!   cut that waits starts a read once the cooldown allows; a span settles no
//!   earlier than a read reaching its stop has landed, and no later than its
//!   bound.
//! - **The finished trace**, at the end: every cut, every read's start, the
//!   cut it started after, its landing and its samples, as the test saw them.
//!   From them a short pure function says when each segment is accounted
//!   and what each report reads.
//! - **Comparison runs**: the same session run twice with a difference the
//!   spec says changes nothing, and the reports compared.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::*;
use crate::domain::{
    Cooldown, Failure, Fidelity, GridLocation, IntensityUnit, Observation, PowerDomain, PowerScope,
    PowerUsageEffectiveness, ProviderError, ProviderId, Sample, SampleKind, SessionReport, SourceCatalog,
    SourceDescription, SourceId, SourceSelection, SpanId, SpanReport, Timestamp, TrackerCommand, TrackerError, Usage,
    Work, ReportWarning,
};
use crate::ports::outbound::ProviderResponse;

const TIMEOUT_MS: u64 = 2_000;
const GRID: ProviderId = ProviderId(100);

fn grid_source() -> SourceId {
    SourceId::new(GRID, 0)
}

fn at(ms: u64) -> Timestamp {
    at_us(ms * 1_000)
}

fn at_us(us: u64) -> Timestamp {
    chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::microseconds(us as i64)
}

/// Microseconds since the epoch: every stamp the test gives is a whole µs.
fn micros(at: Timestamp) -> u64 {
    (at - chrono::DateTime::UNIX_EPOCH).num_microseconds().expect("in range") as u64
}

/// A provider is read when nothing has read it for this long.
fn watchdog(cooldown_ms: Option<u64>) -> u64 {
    cooldown_ms.unwrap_or(0).max(5_000)
}

// ── the world ────────────────────────────────────────────────────────────

/// Which of a two-source provider's sources a read answers with samples:
/// with `First` the second is left out, with `Second` the first is
/// unchanged. A one-source provider always answers its source.
#[derive(Debug, Clone, Copy)]
enum Answered {
    Every,
    First,
    Second,
}

impl Answered {
    fn answers(self, slot: usize, serves: usize) -> bool {
        match self {
            _ if serves == 1 => true,
            Self::Every => true,
            Self::First => slot == 0,
            Self::Second => slot == 1,
        }
    }
}

fn answered() -> impl Strategy<Value = Answered> {
    prop_oneof![2 => Just(Answered::Every), 1 => Just(Answered::First), 1 => Just(Answered::Second)]
}

/// A provider's opening read: back with samples at once, or left out for a
/// later step to return or time out (AC/MEAS-4).
#[derive(Debug, Clone, Copy)]
struct Opening {
    at_once: bool,
    value: f64,
    answered: Answered,
}

fn opening() -> impl Strategy<Value = Opening> {
    (prop::bool::weighted(0.75), 0.0..1.0f64, answered())
        .prop_map(|(at_once, value, answered)| Opening { at_once, value, answered })
}

/// One power provider of the generated host: one source, or two.
#[derive(Debug, Clone)]
struct PowerProvider {
    cooldown_ms: Option<u64>,
    domain: PowerDomain,
    two: bool,
    opening: Opening,
}

#[derive(Debug, Clone)]
struct Grid {
    cooldown_ms: u64,
    opening: Opening,
}

#[derive(Debug, Clone)]
struct Host {
    powers: Vec<PowerProvider>,
    /// A grid intensity paired with every power source.
    grid: Option<Grid>,
    pue: f64,
    /// At the end, return no read: let every read out hang and time out.
    hang: bool,
}

impl Host {
    fn provider(index: usize) -> ProviderId {
        ProviderId(index + 1)
    }

    /// The sources `provider` serves, sorted.
    fn serves(&self, provider: ProviderId) -> Vec<SourceId> {
        if provider == GRID {
            return vec![grid_source()];
        }
        let slots = if self.powers[provider.0 - 1].two { 2 } else { 1 };
        (0..slots).map(|slot| SourceId::new(provider, slot)).collect()
    }

    /// Every power source, sorted.
    fn sources(&self) -> Vec<SourceId> {
        (0..self.powers.len()).flat_map(|index| self.serves(Host::provider(index))).collect()
    }

    /// What `provider`'s `slot` draws, or the grid's intensity, for a read
    /// that drew `value`.
    fn value(provider: ProviderId, slot: usize, value: f64) -> f64 {
        if provider == GRID { 10.0 + 790.0 * value } else { 1.0 + 399.0 * (value + 0.37 * slot as f64).fract() }
    }

    /// Every provider: the power providers, then the grid.
    fn providers(&self) -> Vec<ProviderId> {
        (0..self.powers.len()).map(Host::provider).chain(self.grid.as_ref().map(|_| GRID)).collect()
    }

    /// `provider`'s cooldown in ms; `None` for `Never`.
    fn cooldown(&self, provider: ProviderId) -> Option<u64> {
        if provider == GRID { self.grid.as_ref().map(|grid| grid.cooldown_ms) } else { self.powers[provider.0 - 1].cooldown_ms }
    }

    /// How far past its watermark `provider` reaches, in µs: an intensity
    /// one cooldown (AC/MEAS-101), power not at all (AC/MEAS-100).
    fn hold(&self, provider: ProviderId) -> u64 {
        if provider == GRID { self.cooldown(provider).unwrap_or(0) * 1_000 } else { 0 }
    }

    /// The providers a cut on `source` needs: its own, and its intensity's
    /// (AC/MEAS-4).
    fn needs(&self, source: SourceId) -> Vec<ProviderId> {
        std::iter::once(source.provider()).chain(self.grid.as_ref().map(|_| GRID)).collect()
    }

    /// The longest a cut waits on `provider`: the read ahead of it ends
    /// within the timeout, the cooldown counts from that read's start, and
    /// its own read ends within the timeout (AC/MEAS-54).
    fn longest_wait(&self, provider: ProviderId) -> u64 {
        self.cooldown(provider).unwrap_or(0).max(TIMEOUT_MS) + TIMEOUT_MS
    }

    /// A tracker state over this host, opened at 0 ms (`base`).
    fn open(&self, base: Instant) -> TrackerState {
        let mut descriptions = HashMap::new();
        let mut pairs = HashMap::new();
        let mut samplers = HashMap::new();
        for (index, power) in self.powers.iter().enumerate() {
            let provider = Host::provider(index);
            let serves = self.serves(provider);
            for (slot, &source) in serves.iter().enumerate() {
                let domain = if slot == 0 { power.domain } else { PowerDomain::Ram };
                descriptions.insert(
                    source,
                    SourceDescription::Power {
                        device_name: format!("{domain:?} {index}"),
                        domain,
                        scope: PowerScope::DeviceTotal,
                        sample_kind: SampleKind::Instant,
                        fidelity: Fidelity::Measured,
                    },
                );
                if self.grid.is_some() {
                    pairs.insert(source, grid_source());
                }
            }
            let cooldown = power.cooldown_ms.map_or(Cooldown::Never, |ms| Cooldown::After(Duration::from_millis(ms)));
            samplers.insert(
                provider,
                SamplerConfig {
                    role: Role::Power,
                    cooldown,
                    timeout: Duration::from_millis(TIMEOUT_MS),
                    watchdog: Duration::from_millis(watchdog(power.cooldown_ms)),
                    serves,
                },
            );
        }
        if let Some(grid) = &self.grid {
            descriptions.insert(
                grid_source(),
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
                    cooldown: Cooldown::After(Duration::from_millis(grid.cooldown_ms)),
                    timeout: Duration::from_millis(TIMEOUT_MS),
                    watchdog: Duration::from_millis(watchdog(Some(grid.cooldown_ms))),
                    serves: vec![grid_source()],
                },
            );
        }
        let catalog = SourceCatalog { descriptions, pairs };
        let pue = PowerUsageEffectiveness::new(self.pue).expect("at least 1");
        TrackerState::open(catalog, samplers, pue, at(0), base)
    }
}

fn host() -> impl Strategy<Value = Host> {
    let domain = prop_oneof![Just(PowerDomain::Gpu), Just(PowerDomain::Cpu), Just(PowerDomain::Ram)];
    let cooldown = prop_oneof![
        4 => prop_oneof![Just(100u64), Just(1_000), Just(50)].prop_map(Some),
        1 => Just(None),
    ];
    // A `Never` provider serves two sources more often, so it is seen
    // answering them over several reads (AC/MEAS-15).
    let power = (cooldown, domain, prop::bool::weighted(0.4), prop::bool::weighted(0.8), opening()).prop_map(
        |(cooldown_ms, domain, two, two_if_never, opening)| PowerProvider {
            cooldown_ms,
            domain,
            two: if cooldown_ms.is_none() { two_if_never } else { two },
            opening,
        },
    );
    let grid = (prop_oneof![Just(300u64), Just(2_000), Just(60_000)], opening())
        .prop_map(|(cooldown_ms, opening)| Grid { cooldown_ms, opening });
    let pue = prop_oneof![Just(1.0), Just(1.2), Just(PowerUsageEffectiveness::UPTIME_2023.get())];
    (prop::collection::vec(power, 1..4), prop::option::of(grid), pue, prop::bool::weighted(0.3))
        .prop_map(|(powers, grid, pue, hang)| Host { powers, grid, pue, hang })
}

/// What a returning read brings.
#[derive(Debug, Clone, Copy)]
enum Outcome {
    Samples(Answered),
    Unchanged,
    Failed,
    Panicked,
}

/// A read coming back.
#[derive(Debug, Clone, Copy)]
struct Back {
    /// The `which`-th read out, timed out or not.
    which: usize,
    outcome: Outcome,
    /// Handled this many ms after it returned.
    lag: u64,
    /// Where in its range the world's value is.
    value: f64,
    /// How many ms a power sample is stamped ahead of the return, or a grid
    /// sample behind it.
    shift: u64,
    /// Returned this many ms past its deadline, before the tracker handled
    /// the deadline (AC/MEAS-98).
    past_deadline: Option<u64>,
}

/// A command, and the finish, carry `offset`: the caller stamps it that many
/// µs past the current millisecond, so a start can land within 1 ms of the
/// cut before it, or a cut before the latest one (AC/PROF-6, AC/PROF-53).
/// The work kinds spans weigh in generated sessions.
const KINDS: [&str; 2] = ["tokens", "batches"];

/// Work a mark or stop reports: an amount of the `KINDS[k]`-th kind, or none.
type Drawn = Option<(usize, u32)>;

fn drawn_work(drawn: Drawn) -> Work {
    drawn.map_or_else(Work::default, |(kind, amount)| Work::of(KINDS[kind], amount as f64))
}

fn drawn() -> impl Strategy<Value = Drawn> {
    prop_oneof![
        2 => Just(None),
        4 => (Just(0usize), 1..1_000u32).prop_map(Some),
        1 => (Just(1usize), 1..1_000u32).prop_map(Some),
        1 => Just(Some((0usize, 0u32))),
    ]
}

#[derive(Debug, Clone)]
enum Step {
    /// Start the next span under the `parent`-th open span, or the root, on
    /// the `only`-th power source, or every one.
    Start { parent: Option<usize>, only: Option<usize>, offset: u64, weigh: Option<usize> },
    Stop(usize, u64, Drawn),
    Mark(usize, u64, Drawn),
    /// Time passes; due reads start and overdue ones time out.
    Advance(u64),
    Return(Back),
    /// Ask for the `span`-th open span's report, or the session's, as of
    /// `delta` µs from the `cut`-th latest cut.
    Query { span: Option<usize>, cut: usize, delta: i64 },
    Finish(u64),
}

#[derive(Debug, Clone)]
struct Reference {
    host: Host,
    now: u64,
    next_id: usize,
    /// Open spans, by id, as far as the caller knows: a stop forgets only
    /// the span, so commands on its closed descendants come up and are
    /// refused.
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
        let sources = state.host.sources().len();
        let outcome = prop_oneof![
            12 => answered().prop_map(Outcome::Samples),
            2 => Just(Outcome::Unchanged),
            2 => Just(Outcome::Failed),
            1 => Just(Outcome::Panicked),
        ];
        let offset = || prop_oneof![3 => Just(0u64), 3 => 1..999u64, 1 => Just(999u64), 1 => Just(1_000u64)];
        let weigh = prop_oneof![1 => Just(None), 4 => Just(Some(0usize)), 1 => Just(Some(1usize))];
        let start = (prop::option::of(0..open.max(1)), prop::option::of(0..sources), offset(), weigh)
            .prop_map(move |(parent, only, offset, weigh)| Step::Start { parent: parent.filter(|_| open > 0), only, offset, weigh });
        let advance = prop_oneof![1..50u64, 50..1_500u64, Just(TIMEOUT_MS + 1)].prop_map(Step::Advance);
        let back = (
            0..4usize,
            outcome,
            prop_oneof![4 => Just(0u64), 1 => 0..3_000u64],
            0.0..1.0f64,
            prop_oneof![4 => Just(0u64), 1 => 1..1_500u64],
            prop_oneof![8 => Just(None), 1 => (1..500u64).prop_map(Some)],
        )
            .prop_map(|(which, outcome, lag, value, shift, past_deadline)| {
                Step::Return(Back { which, outcome, lag, value, shift, past_deadline })
            });
        let delta = prop_oneof![4 => Just(0i64), 1 => Just(-1i64), 1 => Just(1i64), 1 => -2_000..2_000i64];
        let query = (prop::option::of(0..open.max(1)), 0..4usize, delta)
            .prop_map(move |(span, cut, delta)| Step::Query { span: span.filter(|_| open > 0), cut, delta });
        let finish = offset().prop_map(Step::Finish);
        // A session finished before time moves cuts nothing: it ends only
        // once the opening reads land (AC/MEAS-4).
        let finish_weight = if state.now == 0 { 2 } else { 1 };
        if open == 0 {
            prop_oneof![4 => start, 4 => advance, 6 => back, 1 => query, finish_weight => finish].boxed()
        } else {
            prop_oneof![
                4 => start,
                3 => (0..open, offset(), drawn()).prop_map(|(index, offset, work)| Step::Stop(index, offset, work)),
                3 => (0..open, offset(), drawn()).prop_map(|(index, offset, work)| Step::Mark(index, offset, work)),
                4 => advance,
                6 => back,
                2 => query,
                finish_weight => finish,
            ]
            .boxed()
        }
    }

    fn preconditions(state: &Reference, step: &Step) -> bool {
        match step {
            Step::Stop(index, ..) | Step::Mark(index, ..) => *index < state.open.len(),
            Step::Start { parent, only, .. } => {
                parent.is_none_or(|p| p < state.open.len()) && only.is_none_or(|o| o < state.host.sources().len())
            }
            Step::Query { span, .. } => span.is_none_or(|s| s < state.open.len()),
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
            Step::Stop(index, ..) => {
                state.open.remove(*index);
            }
            Step::Mark(..) | Step::Query { .. } => {}
            Step::Advance(ms) => state.now += ms,
            Step::Return(back) => state.now += back.lag,
            Step::Finish(_) => {
                state.finished = true;
                state.open.clear();
            }
        }
        state
    }
}

// ── what the world hands back ────────────────────────────────────────────

/// What a read came back with, per source it serves.
#[derive(Debug, Clone, Copy)]
enum Reply {
    /// One sample: stamped this many µs, at this value.
    Sample(u64, f64),
    Unchanged,
    LeftOut,
}

/// What the test handed back for a read.
#[derive(Debug, Clone)]
enum Handed {
    Panicked,
    Failed,
    Replies(BTreeMap<SourceId, Reply>),
}

/// What the world hands back for `provider`'s read, returned at `returned`
/// ms: the read's value drawn as `value`, a power sample stamped `shift` ms
/// ahead of the return, a grid sample `shift` ms behind it.
fn respond(host: &Host, provider: ProviderId, outcome: Outcome, value: f64, shift: u64, returned: u64) -> (ReadOutcome, Handed) {
    match outcome {
        Outcome::Panicked => (ReadOutcome::Panicked("boom".to_owned()), Handed::Panicked),
        Outcome::Failed => (ReadOutcome::Read(Err(ProviderError::Unavailable("gone".to_owned()))), Handed::Failed),
        Outcome::Unchanged | Outcome::Samples(_) => {
            let serves = host.serves(provider);
            let mut response = ProviderResponse::new();
            let mut replies = BTreeMap::new();
            for (slot, &source) in serves.iter().enumerate() {
                let reply = match outcome {
                    Outcome::Samples(answered) if answered.answers(slot, serves.len()) => {
                        let stamp = if provider == GRID { returned.saturating_sub(shift) } else { returned + shift };
                        Reply::Sample(stamp * 1_000, Host::value(provider, slot, value))
                    }
                    Outcome::Samples(Answered::First) => Reply::LeftOut,
                    _ => Reply::Unchanged,
                };
                match reply {
                    Reply::Sample(stamp, value) => {
                        response.samples(source, vec![Sample::new(at_us(stamp), value)]);
                    }
                    Reply::Unchanged => {
                        response.samples(source, Vec::new());
                    }
                    Reply::LeftOut => {}
                }
                replies.insert(source, reply);
            }
            (ReadOutcome::Read(Ok(response)), Handed::Replies(replies))
        }
    }
}

/// What became of a source in a landing, as announced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Samples,
    Unchanged,
    Unanswered,
    Provider,
    TimedOut,
    Panicked,
}

fn kind(observation: &Observation) -> Kind {
    match observation {
        Observation::Samples(_) => Kind::Samples,
        Observation::Unchanged => Kind::Unchanged,
        Observation::Failed(Failure::Unanswered) => Kind::Unanswered,
        Observation::Failed(Failure::Provider(_)) => Kind::Provider,
        Observation::Failed(Failure::TimedOut) => Kind::TimedOut,
        Observation::Failed(Failure::Panicked(_)) => Kind::Panicked,
        other => panic!("AC/MEAS-103: {other:?} announced"),
    }
}

/// What a read back in time lands as, per source it serves (AC/MEAS-17 to
/// AC/MEAS-26, AC/MEAS-59).
fn kinds_of(handed: &Handed, serves: &[SourceId]) -> BTreeMap<SourceId, Kind> {
    let all = |kind: Kind| serves.iter().map(|&source| (source, kind)).collect();
    match handed {
        Handed::Panicked => all(Kind::Panicked),
        Handed::Failed => all(Kind::Provider),
        Handed::Replies(replies) => replies
            .iter()
            .map(|(&source, reply)| {
                let kind = match reply {
                    Reply::Sample(..) => Kind::Samples,
                    Reply::Unchanged => Kind::Unchanged,
                    Reply::LeftOut => Kind::Unanswered,
                };
                (source, kind)
            })
            .collect(),
    }
}

// ── the trace ────────────────────────────────────────────────────────────

/// What an input was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    Open,
    Start,
    Stop,
    Mark,
    Query,
    Finish,
    Read,
    Timeout,
}

/// One input handed to the tracker state.
#[derive(Debug, Clone, Copy)]
struct Handled {
    input: Input,
    /// When, in ms.
    now: u64,
    /// The latest cut once it was handled, in µs.
    latest_cut: u64,
    /// How many ms the tracker was not woken for, up to this input, because
    /// a read came back and was handled first (AC/MEAS-98).
    skipped: u64,
}

/// A read: started by the tracker, handed back by the test, landed as the
/// tracker announced.
#[derive(Debug, Clone)]
struct Read {
    provider: ProviderId,
    /// When it started, in ms.
    started: u64,
    /// The latest cut when it started, in µs: the cut it started after.
    covers: u64,
    returned: Option<Returned>,
    landed: Option<Landing>,
}

/// When the test handed a read back, at which input, with what.
#[derive(Debug, Clone)]
struct Returned {
    input: usize,
    handed: Handed,
}

/// The input a read landed at, and whether it landed timed out.
#[derive(Debug, Clone, Copy)]
struct Landing {
    input: usize,
    timed_out: bool,
}

impl Read {
    fn deadline(&self) -> u64 {
        self.started + TIMEOUT_MS
    }

    fn panicked(&self) -> bool {
        matches!(self.returned, Some(Returned { handed: Handed::Panicked, .. }))
    }

    /// Timed out by its deadline and not back yet: abandoned (AC/MEAS-56).
    /// The inputs it hung between, both excluded.
    fn hung(&self) -> Option<(usize, usize)> {
        let landed = self.landed.filter(|landed| landed.timed_out)?;
        let back = self.returned.as_ref().map_or(usize::MAX, |returned| returned.input);
        (back > landed.input).then_some((landed.input, back))
    }

    /// The samples it landed with: source, stamp in µs, value.
    fn samples(&self) -> Vec<(SourceId, u64, f64)> {
        match (self.landed, &self.returned) {
            (Some(landed), Some(Returned { handed: Handed::Replies(replies), .. })) if !landed.timed_out => replies
                .iter()
                .filter_map(|(&source, reply)| match *reply {
                    Reply::Sample(stamp, value) => Some((source, stamp, value)),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// How far its samples reach: the oldest of its sources' newest samples,
    /// if it answered every one, never past the latest cut when it landed
    /// (AC/MEAS-100).
    fn reached(&self, serves: &[SourceId], latest_cut: u64) -> Option<u64> {
        let samples = self.samples();
        let newest: Option<Vec<u64>> = serves
            .iter()
            .map(|served| samples.iter().find(|(source, ..)| source == served).map(|&(_, stamp, _)| stamp))
            .collect();
        newest?.into_iter().min().map(|oldest| oldest.min(latest_cut))
    }
}

/// The stretch of one source between two cuts, and the input that placed
/// its end.
#[derive(Debug, Clone, Copy)]
struct Seg {
    source: SourceId,
    from: u64,
    to: u64,
    placed: usize,
}

/// A span as the caller built the tree and the tracker announced it.
#[derive(Debug, Clone)]
struct SpanRecord {
    /// `None` only for the root.
    parent: Option<SpanId>,
    /// The power sources it selected, sorted.
    sources: Vec<SourceId>,
    opened: u64,
    /// Where it closed, in µs, and at which input.
    closed: Option<(u64, usize)>,
    /// Closed by an ancestor's stop, not its own.
    closed_by_ancestor: bool,
    /// The input it settled at, and its report.
    settled: Option<(usize, SpanReport)>,
    /// The work kind it is weighed by, if any (AC/PROF-56).
    weigh: Option<&'static str>,
    /// Its own marks and stop, in order: where each was placed, at which
    /// input, and how much of its kind it reported.
    cuts: Vec<(u64, usize, f64)>,
}

/// A query: what it asked, and what came back.
#[derive(Debug, Clone)]
struct Asked {
    id: QueryId,
    span: SpanId,
    at: u64,
    input: usize,
    /// Asked of a span that is not open.
    refused: bool,
    answered: Option<(usize, Option<QueryAnswer>)>,
}

/// Everything that happened, as the test handed it in and the tracker
/// announced it.
struct Trace {
    handled: Vec<Handled>,
    reads: Vec<Read>,
    segs: Vec<Seg>,
    /// Where each power source was last cut.
    last_cut: BTreeMap<SourceId, u64>,
    /// Every place the latest cut moved to, in order.
    cut_values: Vec<u64>,
    spans: BTreeMap<SpanId, SpanRecord>,
    /// Open spans in opening order, the root first.
    open: Vec<SpanId>,
    queries: Vec<Asked>,
    /// Where the finish placed the last cut, and at which input.
    finish: Option<(u64, usize)>,
    ended: Option<(usize, SessionReport)>,
}

impl Trace {
    fn new(host: &Host) -> Self {
        let sources = host.sources();
        let root = SpanRecord {
            parent: None,
            sources: sources.clone(),
            opened: 0,
            closed: None,
            closed_by_ancestor: false,
            settled: None,
            weigh: None,
            cuts: Vec::new(),
        };
        Self {
            handled: Vec::new(),
            reads: Vec::new(),
            segs: Vec::new(),
            last_cut: sources.iter().map(|&source| (source, 0)).collect(),
            cut_values: vec![0],
            spans: BTreeMap::from([(SpanId::ROOT, root)]),
            open: vec![SpanId::ROOT],
            queries: Vec::new(),
            finish: None,
            ended: None,
        }
    }

    fn latest_cut(&self) -> u64 {
        *self.cut_values.last().expect("the opening cut")
    }

    fn is_open(&self, span: SpanId) -> bool {
        span != SpanId::ROOT && self.spans.get(&span).is_some_and(|record| record.closed.is_none())
    }

    /// `span`'s ancestors, its parent first, the root last.
    fn ancestors(&self, span: SpanId) -> Vec<SpanId> {
        std::iter::successors(self.spans[&span].parent, |id| self.spans[id].parent).collect()
    }

    /// Note the work `span` reported at its cut `at`, at input `input`.
    fn note_work(&mut self, span: SpanId, at: u64, input: usize, work: &Work) {
        let record = self.spans.get_mut(&span).expect("AC/PROF-16: work on a span never started");
        let amount = record.weigh.map_or(0.0, |kind| work.amount_of(kind));
        record.cuts.push((at, input, amount));
    }

    /// Cut each of `sources` at `at`, at input `input`.
    fn cut(&mut self, sources: &[SourceId], at: u64, input: usize) {
        if at > self.latest_cut() {
            self.cut_values.push(at);
        }
        for &source in sources {
            let from = self.last_cut.insert(source, at).expect("every power source is cut");
            if from < at {
                self.segs.push(Seg { source, from, to: at, placed: input });
            }
        }
        self.handled[input].latest_cut = self.latest_cut();
    }

    fn reads_of(&self, provider: ProviderId) -> impl Iterator<Item = &Read> {
        self.reads.iter().filter(move |read| read.provider == provider)
    }

    /// `provider`'s read out, the abandoned one included.
    fn out(&self, provider: ProviderId) -> Option<&Read> {
        self.reads_of(provider).find(|read| read.returned.is_none())
    }

    /// Reads out, oldest first, the abandoned ones included.
    fn reads_out(&self) -> Vec<usize> {
        let mut out: Vec<(u64, ProviderId, usize)> = (self.reads.iter().enumerate())
            .filter(|(_, read)| read.returned.is_none())
            .map(|(index, read)| (read.started, read.provider, index))
            .collect();
        out.sort();
        out.into_iter().map(|(.., index)| index).collect()
    }

    fn last_start(&self, provider: ProviderId) -> Option<u64> {
        self.reads_of(provider).last().map(|read| read.started)
    }

    /// The input `provider`'s opening read landed at.
    fn opening_landed(&self, provider: ProviderId) -> Option<usize> {
        self.reads_of(provider).next().and_then(|read| read.landed).map(|landed| landed.input)
    }

    /// Every span that ran on `seg`'s source over the whole of it, the root
    /// included: those that selected it, opened by its start and not closed
    /// before its end.
    fn active(&self, seg: &Seg) -> Vec<SpanId> {
        (self.spans.iter())
            .filter(|(_, record)| {
                record.sources.contains(&seg.source)
                    && record.opened <= seg.from
                    && record.closed.is_none_or(|(closed, _)| closed >= seg.to)
            })
            .map(|(&id, _)| id)
            .collect()
    }

    /// The innermost of `active`, the root with none (AC/PROF-19, AC/PROF-21).
    fn claimants(&self, active: &[SpanId]) -> Vec<SpanId> {
        let innermost: Vec<SpanId> = (active.iter().copied())
            .filter(|&span| span != SpanId::ROOT && !active.iter().any(|&other| self.ancestors(other).contains(&span)))
            .collect();
        if innermost.is_empty() { vec![SpanId::ROOT] } else { innermost }
    }
}

// ── bounds from the trace ────────────────────────────────────────────────

/// Whether `provider` is gone by input `k`: it panicked, or its cooldown is
/// `Never` and it has answered every source with samples over all its
/// reads. Then it covers every cut and is never read again (AC/MEAS-15,
/// AC/MEAS-57, AC/MEAS-58).
fn gone_by(trace: &Trace, host: &Host, provider: ProviderId, k: usize) -> bool {
    let mut answered = BTreeSet::new();
    for read in trace.reads_of(provider) {
        if read.panicked() && read.returned.as_ref().is_some_and(|returned| returned.input <= k) {
            return true;
        }
        if read.landed.is_some_and(|landed| landed.input <= k) {
            answered.extend(read.samples().into_iter().map(|(source, ..)| source));
        }
    }
    host.cooldown(provider).is_none() && host.serves(provider).iter().all(|source| answered.contains(source))
}

/// What the trace shows of how far `provider` may reach once input `by` is
/// handled. Never short of its reach: a cut it does not cover surely waits
/// on it; a cut it covers may not yet be.
struct Evidence {
    gone: bool,
    /// The furthest any landing, or any cut placed while a read hung, may
    /// have raised its watermark, plus what it holds past it (AC/MEAS-99 to
    /// AC/MEAS-101).
    reach: Option<u64>,
    /// Inputs its reads timed out at: a cut placed before one is covered by
    /// it (AC/MEAS-56).
    timed_out: Vec<usize>,
    /// The inputs its abandoned reads hung between: a cut placed then is
    /// covered at once (AC/MEAS-56).
    hung: Vec<(usize, usize)>,
}

impl Evidence {
    fn of(trace: &Trace, host: &Host, provider: ProviderId, by: usize) -> Self {
        let hold = host.hold(provider);
        let serves = host.serves(provider);
        let mut evidence = Evidence { gone: gone_by(trace, host, provider, by), reach: None, timed_out: Vec::new(), hung: Vec::new() };
        for read in trace.reads_of(provider) {
            let Some(landed) = read.landed.filter(|landed| landed.input <= by) else { continue };
            let latest = trace.handled[landed.input].latest_cut;
            let raised = if landed.timed_out {
                evidence.timed_out.push(landed.input);
                latest
            } else {
                read.covers.max(read.reached(&serves, latest).unwrap_or(0))
            };
            evidence.reach = evidence.reach.max(Some(raised + hold));
            evidence.hung.extend(read.hung());
        }
        for seg in trace.segs.iter().filter(|seg| seg.placed <= by && host.needs(seg.source).contains(&provider)) {
            if evidence.hung.iter().any(|&(from, to)| from < seg.placed && seg.placed < to) {
                evidence.reach = evidence.reach.max(Some(seg.to + hold));
            }
        }
        evidence
    }

    /// Whether a cut at `cut` µs, placed at input `placed`, may be covered.
    fn may_cover(&self, cut: u64, placed: usize) -> bool {
        self.gone
            || self.reach.is_some_and(|reach| reach >= cut)
            || self.timed_out.iter().any(|&input| input >= placed)
            || self.hung.iter().any(|&(from, to)| from < placed && placed < to)
    }
}

// ── the bills, from the finished trace ───────────────────────────────────

/// How far `provider` reaches after each input, by 08's rules applied to
/// the finished trace. `u64::MAX` once it covers every cut.
///
/// A read that lands raises the watermark to the cut it started after, or
/// as far as its samples reach (AC/MEAS-100); one that times out, to that
/// cut, then to the latest cut still waiting on it, and a cut placed while
/// it hangs is covered at once (AC/MEAS-56, AC/MEAS-98). The watermark only rises
/// (AC/MEAS-99); an intensity reaches one cooldown past it (AC/MEAS-101). A
/// panic, or a `Never` provider that has answered every source, covers
/// everything (AC/MEAS-15, AC/MEAS-57).
fn reach_after_each_input(trace: &Trace, host: &Host, provider: ProviderId) -> Vec<Option<u64>> {
    let hold = host.hold(provider);
    let serves = host.serves(provider);
    let never = host.cooldown(provider).is_none();
    let needing: Vec<&Seg> = trace.segs.iter().filter(|seg| host.needs(seg.source).contains(&provider)).collect();
    let reach = |watermark: Option<u64>, gone: bool| if gone { Some(u64::MAX) } else { watermark.map(|at| at + hold) };
    let covers = |watermark: Option<u64>, gone: bool, cut: u64| reach(watermark, gone).is_some_and(|reach| reach >= cut);
    let rise = |watermark: Option<u64>, to: u64| Some(watermark.map_or(to, |at| at.max(to)));

    let (mut watermark, mut gone, mut hanging) = (None, false, false);
    let mut answered = BTreeSet::new();
    let mut after = Vec::new();
    for (k, handled) in trace.handled.iter().enumerate() {
        for seg in needing.iter().filter(|seg| seg.placed == k) {
            if hanging && !covers(watermark, gone, seg.to) {
                watermark = rise(watermark, seg.to);
            }
        }
        for read in trace.reads_of(provider) {
            let back_here = read.returned.as_ref().is_some_and(|returned| returned.input == k);
            match read.landed.filter(|landed| landed.input == k) {
                Some(landed) if landed.timed_out => {
                    watermark = rise(watermark, read.covers);
                    let waiting = (needing.iter())
                        .filter(|seg| seg.placed < k && !covers(watermark, gone, seg.to))
                        .map(|seg| seg.to)
                        .max();
                    if let Some(latest) = waiting {
                        watermark = rise(watermark, latest);
                    }
                    if back_here {
                        gone |= read.panicked();
                    } else {
                        hanging = true;
                    }
                }
                Some(_) => {
                    gone |= read.panicked();
                    answered.extend(read.samples().into_iter().map(|(source, ..)| source));
                    gone |= never && serves.iter().all(|source| answered.contains(source));
                    let reached = read.reached(&serves, handled.latest_cut).unwrap_or(0);
                    watermark = rise(watermark, read.covers.max(reached));
                }
                None if back_here => {
                    hanging = false;
                    gone |= read.panicked();
                }
                None => {}
            }
        }
        after.push(reach(watermark, gone));
    }
    after
}

/// Every sample of `source` landed by input `by`, sorted by time then value
/// (AC/MEAS-68).
fn store(trace: &Trace, source: SourceId, by: usize) -> Vec<(u64, f64)> {
    let mut series: Vec<(u64, f64)> = (trace.reads.iter())
        .filter(|read| read.landed.is_some_and(|landed| landed.input <= by))
        .flat_map(Read::samples)
        .filter(|&(of, ..)| of == source)
        .map(|(_, stamp, value)| (stamp, value))
        .collect();
    series.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    series
}

/// What one segment was billed, from the finished trace.
#[derive(Debug, Clone)]
struct Billed {
    source: SourceId,
    to: u64,
    placed: usize,
    /// The input it was accounted at.
    accounted: usize,
    /// Its grid did not cover its end when it was placed.
    waited_on_grid: bool,
    active: Vec<SpanId>,
    claimants: Vec<SpanId>,
    /// Each claimant's share, summing to one (AC/PROF-22, AC/PROF-58).
    shares: Vec<(SpanId, f64)>,
    /// Shared by work: it waited for its weighing claimants (AC/PROF-59).
    weighed: bool,
    /// ... and was accounted later than its providers covered it.
    waited_for_work: bool,
    /// The input its providers covered it at: measured then, and counted by
    /// queries from then on where its shares do not matter (AC/PROF-61).
    measured: usize,
    /// The span all its claimants nest in, and that span's ancestors.
    common: Vec<SpanId>,
    /// Its whole bill, PUE included.
    usage: Use,
    samples: usize,
}

/// One stretch of a weighing span's own time, `(from, to]`, the work of its
/// kind reported over it, and the input from which no more can arrive.
#[derive(Debug, Clone, Copy)]
struct Stretch {
    from: u64,
    to: u64,
    amount: f64,
    final_at: Option<usize>,
}

/// A weighing span's stretches, from its own cuts as placed (AC/PROF-57):
/// the work passed at a cut covers the time since its previous one; at the
/// same instant it adds to the stretch ending there; at its start it is
/// ignored (AC/PROF-60). A stretch is final once a later cut closes the next
/// one, or the span closes (AC/PROF-59). Also whether work was ignored.
fn stretches(record: &SpanRecord) -> (Vec<Stretch>, bool) {
    let mut stretches: Vec<Stretch> = Vec::new();
    let mut at_start = false;
    let mut last = record.opened;
    for &(at, input, amount) in &record.cuts {
        if at > last {
            if let Some(previous) = stretches.last_mut() {
                previous.final_at = Some(input);
            }
            stretches.push(Stretch { from: last, to: at, amount, final_at: None });
            last = at;
        } else if let Some(previous) = stretches.last_mut() {
            previous.amount += amount;
        } else if amount != 0.0 {
            at_start = true;
        }
    }
    let closed = record.closed.map(|(_, input)| input);
    if let Some(latest) = stretches.last_mut() {
        latest.final_at = closed;
    }
    (stretches, at_start)
}

/// The work `record`'s span did over `[from, to]`, and the input from which
/// that is final: each stretch's amount times the part of it inside.
fn work_over(record: &SpanRecord, from: u64, to: u64) -> (f64, Option<usize>) {
    let (stretches, _) = stretches(record);
    let work = (stretches.iter())
        .map(|s| {
            let overlap = to.min(s.to).saturating_sub(from.max(s.from));
            s.amount * overlap as f64 / (s.to - s.from) as f64
        })
        .sum();
    // Past its latest own cut, only its close settles the stretch.
    let final_at = match stretches.iter().find(|s| s.from < to && to <= s.to) {
        Some(stretch) => stretch.final_at,
        None => record.closed.map(|(_, input)| input),
    };
    (work, final_at)
}

/// Whether `span` or a descendant is active in a segment shared by work, so
/// it can wait for its weighing claimants with no bound (AC/PROF-59,
/// AC/MEAS-83).
fn waits_for_work(trace: &Trace, span: SpanId) -> bool {
    trace.segs.iter().any(|seg| {
        let active = trace.active(seg);
        let (weighers, one_kind) = weighing(trace, &trace.claimants(&active));
        weighers.len() >= 2 && one_kind && active.iter().any(|&a| a == span || trace.ancestors(a).contains(&span))
    })
}

/// The warnings about work `span`'s settled report must carry: `MixedWork`
/// if it weighed a kind and claimed a segment with spans weighing another
/// (AC/PROF-58), `WorkAtStart` if work of its kind was placed at its start
/// (AC/PROF-60).
fn expected_work_warnings(trace: &Trace, span: SpanId) -> Vec<ReportWarning> {
    let record = &trace.spans[&span];
    let mixed = record.weigh.is_some()
        && trace.segs.iter().any(|seg| {
            let claimants = trace.claimants(&trace.active(seg));
            let (weighers, one_kind) = weighing(trace, &claimants);
            weighers.len() >= 2 && !one_kind && weighers.contains(&span)
        });
    let (_, at_start) = stretches(record);
    let mut warnings = Vec::new();
    if mixed {
        warnings.push(ReportWarning::MixedWork);
    }
    if at_start {
        warnings.push(ReportWarning::WorkAtStart);
    }
    warnings
}

/// The weighing claimants of a segment, and whether they weigh one kind.
fn weighing(trace: &Trace, claimants: &[SpanId]) -> (Vec<SpanId>, bool) {
    let weighing: Vec<SpanId> = claimants.iter().copied().filter(|span| trace.spans[span].weigh.is_some()).collect();
    let one_kind = weighing.iter().all(|span| trace.spans[span].weigh == trace.spans[&weighing[0]].weigh);
    (weighing, one_kind)
}

/// What every segment was billed. Each is accounted at the first input both
/// its providers reach its end (AC/MEAS-81), on every sample landed by then
/// (AC/PROF-31): `∫P dt` and `∫P·I dt` with power a line between samples and
/// intensity a step, both held past their edges (AC/MEAS-71 to AC/MEAS-77),
/// times the PUE, shared by the innermost running spans that selected its
/// source, or the root (AC/PROF-19, AC/PROF-21). Nothing is billed from a
/// source with no sample (AC/MEAS-75), and emissions are absent with no
/// intensity sample (AC/MEAS-80).
fn expected_bills(trace: &Trace, host: &Host) -> Vec<Billed> {
    let reach: BTreeMap<ProviderId, Vec<Option<u64>>> = (host.providers().into_iter())
        .map(|provider| (provider, reach_after_each_input(trace, host, provider)))
        .collect();
    let covered_at = |provider: ProviderId, seg: &Seg| -> usize {
        (seg.placed..trace.handled.len())
            .find(|&k| reach[&provider][k].is_some_and(|reach| reach >= seg.to))
            .unwrap_or_else(|| {
                panic!("AC/MEAS-54, AC/MEAS-81: {provider:?} never covered the cut at {} µs on {:?}", seg.to, seg.source)
            })
    };
    (trace.segs.iter())
        .map(|seg| {
            let accounted =
                host.needs(seg.source).into_iter().map(|provider| covered_at(provider, seg)).max().expect("a provider");
            // What it is billed when accounted at input `k`.
            let billed_at = |k: usize| {
                let power = store(trace, seg.source, k);
                let samples = power.iter().filter(|&&(stamp, _)| seg.from <= stamp && stamp < seg.to).count();
                let usage = if power.is_empty() {
                    Use::default()
                } else {
                    let grams = host
                        .grid
                        .as_ref()
                        .map(|_| store(trace, grid_source(), k))
                        .filter(|grid| !grid.is_empty())
                        .map(|grid| emissions(&power, &grid, seg.from, seg.to) / 3.6e6);
                    Use { joules: energy(&power, seg.from, seg.to), grams }.scale(host.pue)
                };
                (usage, samples)
            };
            let active = trace.active(seg);
            let claimants = trace.claimants(&active);
            // Two or more weighing one kind, and none another: shared by
            // the work each did here, once each one's is final (AC/PROF-58,
            // AC/PROF-59).
            let (weighers, one_kind) = weighing(trace, &claimants);
            let weighed = weighers.len() >= 2 && one_kind;
            let n = claimants.len() as f64;
            let mut shares: Vec<(SpanId, f64)> = claimants.iter().map(|&span| (span, 1.0 / n)).collect();
            let mut ready = accounted;
            if weighed {
                let work: Vec<(SpanId, f64)> = (weighers.iter())
                    .map(|&span| {
                        let (work, final_at) = work_over(&trace.spans[&span], seg.from, seg.to);
                        ready = ready.max(final_at.expect("AC/PROF-59: every span closes by the finish"));
                        (span, work)
                    })
                    .collect();
                let total: f64 = work.iter().map(|(_, work)| work).sum();
                if total > 0.0 {
                    let rest = weighers.len() as f64 / n;
                    for (span, share) in &mut shares {
                        if let Some((_, work)) = work.iter().find(|(weigher, _)| weigher == span) {
                            *share = rest * work / total;
                        }
                    }
                }
            }
            // Measured once covered, on what had landed then; only its
            // shares wait for work (AC/PROF-61).
            let (usage, samples) = billed_at(accounted);
            let common = (claimants.iter())
                .map(|&claimant| trace.ancestors(claimant))
                .reduce(|mut common, theirs| {
                    common.retain(|span| theirs.contains(span));
                    common
                })
                .unwrap_or_default();
            Billed {
                source: seg.source,
                to: seg.to,
                placed: seg.placed,
                accounted: ready,
                waited_on_grid: host.grid.is_some() && covered_at(GRID, seg) > seg.placed,
                claimants,
                shares,
                weighed,
                waited_for_work: ready > accounted,
                measured: accounted,
                common,
                active,
                usage,
                samples,
            }
        })
        .collect()
}

/// `span`'s report from the bills `counted` says it had: per selected
/// source what it and its descendants were billed, its own part, and the
/// samples inside the segments it was active in (AC/PROF-37 to AC/PROF-41).
fn expected_report(
    trace: &Trace,
    bills: &[Billed],
    span: SpanId,
    counted: impl Fn(&Billed) -> bool,
    duration_us: u64,
) -> Expected {
    let record = &trace.spans[&span];
    let mut own: BTreeMap<SourceId, Use> = BTreeMap::new();
    let mut descendants: BTreeMap<SourceId, Use> = BTreeMap::new();
    let mut samples: BTreeMap<SourceId, usize> = record.sources.iter().map(|&source| (source, 0)).collect();
    for bill in bills.iter().filter(|bill| bill.active.contains(&span) && counted(bill)) {
        *samples.get_mut(&bill.source).expect("active only on its sources") += bill.samples;
        for &(claimant, share) in &bill.shares {
            let share = bill.usage.scale(share);
            if claimant == span {
                own.entry(bill.source).or_default().add(share);
            } else if trace.ancestors(claimant).contains(&span) {
                descendants.entry(bill.source).or_default().add(share);
            }
        }
    }
    let per_source: BTreeMap<SourceId, Use> = (record.sources.iter())
        .map(|&source| {
            let mut usage = own.get(&source).copied().unwrap_or_default();
            usage.add(descendants.get(&source).copied().unwrap_or_default());
            (source, usage)
        })
        .collect();
    Expected {
        total: sum(per_source.values()),
        exclusive: sum(own.values()),
        claimed: sum(descendants.values()),
        duration_us,
        samples,
        per_source,
    }
}

/// The input `span` settles at: once it closed, every segment it was active
/// in is accounted, and every child settled (AC/PROF-32, AC/PROF-33).
fn settles_at(trace: &Trace, bills: &[Billed], span: SpanId) -> usize {
    let closed = trace.spans[&span].closed.expect("settled spans closed").1;
    let accounted = bills.iter().filter(|bill| bill.active.contains(&span)).map(|bill| bill.accounted);
    let children = (trace.spans.iter())
        .filter(|(_, record)| record.parent == Some(span))
        .map(|(&child, _)| settles_at(trace, bills, child));
    accounted.chain(children).fold(closed, usize::max)
}

/// Usage as 09 adds it up: emissions absent once any part that drew
/// energy had none (AC/PROF-45).
#[derive(Debug, Clone, Copy)]
struct Use {
    joules: f64,
    grams: Option<f64>,
}

impl Default for Use {
    fn default() -> Self {
        Self { joules: 0.0, grams: Some(0.0) }
    }
}

impl Use {
    fn add(&mut self, other: Use) {
        let absent = |usage: &Use| usage.grams.is_none() && usage.joules > 0.0;
        self.grams = if absent(self) || absent(&other) {
            None
        } else {
            Some(self.grams.unwrap_or(0.0) + other.grams.unwrap_or(0.0))
        };
        self.joules += other.joules;
    }

    fn scale(self, factor: f64) -> Use {
        Use { joules: self.joules * factor, grams: self.grams.map(|grams| grams * factor) }
    }
}

fn sum<'a>(parts: impl IntoIterator<Item = &'a Use>) -> Use {
    let mut total = Use::default();
    for &part in parts {
        total.add(part);
    }
    total
}

/// A report as it should read.
#[derive(Debug, Clone)]
struct Expected {
    per_source: BTreeMap<SourceId, Use>,
    total: Use,
    /// A span's own bill; the session's unclaimed part.
    exclusive: Use,
    /// What the descendants were billed: the session's claimed part.
    claimed: Use,
    duration_us: u64,
    samples: BTreeMap<SourceId, usize>,
}

// ── integrating the world ────────────────────────────────────────────────

/// An `Instant` power series over `[from, to]` µs: a straight line between
/// samples, the edge values held beyond them (AC/MEAS-71, AC/MEAS-74).
/// Pieces of `(start, end, value at start, value at end)`.
fn power_pieces(series: &[(u64, f64)], from: u64, to: u64) -> Vec<(u64, u64, f64, f64)> {
    let (first, last) = (series[0], series[series.len() - 1]);
    let mut pieces = Vec::new();
    if from < first.0 {
        pieces.push((from, to.min(first.0), first.1, first.1));
    }
    for pair in series.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let (start, end) = (from.max(a.0), to.min(b.0));
        if start < end {
            let line = |t: u64| a.1 + (b.1 - a.1) * (t - a.0) as f64 / (b.0 - a.0) as f64;
            pieces.push((start, end, line(start), line(end)));
        }
    }
    if to > last.0 {
        pieces.push((from.max(last.0), to, last.1, last.1));
    }
    pieces
}

/// A `Held` intensity series over `[from, to]` µs: each value held until
/// the next, the first held before it (AC/MEAS-72). Pieces of
/// `(start, end, value)`.
fn intensity_pieces(series: &[(u64, f64)], from: u64, to: u64) -> Vec<(u64, u64, f64)> {
    let (first, last) = (series[0], series[series.len() - 1]);
    let mut pieces = Vec::new();
    if from < first.0 {
        pieces.push((from, to.min(first.0), first.1));
    }
    for pair in series.windows(2) {
        let (start, end) = (from.max(pair[0].0), to.min(pair[1].0));
        if start < end {
            pieces.push((start, end, pair[0].1));
        }
    }
    if to > last.0 {
        pieces.push((from.max(last.0), to, last.1));
    }
    pieces
}

/// `∫P dt` in joules (AC/MEAS-76).
fn energy(power: &[(u64, f64)], from: u64, to: u64) -> f64 {
    power_pieces(power, from, to).iter().map(|&(start, end, a, b)| (a + b) / 2.0 * (end - start) as f64 * 1e-6).sum()
}

/// `∫P·I dt` in J·g/kWh, exact for every pair of readings (AC/MEAS-77).
fn emissions(power: &[(u64, f64)], grid: &[(u64, f64)], from: u64, to: u64) -> f64 {
    let intensity = intensity_pieces(grid, from, to);
    let mut total = 0.0;
    for (p_start, p_end, a, b) in power_pieces(power, from, to) {
        let line = |t: u64| a + (b - a) * (t - p_start) as f64 / (p_end - p_start) as f64;
        for &(i_start, i_end, value) in &intensity {
            let (start, end) = (p_start.max(i_start), p_end.min(i_end));
            if start < end {
                total += value * (line(start) + line(end)) / 2.0 * (end - start) as f64 * 1e-6;
            }
        }
    }
    total
}

fn close(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() <= 1e-9 * actual.abs().max(expected.abs()) + 1e-12
}

fn assert_usage(actual: &Usage, expected: &Use, what: &dyn Fn() -> String) {
    assert!(
        close(actual.energy.get(), expected.joules),
        "AC/TST-15, AC/PROF-31, AC/MEAS-76: {} used {} J, the world drew {} J",
        what(),
        actual.energy.get(),
        expected.joules
    );
    let grams = actual.emissions.map(|grams| grams.get());
    assert!(
        match (grams, expected.grams) {
            (Some(actual), Some(expected)) => close(actual, expected),
            (None, None) => true,
            _ => false,
        },
        "AC/MEAS-77, AC/PROF-45: {} emitted {grams:?} g, not {:?} g",
        what(),
        expected.grams
    );
}

fn assert_per_source(actual: &HashMap<SourceId, Usage>, expected: &Expected, what: &str) {
    let keys: BTreeSet<SourceId> = actual.keys().copied().collect();
    assert_eq!(
        keys,
        expected.per_source.keys().copied().collect(),
        "AC/PROF-37, AC/PROF-20, AC/PROF-27: the sources {what} reports"
    );
    for (source, usage) in &expected.per_source {
        assert_usage(&actual[source], usage, &|| format!("{what} on {source:?}"));
    }
}

fn assert_samples(actual: &HashMap<SourceId, usize>, expected: &Expected, what: &str) {
    let actual: BTreeMap<SourceId, usize> = actual.iter().map(|(&source, &count)| (source, count)).collect();
    assert_eq!(actual, expected.samples, "AC/PROF-41, AC/TST-30: the samples {what} had");
}

fn assert_span_report(report: &SpanReport, expected: &Expected) {
    let what = format!("{:?}", report.span_id);
    assert_per_source(&report.per_source, expected, &what);
    assert_usage(&report.total, &expected.total, &|| format!("{what} in total (AC/PROF-38)"));
    assert_usage(&report.exclusive, &expected.exclusive, &|| {
        format!("{what} itself (AC/PROF-39, AC/PROF-19, AC/PROF-21)")
    });
    assert_eq!(report.duration, Duration::from_micros(expected.duration_us), "AC/PROF-40: {what}'s duration");
    assert_samples(&report.samples, expected, &what);
}

fn assert_session_report(report: &SessionReport, expected: &Expected) {
    assert_per_source(&report.per_source, expected, "the session");
    assert_usage(&report.total, &expected.total, &|| "the session in total".to_owned());
    assert_usage(&report.claimed, &expected.claimed, &|| "the spans (AC/PROF-52)".to_owned());
    assert_usage(&report.unclaimed, &expected.exclusive, &|| "the root (AC/PROF-52)".to_owned());
    assert_eq!(
        report.duration,
        Duration::from_micros(expected.duration_us),
        "AC/PROF-6, AC/PROF-53: the session runs to the finish, placed at the latest of its stamp and the latest cut"
    );
    assert_samples(&report.samples, expected, "the session");
}

/// Every figure in `usage` is non-negative.
fn assert_non_negative(usage: &Usage, what: &str) {
    assert!(usage.energy.get() >= 0.0, "AC/TST-28: {what} used {} J", usage.energy.get());
    if let Some(grams) = usage.emissions {
        assert!(grams.get() >= 0.0, "AC/TST-28: {what} emitted {} g", grams.get());
    }
}

// ── the driver ───────────────────────────────────────────────────────────

/// What one input should make the tracker do, from the spec directly.
#[derive(Debug, Default)]
struct Expect {
    /// Where the command's cut is placed (AC/PROF-6, AC/PROF-53).
    placed: Option<u64>,
    refused: bool,
    /// The reads due to land, and what of each source (AC/MEAS-56,
    /// AC/MEAS-98).
    landings: Vec<(usize, BTreeMap<SourceId, Kind>)>,
}

/// The tracker state, and the trace of what it was handed and announced.
struct Driven {
    state: TrackerState,
    base: Instant,
    /// Now, in ms.
    now: u64,
    host: Host,
    trace: Trace,
    next_query: u64,
    finished: bool,
    /// When the session ended, in ms.
    ended_now: Option<u64>,
    /// How many ms the tracker was not woken for, because a read came back
    /// and was handled first (AC/MEAS-98).
    skipped: u64,
    /// The reference's open spans before the step being applied.
    open: Vec<usize>,
    seen: Seen,
    /// The kind the start being handed in weighs, if any.
    weigh_next: Option<&'static str>,
}

impl Driven {
    fn instant(&self, ms: u64) -> Instant {
        self.base + Duration::from_millis(ms)
    }

    fn millis(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.base).as_millis() as u64
    }

    /// Note an input handed in at `now`; its index.
    fn begin(&mut self, input: Input, now: u64) -> usize {
        let latest_cut = self.trace.latest_cut();
        self.trace.handled.push(Handled { input, now, latest_cut, skipped: self.skipped });
        self.trace.handled.len() - 1
    }

    /// Hand the `k`-th input to the tracker state, then check what it did.
    fn hand(&mut self, k: usize, expect: Expect, input: impl FnOnce(&mut TrackerState, Instant)) {
        let now = self.instant(self.trace.handled[k].now);
        input(&mut self.state, now);
        self.after(k, expect);
    }

    /// Take what the `k`-th input made the tracker announce into the trace,
    /// checking each effect, then the bounds.
    fn after(&mut self, k: usize, mut expect: Expect) {
        let Handled { input, now, .. } = self.trace.handled[k];
        let segs_before = self.trace.segs.len();
        let effects: Vec<TrackerEffect> = std::iter::from_fn(|| self.state.poll_effect()).collect();
        let count = effects.len();
        let (mut placed, mut refused, mut started) = (None, false, 0);
        for (index, effect) in effects.into_iter().enumerate() {
            match effect {
                TrackerEffect::StartRead(provider) => {
                    self.read_started(k, provider);
                    started += 1;
                }
                TrackerEffect::ReadLanded { outcomes } => self.read_landed(k, &outcomes, &mut expect.landings),
                TrackerEffect::SpanStarted { span, parent, selection, at, .. } => {
                    placed = Some(micros(at));
                    self.span_started(k, span, parent, &selection, micros(at));
                }
                TrackerEffect::SpanStopped { span, at, work } => {
                    placed = Some(micros(at));
                    self.trace.note_work(span, micros(at), k, &work);
                    self.span_stopped(k, span, micros(at));
                }
                TrackerEffect::Marked { span, at, work } => {
                    placed = Some(micros(at));
                    self.trace.note_work(span, micros(at), k, &work);
                    let sources = self.trace.spans.get(&span).expect("AC/PROF-16: a mark on a span never started").sources.clone();
                    self.trace.cut(&sources, micros(at), k);
                }
                TrackerEffect::CommandRefused { .. } => refused = true,
                TrackerEffect::SpanSettled(report) => self.span_settled(k, report),
                TrackerEffect::SessionEnded(report) => {
                    assert_eq!(index + 1, count, "AC/ENG-27: the session's end is its last effect");
                    self.session_ended(k, report);
                }
                TrackerEffect::QueryAnswered { query, answer } => self.query_answered(k, query, answer),
            }
        }
        assert!(
            expect.landings.is_empty(),
            "AC/MEAS-56, AC/MEAS-98: at {now} ms these reads were due to land and did not: {:?}",
            expect.landings
        );
        assert_eq!(refused, expect.refused, "AC/PROF-17, AC/PROF-18: whether the command was refused");
        assert_eq!(placed, expect.placed, "AC/PROF-6, AC/PROF-53: where the command's cut was placed");
        if refused || input == Input::Query {
            assert_eq!(started, 0, "AC/MEAS-2: a refused command or a query started a read");
        }
        if matches!(input, Input::Stop | Input::Mark) && self.trace.segs.len() > segs_before && started == 0 {
            self.seen.shared = 1;
        }
        self.bounds(k);
    }

    /// A read started: at most one out per provider, a cooldown after the
    /// last, never once the provider is gone (AC/MEAS-49, AC/MEAS-50,
    /// AC/MEAS-57, AC/MEAS-58, AC/MEAS-61).
    fn read_started(&mut self, k: usize, provider: ProviderId) {
        let now = self.trace.handled[k].now;
        assert!(
            !gone_by(&self.trace, &self.host, provider, k),
            "AC/MEAS-15, AC/MEAS-57, AC/MEAS-58, AC/MEAS-62: {provider:?} is gone, and was read again at {now} ms"
        );
        if let Some(out) = self.trace.out(provider) {
            panic!("AC/MEAS-50: {provider:?} read at {now} ms with its read from {} ms still out", out.started);
        }
        match self.trace.last_start(provider) {
            Some(last) => {
                let cooldown = self.host.cooldown(provider).unwrap_or(0);
                assert!(
                    now >= last + cooldown,
                    "AC/MEAS-49, AC/MEAS-61, AC/TST-18: {provider:?} read at {now} ms, inside the {cooldown} ms cooldown from its read at {last} ms"
                );
            }
            None => assert_eq!(k, 0, "AC/MEAS-4: {provider:?} first read at {now} ms, not at the opening"),
        }
        let covers = self.trace.latest_cut();
        self.trace.reads.push(Read { provider, started: now, covers, returned: None, landed: None });
    }

    /// A read landed: one that was due, as the test returned it (AC/MEAS-56,
    /// AC/MEAS-59, AC/MEAS-98, AC/TST-36).
    fn read_landed(
        &mut self,
        k: usize,
        outcomes: &HashMap<SourceId, Observation>,
        due: &mut Vec<(usize, BTreeMap<SourceId, Kind>)>,
    ) {
        let now = self.trace.handled[k].now;
        let kinds: BTreeMap<SourceId, Kind> = outcomes.iter().map(|(&source, observation)| (source, kind(observation))).collect();
        let provider = kinds.keys().next().expect("AC/MEAS-1: a read lands for every source it serves").provider();
        let position = (due.iter().position(|&(index, _)| self.trace.reads[index].provider == provider))
            .unwrap_or_else(|| panic!("AC/MEAS-56, AC/MEAS-98: {provider:?} landed at {now} ms with no read of it due to: {kinds:?}"));
        let (index, expected) = due.remove(position);
        let read = &self.trace.reads[index];
        assert_eq!(
            kinds, expected,
            "AC/MEAS-17 to AC/MEAS-26, AC/MEAS-56, AC/MEAS-59, AC/MEAS-98, AC/TST-36: what {provider:?}'s read from {} ms landed as at {now} ms",
            read.started
        );
        if let Some(Returned { handed: Handed::Replies(replies), .. }) = &read.returned {
            for (source, observation) in outcomes {
                if let (Observation::Samples(samples), Some(Reply::Sample(stamp, value))) = (observation, replies.get(source)) {
                    let landed: Vec<(u64, f64)> =
                        samples.iter().map(|sample| (micros(*sample.observed_at()), sample.value())).collect();
                    assert_eq!(landed, vec![(*stamp, *value)], "AC/MEAS-17: the samples {source:?} landed with");
                }
            }
        }
        let timed_out = expected.values().all(|&kind| kind == Kind::TimedOut);
        self.trace.reads[index].landed = Some(Landing { input: k, timed_out });
    }

    fn span_started(&mut self, k: usize, span: SpanId, parent: Option<SpanId>, selection: &SourceSelection, at: u64) {
        let sources: Vec<SourceId> = (self.host.sources().into_iter())
            .filter(|source| match selection {
                SourceSelection::Sources(named) => named.contains(source),
                _ => true,
            })
            .collect();
        self.trace.cut(&sources, at, k);
        let record = SpanRecord {
            parent: Some(parent.unwrap_or(SpanId::ROOT)),
            sources,
            opened: at,
            closed: None,
            closed_by_ancestor: false,
            settled: None,
            weigh: self.weigh_next,
            cuts: Vec::new(),
        };
        self.trace.spans.insert(span, record);
        self.trace.open.push(span);
    }

    /// A stop closes the span and every open descendant, cutting all their
    /// sources while they still run (AC/PROF-10).
    fn span_stopped(&mut self, k: usize, span: SpanId, at: u64) {
        let trace = &self.trace;
        let closing: Vec<SpanId> =
            trace.open.iter().copied().filter(|&open| open == span || trace.ancestors(open).contains(&span)).collect();
        let mut sources: Vec<SourceId> = closing.iter().flat_map(|id| trace.spans[id].sources.clone()).collect();
        sources.sort();
        sources.dedup();
        if sources.len() > trace.spans[&span].sources.len() {
            self.seen.descendant_sources = 1;
        }
        self.trace.cut(&sources, at, k);
        for id in &closing {
            let record = self.trace.spans.get_mut(id).expect("open spans are held");
            record.closed = Some((at, k));
            record.closed_by_ancestor = *id != span;
        }
        self.trace.open.retain(|open| !closing.contains(open));
    }

    /// A span settled: once, closed, after its children, and not before a
    /// read reaching its stop landed for every provider its sources need
    /// (AC/MEAS-100, AC/MEAS-101, AC/PROF-32, AC/PROF-33, AC/TST-16,
    /// AC/TST-20).
    fn span_settled(&mut self, k: usize, report: SpanReport) {
        let now = self.trace.handled[k].now;
        let span = report.span_id;
        assert!(span != SpanId::ROOT, "AC/TST-16: the root settled as a span");
        let record = self.trace.spans.get(&span).unwrap_or_else(|| panic!("AC/TST-16: {span:?} settled but never started"));
        assert!(record.settled.is_none(), "AC/PROF-33: {span:?} settled twice");
        let Some((stop, _)) = record.closed else { panic!("AC/PROF-32: {span:?} settled while open") };
        assert!(
            self.trace.spans.values().all(|child| child.parent != Some(span) || child.settled.is_some()),
            "AC/PROF-33: {span:?} settled before a child"
        );
        for usage in report.per_source.values().chain([&report.total, &report.exclusive]) {
            assert_non_negative(usage, &format!("{span:?}"));
        }
        if record.opened < stop {
            for &source in &record.sources {
                let seg = (self.trace.segs.iter())
                    .find(|seg| seg.source == source && seg.to == stop)
                    .expect("a stop cuts its sources");
                for provider in self.host.needs(source) {
                    assert!(
                        Evidence::of(&self.trace, &self.host, provider, k).may_cover(stop, seg.placed),
                        "AC/MEAS-100, AC/MEAS-101, AC/PROF-32, AC/TST-20: {span:?} settled at {now} ms before {provider:?} reached its stop at {stop} µs on {source:?}"
                    );
                }
            }
        }
        self.trace.spans.get_mut(&span).expect("held").settled = Some((k, report));
    }

    /// The session ended: after the finish, once every opening read landed
    /// and every cut is covered (AC/MEAS-4, AC/MEAS-81, AC/PROF-35).
    fn session_ended(&mut self, k: usize, report: SessionReport) {
        let now = self.trace.handled[k].now;
        assert!(self.trace.ended.is_none(), "the session ended twice");
        assert!(self.trace.finish.is_some(), "AC/PROF-35: the session ended before the finish");
        for provider in self.host.providers() {
            assert!(
                self.trace.opening_landed(provider).is_some_and(|landed| landed <= k),
                "AC/MEAS-4: the session ended at {now} ms before {provider:?}'s opening read landed"
            );
            let evidence = Evidence::of(&self.trace, &self.host, provider, k);
            for seg in self.trace.segs.iter().filter(|seg| self.host.needs(seg.source).contains(&provider)) {
                assert!(
                    evidence.may_cover(seg.to, seg.placed),
                    "AC/MEAS-81, AC/PROF-35: the session ended at {now} ms before {provider:?} reached the cut at {} µs on {:?}",
                    seg.to,
                    seg.source
                );
            }
        }
        for usage in report.per_source.values().chain([&report.total, &report.claimed, &report.unclaimed]) {
            assert_non_negative(usage, "the session");
        }
        self.ended_now = Some(now);
        self.trace.ended = Some((k, report));
    }

    /// A query answered: once, refused at once when its span is not open,
    /// and not before a read covering the end of every segment it waits on
    /// landed (AC/PROF-34, AC/PROF-35).
    fn query_answered(&mut self, k: usize, id: QueryId, answer: Result<QueryAnswer, TrackerError>) {
        let now = self.trace.handled[k].now;
        let index = (self.trace.queries.iter().position(|asked| asked.id == id))
            .unwrap_or_else(|| panic!("AC/PROF-34: {id:?} answered, never asked"));
        let asked = &self.trace.queries[index];
        assert!(asked.answered.is_none(), "AC/PROF-34: {id:?} answered twice");
        match (&answer, asked.refused, asked.span == SpanId::ROOT) {
            (Err(_), true, _) => assert_eq!(k, asked.input, "AC/PROF-34: a query on a span not open is refused at once"),
            (Ok(QueryAnswer::Span(_)), false, false) | (Ok(QueryAnswer::Session(_)), false, true) => {
                let may_be_accounted = |seg: &Seg| {
                    let covers = |provider| Evidence::of(&self.trace, &self.host, provider, k).may_cover(seg.to, seg.placed);
                    self.host.needs(seg.source).into_iter().find(|&provider| !covers(provider))
                };
                let ended_by = |seg: &Seg| seg.to <= asked.at && self.trace.active(seg).contains(&asked.span);
                // Every segment ending by its time, whenever it was cut.
                let early = (self.trace.segs.iter()).filter(|seg| ended_by(seg)).find_map(|seg| Some((seg, may_be_accounted(seg)?)));
                if let Some((seg, provider)) = early {
                    panic!(
                        "AC/PROF-34, AC/PROF-35: {id:?} as of {} µs answered at {now} ms before {provider:?} reached the cut at {} µs on {:?}",
                        asked.at, seg.to, seg.source
                    );
                }
                if self.trace.segs.iter().any(|seg| ended_by(seg) && seg.placed > asked.input) {
                    self.seen.query_cut_after = 1;
                }
            }
            _ => panic!("AC/PROF-34, AC/PROF-35: {id:?} on {:?} answered {answer:?}", asked.span),
        }
        self.trace.queries[index].answered = Some((k, answer.ok()));
    }

    /// After every input: each provider not gone is read while its read is
    /// out, or once its watchdog or a waiting cut's cooldown is due; the
    /// tracker asks to be woken no later than that, and never in the past;
    /// every span settles, and the session ends, within its bound.
    fn bounds(&self, k: usize) {
        let Handled { input, now, skipped, .. } = self.trace.handled[k];
        let poll = self.state.poll_timeout().map(|at| self.millis(at));
        if self.trace.ended.is_some() {
            assert_eq!(poll, None, "AC/ENG-27: woken at {poll:?} ms once the session ended");
            return;
        }
        let mut due: Option<(u64, String)> = None;
        let mut need = |at: u64, why: String| {
            if due.as_ref().is_none_or(|(earliest, _)| at < *earliest) {
                due = Some((at, why));
            }
        };
        for provider in self.host.providers() {
            if gone_by(&self.trace, &self.host, provider, k) {
                continue;
            }
            match self.trace.out(provider) {
                Some(read) if read.landed.is_none() => {
                    need(read.deadline(), format!("{provider:?}'s read from {} ms times out", read.started));
                }
                // Abandoned: nothing waits on it (AC/MEAS-56).
                Some(_) => {}
                None => {
                    let last = self.trace.last_start(provider).expect("every provider is read at the opening");
                    let watchdog = last + watchdog(self.host.cooldown(provider));
                    assert!(
                        now < watchdog,
                        "AC/MEAS-61, AC/MEAS-62: at {now} ms nothing has read {provider:?} since {last} ms, and none is out"
                    );
                    need(watchdog, format!("{provider:?}'s watchdog is due"));
                    let evidence = Evidence::of(&self.trace, &self.host, provider, k);
                    let waiting = (self.trace.segs.iter())
                        .filter(|seg| self.host.needs(seg.source).contains(&provider))
                        .find(|seg| !evidence.may_cover(seg.to, seg.placed));
                    if let Some(seg) = waiting {
                        let free = last + self.host.cooldown(provider).unwrap_or(0);
                        assert!(
                            now < free,
                            "AC/MEAS-14, AC/MEAS-49, AC/MEAS-54: at {now} ms the cut at {} µs on {:?} waits on {provider:?}, free since {free} ms, and no read of it is out",
                            seg.to,
                            seg.source
                        );
                        need(free, format!("the cut at {} µs on {:?} waits on {provider:?}", seg.to, seg.source));
                    }
                }
            }
        }
        if let Some((at, why)) = due {
            assert!(
                poll.is_some_and(|poll| poll <= at),
                "AC/MEAS-54, AC/MEAS-56, AC/MEAS-61: after {now} ms woken at {poll:?} ms, but {why} at {at} ms"
            );
        }
        if input != Input::Read {
            assert!(poll.is_none_or(|poll| poll > now), "AC/MEAS-54: after {now} ms woken at {poll:?} ms, in the past");
        }
        // Within `max(cooldown, timeout) + timeout` of the cut, the longest
        // over the providers it needs, plus the time the tracker was not
        // woken because a read came back first (AC/MEAS-54, AC/MEAS-83,
        // AC/TST-19, AC/ENG-27).
        let limit = |closed: usize, wait: u64| {
            let handled = self.trace.handled[closed];
            handled.now + wait + (skipped - handled.skipped)
        };
        for (&span, record) in &self.trace.spans {
            // A weighed segment waits for its claimants' work, with no
            // timeout (AC/PROF-59): its spans have no settle bound.
            if waits_for_work(&self.trace, span) {
                continue;
            }
            if let (Some((stop, closed)), None, false) = (record.closed, &record.settled, span == SpanId::ROOT) {
                let limit = limit(closed, self.subtree_wait(span));
                assert!(now <= limit, "AC/MEAS-83, AC/TST-19: {span:?}, stopped at {stop} µs, not settled at {now} ms (bound {limit} ms)");
            }
        }
        if let Some((_, finished)) = self.trace.finish {
            let wait = self.host.providers().into_iter().map(|provider| self.host.longest_wait(provider)).max().unwrap_or(0);
            let limit = limit(finished, wait);
            assert!(now <= limit, "AC/ENG-27, AC/MEAS-54: finished, not ended at {now} ms (bound {limit} ms)");
        }
    }

    /// The longest a cut of `span` or a descendant can wait on a provider.
    fn subtree_wait(&self, span: SpanId) -> u64 {
        (self.trace.spans.iter())
            .filter(|&(&id, _)| id == span || self.trace.ancestors(id).contains(&span))
            .flat_map(|(_, record)| record.sources.iter().flat_map(|&source| self.host.needs(source)))
            .map(|provider| self.host.longest_wait(provider))
            .max()
            .unwrap_or(0)
    }

    /// Let time reach `ms`, handling each deadline on the way in order.
    fn advance_to(&mut self, ms: u64) {
        let mut handled = 0;
        while let Some(deadline) = self.state.poll_timeout() {
            let deadline_ms = self.millis(deadline);
            if deadline_ms > ms {
                break;
            }
            handled += 1;
            assert!(handled < 10_000, "AC/MEAS-54: deadlines keep coming at {deadline_ms} ms");
            self.now = self.now.max(deadline_ms);
            // Every read out past its timeout lands timed out (AC/MEAS-56).
            let landings: Vec<(usize, BTreeMap<SourceId, Kind>)> = (self.trace.reads.iter().enumerate())
                .filter(|(_, read)| read.returned.is_none() && read.landed.is_none() && read.deadline() <= deadline_ms)
                .map(|(index, read)| {
                    (index, self.host.serves(read.provider).into_iter().map(|source| (source, Kind::TimedOut)).collect())
                })
                .collect();
            if !landings.is_empty() {
                self.seen.timed_out = 1;
            }
            let k = self.begin(Input::Timeout, deadline_ms);
            self.hand(k, Expect { landings, ..Expect::default() }, |state, now| state.handle_timeout(now));
        }
        self.now = self.now.max(ms);
    }

    /// Hand in `command`, stamped `stamp` µs.
    fn command(&mut self, command: TrackerCommand, stamp: u64) {
        let latest = self.trace.latest_cut();
        let (input, refused, placed) = match &command {
            TrackerCommand::Start { parent, .. } => {
                // AC/PROF-17, AC/PROF-18; joined to the latest cut if less
                // than 1 ms after it (AC/PROF-53).
                let refused = self.finished || parent.is_some_and(|parent| !self.trace.is_open(parent));
                (Input::Start, refused, if stamp >= latest + 1_000 { stamp } else { latest })
            }
            TrackerCommand::Stop { id, .. } | TrackerCommand::Mark { id, .. } => {
                let refused = self.finished || !self.trace.is_open(*id);
                if refused && !self.finished && self.trace.spans.get(id).is_some_and(|record| record.closed_by_ancestor) {
                    self.seen.refused_descendant = 1;
                }
                let input = if matches!(command, TrackerCommand::Stop { .. }) { Input::Stop } else { Input::Mark };
                // Never joined; never before the latest cut (AC/PROF-6).
                (input, refused, stamp.max(latest))
            }
        };
        if !refused {
            if input == Input::Start && stamp > latest && stamp < latest + 1_000 {
                self.seen.joined = 1;
            }
            if stamp < latest {
                self.seen.moved_up = 1;
            }
            if matches!(command, TrackerCommand::Start { parent: Some(_), .. }) {
                self.seen.nested = 1;
            }
        }
        let k = self.begin(input, self.now);
        let expect = Expect { placed: (!refused).then_some(placed), refused, ..Expect::default() };
        self.hand(k, expect, |state, now| state.handle_command(command, now));
    }

    /// The finish, stamped `stamp` µs: the last cut on every source, placed
    /// like a stop, closing every span (AC/PROF-6). A second changes nothing.
    fn finish(&mut self, stamp: u64) {
        let k = self.begin(Input::Finish, self.now);
        if !self.finished {
            self.finished = true;
            let at = stamp.max(self.trace.latest_cut());
            self.trace.finish = Some((at, k));
            let sources = self.host.sources();
            self.trace.cut(&sources, at, k);
            for span in std::mem::take(&mut self.trace.open) {
                self.trace.spans.get_mut(&span).expect("open spans are held").closed = Some((at, k));
            }
        }
        self.hand(k, Expect::default(), |state, now| state.handle_finish(at_us(stamp), now));
    }

    fn query(&mut self, span: Option<SpanId>, at: u64) {
        let id = QueryId(self.next_query);
        self.next_query += 1;
        let k = self.begin(Input::Query, self.now);
        let refused = span.is_some_and(|span| !self.trace.is_open(span));
        let asked = Asked { id, span: span.unwrap_or(SpanId::ROOT), at, input: k, refused, answered: None };
        self.trace.queries.push(asked);
        let query = match span {
            Some(span) => Query::SpanReport { span, at: at_us(at) },
            None => Query::SessionStats { at: at_us(at) },
        };
        self.hand(k, Expect::default(), |state, _| state.handle_query(id, query));
    }

    fn return_read(&mut self, back: Back) {
        let reads = self.trace.reads_out();
        if reads.is_empty() {
            return self.advance_to(self.now + back.lag);
        }
        self.return_one(reads[back.which % reads.len()], back);
    }

    /// Hand back the `index`-th read.
    fn return_one(&mut self, index: usize, back: Back) {
        let read = &self.trace.reads[index];
        let (provider, started, deadline, hanging) = (read.provider, read.started, read.deadline(), read.landed.is_some());
        // A read past its deadline may return before the tracker handles
        // the deadline (AC/MEAS-98).
        let returned = match back.past_deadline {
            Some(extra) if !hanging => self.now.max(started + TIMEOUT_MS + extra),
            _ => self.now,
        };
        let (outcome, handed) = respond(&self.host, provider, back.outcome, back.value, back.shift, returned);
        // Handled `lag` later, before any deadline still waiting (AC/MEAS-98).
        let now = returned + back.lag;
        self.skipped += now - self.now;
        if hanging {
            self.seen.late_return = 1;
            if matches!(back.outcome, Outcome::Panicked) {
                self.seen.late_panic = 1;
            }
        } else if returned > deadline {
            self.seen.past_deadline = 1;
        } else if now > deadline {
            self.seen.late_but_in_time = 1;
        }
        if matches!(back.outcome, Outcome::Panicked) {
            self.seen.panicked = 1;
        }
        self.now = now;
        let k = self.begin(Input::Read, now);
        // Judged by when it returned: past its deadline it lands timed out,
        // abandoned it lands nothing (AC/MEAS-56, AC/MEAS-98).
        let serves = self.host.serves(provider);
        let landings = match () {
            _ if hanging => Vec::new(),
            _ if returned > deadline => vec![(index, serves.iter().map(|&source| (source, Kind::TimedOut)).collect())],
            _ => vec![(index, kinds_of(&handed, &serves))],
        };
        self.trace.reads[index].returned = Some(Returned { input: k, handed });
        let returned_at = self.instant(returned);
        self.hand(k, Expect { landings, ..Expect::default() }, |state, now| {
            state.handle_read(ReadResult { provider, returned_at, outcome }, now)
        });
        self.advance_to(now);
    }

    /// Check every report against the bills from the finished trace: each
    /// span settled when its last segment was accounted and its last child
    /// settled, with what they were billed; the session likewise; each query
    /// when what ended by its time was accounted, with what was accounted by
    /// then (AC/TST-15, AC/PROF-31 to AC/PROF-35, AC/MEAS-81).
    fn check_trace(&mut self) {
        let trace = &self.trace;
        let bills = expected_bills(trace, &self.host);
        let at_ms = |k: usize| trace.handled[k].now;
        for (&span, record) in trace.spans.iter().filter(|&(&span, _)| span != SpanId::ROOT) {
            let (settled, report) = record.settled.as_ref().expect("every span settled");
            let due = settles_at(trace, &bills, span);
            assert_eq!(
                *settled,
                due,
                "AC/PROF-32, AC/PROF-33, AC/MEAS-81: {span:?} settled at {} ms, everything it waits on accounted at {} ms",
                at_ms(*settled),
                at_ms(due)
            );
            let (stop, _) = record.closed.expect("settled spans closed");
            assert_span_report(report, &expected_report(trace, &bills, span, |bill| bill.accounted <= *settled, stop - record.opened));
            let work =
                |w: &&ReportWarning| matches!(w, ReportWarning::MixedWork | ReportWarning::WorkAtStart | ReportWarning::WorkPending { .. });
            let warned: Vec<ReportWarning> = report.warnings.iter().filter(work).cloned().collect();
            let expected = expected_work_warnings(trace, span);
            assert_eq!(warned, expected, "AC/PROF-58, AC/PROF-60: the warnings about {span:?}'s work");
            let seen = &mut self.seen;
            if expected.contains(&ReportWarning::MixedWork) {
                seen.mixed_work = 1;
            }
            if expected.contains(&ReportWarning::WorkAtStart) {
                seen.work_at_start = 1;
            }
            let cuts = &record.cuts;
            if record.weigh.is_some() && cuts.windows(2).any(|pair| pair[0].0 == pair[1].0 && pair[0].0 > record.opened && pair[1].2 > 0.0) {
                seen.same_instant = 1;
            }
        }

        let (ended, report) = trace.ended.as_ref().expect("ended");
        let (finish, finished) = trace.finish.expect("finished");
        let openings = self.host.providers().into_iter().map(|provider| trace.opening_landed(provider).expect("landed"));
        let due = bills.iter().map(|bill| bill.accounted).chain(openings).fold(finished, usize::max);
        assert_eq!(
            *ended,
            due,
            "AC/MEAS-4, AC/PROF-35: the session ended at {} ms, everything accounted and every opening read landed at {} ms",
            at_ms(*ended),
            at_ms(due)
        );
        assert_session_report(report, &expected_report(trace, &bills, SpanId::ROOT, |_| true, finish));

        for asked in trace.queries.iter().filter(|asked| !asked.refused) {
            let (answered, answer) = asked.answered.as_ref().expect("every query answered");
            // Everything that ended by its time, whenever it was cut, and no
            // more: the last of those to be accounted answers it (AC/PROF-34).
            // A query never waits for work (AC/PROF-61): what it waits on
            // is measured, not shared.
            let waits_on = |bill: &Billed| bill.to <= asked.at && bill.active.contains(&asked.span) && bill.placed <= *answered;
            let due = bills.iter().filter(|bill| waits_on(bill)).map(|bill| bill.measured).fold(asked.input, usize::max);
            assert_eq!(
                *answered,
                due,
                "AC/PROF-34, AC/PROF-35: {:?} as of {} µs answered at {} ms, what it waits on accounted at {} ms",
                asked.id,
                asked.at,
                at_ms(*answered),
                at_ms(due)
            );
            let record = &trace.spans[&asked.span];
            let end = record.closed.filter(|&(_, closed)| closed <= *answered).map_or(asked.at, |(at, _)| at);
            // Answered once the last segment it waits on is accounted: what
            // its input accounted after that comes later (AC/MEAS-81).
            let measured = |bill: &Billed| bill.measured < *answered || (bill.measured == *answered && waits_on(bill));
            // Its share matters to the span: it claims it, or nests a
            // claimant below the span they all nest in. Such a segment waiting
            // for work is left out until it is shared (AC/PROF-61).
            let depends = |bill: &Billed| {
                bill.waited_for_work
                    && !bill.common.contains(&asked.span)
                    && (bill.claimants.iter()).any(|&c| c == asked.span || trace.ancestors(c).contains(&asked.span))
            };
            let pending = |bill: &Billed| depends(bill) && measured(bill) && bill.accounted > *answered;
            let counted = |bill: &Billed| measured(bill) && !pending(bill);
            let expected = expected_report(trace, &bills, asked.span, counted, end.saturating_sub(record.opened));
            let mut left_out: Vec<SourceId> =
                bills.iter().filter(|bill| bill.active.contains(&asked.span) && pending(bill)).map(|bill| bill.source).collect();
            left_out.sort();
            left_out.dedup();
            if !left_out.is_empty() {
                self.seen.work_pending = 1;
            }
            match answer {
                Some(QueryAnswer::Span(report)) => {
                    assert_span_report(report, &expected);
                    let pending: Vec<&ReportWarning> =
                        report.warnings.iter().filter(|w| matches!(w, ReportWarning::WorkPending { .. })).collect();
                    let expected = if left_out.is_empty() { Vec::new() } else { vec![ReportWarning::WorkPending { sources: left_out }] };
                    assert_eq!(pending, expected.iter().collect::<Vec<_>>(), "AC/PROF-62: what {:?}'s usage so far leaves out", asked.span);
                }
                Some(QueryAnswer::Session(report)) => assert_session_report(report, &expected),
                None => unreachable!("checked when answered"),
            }
            let seen = &mut self.seen;
            if *answered > asked.input {
                seen.query_waited = 1;
                if bills.iter().any(|bill| waits_on(bill) && bill.to == asked.at && bill.accounted > asked.input) {
                    seen.query_on_end = 1;
                }
            }
        }

        let seen = &mut self.seen;
        let accounted = bills.iter().map(|bill| bill.accounted).fold(finished, usize::max);
        if self.host.providers().into_iter().any(|provider| trace.opening_landed(provider).is_some_and(|k| k > accounted)) {
            seen.opening_waited = 1;
        }
        if bills.iter().any(|bill| bill.waited_on_grid) {
            seen.intensity_waited = 1;
        }
        if bills.iter().any(|bill| bill.active.len() > bill.claimants.len() + 1) {
            seen.shadowed = 1;
        }
        if bills.iter().any(|bill| bill.weighed && bill.shares.iter().any(|&(_, share)| (share - 1.0 / bill.claimants.len() as f64).abs() > 1e-9)) {
            seen.weighed = 1;
        }
        if bills.iter().any(|bill| bill.waited_for_work) {
            seen.waited_for_work = 1;
        }
        for read in &trace.reads {
            let Some(landed) = read.landed.filter(|landed| !landed.timed_out) else { continue };
            let serves = self.host.serves(read.provider);
            if read.reached(&serves, trace.handled[landed.input].latest_cut).is_some_and(|reached| reached > read.covers) {
                seen.reached = 1;
            }
        }
        // A `Never` provider answering its sources over several reads.
        for provider in self.host.providers().into_iter().filter(|&provider| self.host.cooldown(provider).is_none()) {
            let serves = self.host.serves(provider);
            let mut answered = BTreeSet::new();
            for read in trace.reads_of(provider) {
                let own: BTreeSet<SourceId> = read.samples().into_iter().map(|(source, ..)| source).collect();
                let before = serves.iter().all(|source| answered.contains(source));
                answered.extend(own.iter().copied());
                if !before && serves.iter().all(|source| answered.contains(source)) && own.len() < serves.len() {
                    seen.cumulative = 1;
                }
            }
        }
    }
}

struct TrackerStateTest;

impl StateMachineTest for TrackerStateTest {
    type SystemUnderTest = Driven;
    type Reference = Model;

    fn init_test(reference: &Reference) -> Driven {
        let host = reference.host.clone();
        let base = Instant::now();
        let mut driven = Driven {
            state: host.open(base),
            base,
            now: 0,
            trace: Trace::new(&host),
            host,
            next_query: 0,
            finished: false,
            ended_now: None,
            skipped: 0,
            open: Vec::new(),
            seen: Seen::default(),
            weigh_next: None,
        };
        // Every provider is read at once (AC/MEAS-4).
        let k = driven.begin(Input::Open, 0);
        driven.after(k, Expect::default());
        for provider in driven.host.providers() {
            assert!(driven.trace.out(provider).is_some(), "AC/MEAS-4: {provider:?} not read at the opening");
        }
        // An opening read back at once brings the probe's answer (AC/MEAS-37);
        // one left out is returned by a later step, or times out.
        let openings: Vec<(ProviderId, Opening)> = (driven.host.powers.iter().enumerate())
            .map(|(index, power)| (Host::provider(index), power.opening))
            .chain(driven.host.grid.as_ref().map(|grid| (GRID, grid.opening)))
            .collect();
        for (provider, opening) in openings {
            if opening.at_once {
                let back = Back {
                    which: 0,
                    outcome: Outcome::Samples(opening.answered),
                    lag: 0,
                    value: opening.value,
                    shift: 0,
                    past_deadline: None,
                };
                let index = driven.trace.reads.iter().position(|read| read.provider == provider).expect("read");
                driven.return_one(index, back);
            }
        }
        driven
    }

    fn apply(mut driven: Driven, reference: &Reference, step: Step) -> Driven {
        match step {
            Step::Start { parent, only, offset, weigh } => {
                // The reference already applied the step: the new span is the
                // last opened, unless it was refused after the finish.
                let id = reference.next_id - 1;
                let parent = parent.and_then(|p| driven.open.get(p)).map(|&p| SpanId::new(p));
                let sources = match only {
                    Some(index) => SourceSelection::Sources(vec![driven.host.sources()[index]]),
                    None => SourceSelection::All,
                };
                let stamp = driven.now * 1_000 + offset;
                driven.weigh_next = weigh.map(|kind| KINDS[kind]);
                let command = TrackerCommand::Start {
                    id: SpanId::new(id),
                    name: format!("span {id}"),
                    parent,
                    sources,
                    weigh: driven.weigh_next.map(str::to_owned),
                    at: at_us(stamp),
                };
                driven.command(command, stamp);
            }
            Step::Stop(index, offset, work) | Step::Mark(index, offset, work) => {
                let span = SpanId::new(driven.open[index]);
                let stamp = driven.now * 1_000 + offset;
                let work = drawn_work(work);
                let command = if matches!(step, Step::Stop(..)) {
                    TrackerCommand::Stop { id: span, work, at: at_us(stamp) }
                } else {
                    TrackerCommand::Mark { id: span, work, at: at_us(stamp) }
                };
                driven.command(command, stamp);
            }
            Step::Advance(ms) => {
                let to = driven.now + ms;
                driven.advance_to(to);
            }
            Step::Return(back) => driven.return_read(back),
            Step::Query { span, cut, delta } => {
                let span = span.and_then(|index| driven.open.get(index)).map(|&id| SpanId::new(id));
                let cuts = &driven.trace.cut_values;
                let at = (cuts[cuts.len() - 1 - cut % cuts.len()] as i64 + delta).max(0) as u64;
                driven.query(span, at);
            }
            Step::Finish(offset) => {
                let stamp = driven.now * 1_000 + offset;
                driven.finish(stamp);
            }
        }
        driven.open = reference.open.clone();
        driven
    }

    fn check_invariants(driven: &Driven, _reference: &Reference) {
        if let Some((_, report)) = &driven.trace.ended {
            let claimed = report.claimed.energy.get();
            let unclaimed = report.unclaimed.energy.get();
            let total = report.total.energy.get();
            assert!((claimed + unclaimed - total).abs() <= 1e-6 * total.max(1.0), "AC/PROF-52");
        }
    }

    /// Finish, then either let every read come back or let every read hang,
    /// and check the session ends (AC/TST-17), within what its final cut's
    /// reads can take when they hang (AC/ENG-27), with every span settled
    /// once (AC/TST-16) and every query answered; then check every report
    /// against the finished trace.
    fn teardown(mut driven: Driven, _reference: Reference) {
        if !driven.finished {
            let stamp = driven.now * 1_000;
            driven.finish(stamp);
        }
        // Every read hanging from here, the finish's cut is covered within
        // what its reads can take from now, however long ago it was placed.
        let hang_from = driven.now;
        let mut steps = 0;
        while driven.trace.ended.is_none() {
            steps += 1;
            assert!(steps < 1_000, "AC/TST-17: the session never ended");
            let reads = driven.trace.reads_out();
            if driven.host.hang || reads.is_empty() {
                let next = driven.state.poll_timeout().expect("AC/ENG-27: the session waits on nothing and never ends");
                let ms = driven.millis(next);
                driven.advance_to(ms.max(driven.now));
            } else {
                let back = Back {
                    which: 0,
                    outcome: Outcome::Samples(Answered::Every),
                    lag: 0,
                    value: (steps as f64 * 0.618).fract(),
                    shift: 0,
                    past_deadline: None,
                };
                driven.return_one(reads[0], back);
            }
        }
        if driven.host.hang {
            let slowest = (driven.host.providers().into_iter())
                .map(|provider| driven.host.cooldown(provider).unwrap_or(0).max(TIMEOUT_MS) + TIMEOUT_MS)
                .max();
            let ended_now = driven.ended_now.expect("ended");
            assert!(
                ended_now <= hang_from + slowest.unwrap_or(0),
                "AC/ENG-27, AC/MEAS-54: finished, every read hanging from {hang_from} ms, ended at {ended_now} ms"
            );
            if driven.trace.reads.iter().any(|read| read.hung().is_some_and(|(_, back)| back == usize::MAX)) {
                driven.seen.hung = 1;
            }
        }
        let unsettled: Vec<SpanId> = (driven.trace.spans.iter())
            .filter(|&(&span, record)| span != SpanId::ROOT && record.settled.is_none())
            .map(|(&span, _)| span)
            .collect();
        assert!(unsettled.is_empty(), "AC/TST-16: every span started settles once; {unsettled:?} did not");
        assert!(
            driven.trace.queries.iter().all(|asked| asked.answered.is_some()),
            "AC/PROF-35: queries left unanswered at the end"
        );
        driven.check_trace();
        let mut seen = std::mem::take(&mut driven.seen);
        seen.settled = usize::from(driven.trace.spans.values().any(|record| record.settled.is_some()));
        see(|total| total.add(&seen));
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

// ── comparison runs ──────────────────────────────────────────────────────

/// A step of a session run twice, with a difference the spec says changes
/// nothing (AC/TST-22).
#[derive(Debug, Clone)]
enum Twin {
    /// Start a span under the latest open one, or the root, on the
    /// `only`-th power source, or every one, weighing tokens if `weigh`.
    Start { nested: bool, only: Option<usize>, offset: u64, weigh: bool },
    /// Stop or mark the `index`-th open span, with this many tokens.
    Stop(usize, u32),
    Mark(usize, u32),
    /// Start a span weighing tokens, then mark it at its start: the first run
    /// with `amount` tokens, the second with none (AC/PROF-60).
    AtStart { nested: bool, amount: u32 },
    /// Mark the `index`-th open span with `amount` tokens: the first run in
    /// one mark, the second in two at the same instant, `part` and the rest
    /// (AC/PROF-57).
    Split { index: usize, amount: u32, part: u32 },
    Advance(u64),
    /// The `which`-th read out returns now, in time; the second run hands it
    /// in `lag` ms later (AC/MEAS-98).
    Lagged { which: usize, outcome: Outcome, value: f64, lag: u64 },
    /// The `which`-th read out returns `extra` ms past its deadline; the
    /// first run hands it in before the deadline is handled, the second
    /// after (AC/MEAS-98).
    Late { which: usize, outcome: Outcome, value: f64, extra: u64 },
    /// Two reads of different providers return now with samples; the runs
    /// hand them in in opposite orders (AC/MEAS-91, AC/TST-25).
    Swapped { first: usize, second: usize, value: f64 },
}

fn twin_steps() -> impl Strategy<Value = Vec<Twin>> {
    let outcome = || {
        prop_oneof![
            8 => answered().prop_map(Outcome::Samples),
            1 => Just(Outcome::Unchanged),
            1 => Just(Outcome::Failed),
            1 => Just(Outcome::Panicked),
        ]
    };
    let step = prop_oneof![
        3 => (any::<bool>(), prop::option::of(0..8usize), prop_oneof![Just(0u64), 1..1_000u64], prop::bool::weighted(0.7))
            .prop_map(|(nested, only, offset, weigh)| Twin::Start { nested, only, offset, weigh }),
        2 => (0..8usize, 0..1_000u32).prop_map(|(index, amount)| Twin::Stop(index, amount)),
        2 => (0..8usize, 0..1_000u32).prop_map(|(index, amount)| Twin::Mark(index, amount)),
        1 => (any::<bool>(), 1..1_000u32).prop_map(|(nested, amount)| Twin::AtStart { nested, amount }),
        1 => (0..8usize, 1..1_000u32, 0..1_000u32)
            .prop_map(|(index, amount, part)| Twin::Split { index, amount, part: part % amount }),
        3 => prop_oneof![1..50u64, 50..1_500u64, Just(TIMEOUT_MS + 1)].prop_map(Twin::Advance),
        3 => (0..4usize, outcome(), 0.0..1.0f64, 1..3_000u64)
            .prop_map(|(which, outcome, value, lag)| Twin::Lagged { which, outcome, value, lag }),
        3 => (0..4usize, outcome(), 0.0..1.0f64, 1..500u64)
            .prop_map(|(which, outcome, value, extra)| Twin::Late { which, outcome, value, extra }),
        2 => (0..4usize, 0..4usize, 0.0..1.0f64).prop_map(|(first, second, value)| Twin::Swapped { first, second, value }),
    ];
    prop::collection::vec(step, 1..40)
}

/// One of the two runs: the tracker state, and what it announced.
struct Lone {
    state: TrackerState,
    base: Instant,
    sources: Vec<SourceId>,
    now: u64,
    /// Reads out, oldest first: whose, since when in ms, and whether timed
    /// out already.
    out: Vec<(ProviderId, u64, bool)>,
    /// Open spans as the caller knows them: a stop forgets only the span.
    open: Vec<SpanId>,
    next_id: usize,
    settled: BTreeMap<SpanId, SpanReport>,
    ended: Option<SessionReport>,
}

impl Lone {
    fn new(host: &Host, base: Instant) -> Self {
        let state = host.open(base);
        let mut lone = Self {
            state,
            base,
            sources: host.sources(),
            now: 0,
            out: Vec::new(),
            open: Vec::new(),
            next_id: 1,
            settled: BTreeMap::new(),
            ended: None,
        };
        lone.drain(0, false);
        lone
    }

    fn instant(&self, ms: u64) -> Instant {
        self.base + Duration::from_millis(ms)
    }

    fn poll(&self) -> Option<u64> {
        self.state.poll_timeout().map(|at| at.saturating_duration_since(self.base).as_millis() as u64)
    }

    /// Take what the input handled at `now` announced; whether it started a
    /// read.
    fn drain(&mut self, now: u64, deadline: bool) -> bool {
        let mut started = false;
        while let Some(effect) = self.state.poll_effect() {
            match effect {
                TrackerEffect::StartRead(provider) => {
                    self.out.push((provider, now, false));
                    started = true;
                }
                TrackerEffect::ReadLanded { outcomes } if deadline => {
                    let provider = outcomes.keys().next().expect("a source").provider();
                    if let Some(read) = self.out.iter_mut().find(|read| read.0 == provider) {
                        read.2 = true;
                    }
                }
                TrackerEffect::SpanSettled(report) => {
                    self.settled.insert(report.span_id, report);
                }
                TrackerEffect::SessionEnded(report) => self.ended = Some(report),
                _ => {}
            }
        }
        self.out.sort_by_key(|&(provider, started, _)| (started, provider));
        started
    }

    /// Handle the deadline at `ms`; whether it started a read.
    fn timeout(&mut self, ms: u64) -> bool {
        self.state.handle_timeout(self.instant(ms));
        self.now = self.now.max(ms);
        self.drain(ms, true)
    }

    fn advance_to(&mut self, ms: u64) {
        let mut handled = 0;
        while let Some(deadline) = self.poll().filter(|&deadline| deadline <= ms) {
            handled += 1;
            assert!(handled < 10_000, "AC/MEAS-54: deadlines keep coming at {deadline} ms");
            self.timeout(deadline);
        }
        self.now = self.now.max(ms);
    }

    /// Hand in `provider`'s read, returned at `returned` ms, at `now` ms;
    /// whether a read started.
    fn hand_in(&mut self, provider: ProviderId, returned: u64, now: u64, outcome: ReadOutcome) -> bool {
        self.out.retain(|read| read.0 != provider);
        let result = ReadResult { provider, returned_at: self.instant(returned), outcome };
        self.state.handle_read(result, self.instant(now));
        self.now = self.now.max(now);
        self.drain(now, false)
    }

    fn command(&mut self, command: TrackerCommand) {
        self.state.handle_command(command, self.instant(self.now));
        self.drain(self.now, false);
    }

    /// Finish, and let every read come back at once with samples until the
    /// session ends.
    fn wind_up(&mut self, host: &Host) {
        self.state.handle_finish(at(self.now), self.instant(self.now));
        self.drain(self.now, false);
        let mut steps = 0;
        while self.ended.is_none() {
            steps += 1;
            assert!(steps < 1_000, "AC/TST-17: the session never ended");
            match self.out.iter().find(|read| !read.2) {
                Some(&(provider, ..)) => {
                    let value = (steps as f64 * 0.618).fract();
                    let (outcome, _) = respond(host, provider, Outcome::Samples(Answered::Every), value, 0, self.now);
                    self.hand_in(provider, self.now, self.now, outcome);
                    self.advance_to(self.now);
                }
                None => {
                    let next = self.poll().expect("AC/ENG-27: the session waits on nothing and never ends");
                    self.advance_to(next.max(self.now));
                }
            }
        }
    }
}

/// Which differences a comparison run made.
#[derive(Default, Debug)]
struct Perturbed {
    cases: usize,
    /// A read back in time handled past its deadline in one run.
    lagged_past_deadline: usize,
    /// A read back past its deadline handed in before it in one run, after
    /// it in the other.
    late_before_deadline: usize,
    /// Two landings handed in in both orders.
    swapped: usize,
    /// Work at a span's start in one run, none in the other.
    work_at_start: usize,
    /// One mark in one run, two at the same instant in the other.
    split: usize,
}

/// Run `steps` on `host` twice, each run with its side of every difference,
/// and require the same reports from both.
fn run_twice(host: &Host, steps: &[Twin]) -> Perturbed {
    let base = Instant::now();
    let (mut a, mut b) = (Lone::new(host, base), Lone::new(host, base));
    let mut seen = Perturbed { cases: 1, ..Perturbed::default() };
    for step in steps {
        match *step {
            Twin::Start { nested, only, offset, weigh } => {
                for lone in [&mut a, &mut b] {
                    let id = SpanId::new(lone.next_id);
                    lone.next_id += 1;
                    let parent = if nested { lone.open.last().copied() } else { None };
                    let sources = only.map_or(SourceSelection::All, |index| {
                        SourceSelection::Sources(vec![lone.sources[index % lone.sources.len()]])
                    });
                    lone.open.push(id);
                    let at = at_us(lone.now * 1_000 + offset);
                    let weigh = weigh.then(|| KINDS[0].to_owned());
                    lone.command(TrackerCommand::Start { id, name: format!("{id:?}"), parent, sources, weigh, at });
                }
            }
            Twin::Stop(index, amount) | Twin::Mark(index, amount) => {
                for lone in [&mut a, &mut b] {
                    if lone.open.is_empty() {
                        continue;
                    }
                    let id = lone.open[index % lone.open.len()];
                    let at = at(lone.now);
                    let work = Work::of(KINDS[0], amount as f64);
                    let command = if matches!(step, Twin::Stop(..)) {
                        lone.open.retain(|&open| open != id);
                        TrackerCommand::Stop { id, work, at }
                    } else {
                        TrackerCommand::Mark { id, work, at }
                    };
                    lone.command(command);
                }
            }
            Twin::AtStart { nested, amount } => {
                for (lone, amount) in [(&mut a, amount as f64), (&mut b, 0.0)] {
                    let id = SpanId::new(lone.next_id);
                    lone.next_id += 1;
                    let parent = if nested { lone.open.last().copied() } else { None };
                    lone.open.push(id);
                    let at = at(lone.now);
                    let weigh = Some(KINDS[0].to_owned());
                    lone.command(TrackerCommand::Start { id, name: format!("{id:?}"), parent, sources: SourceSelection::All, weigh, at });
                    // Stamped at the epoch: moved up to the latest cut, the start (AC/PROF-6).
                    lone.command(TrackerCommand::Mark { id, work: Work::of(KINDS[0], amount), at: at_us(0) });
                }
                seen.work_at_start = 1;
            }
            Twin::Split { index, amount, part } => {
                if a.open.is_empty() {
                    continue;
                }
                for (lone, parts) in [(&mut a, vec![amount]), (&mut b, vec![part, amount - part])] {
                    let id = lone.open[index % lone.open.len()];
                    for part in parts {
                        lone.command(TrackerCommand::Mark { id, work: Work::of(KINDS[0], part as f64), at: at(lone.now) });
                    }
                }
                seen.split = 1;
            }
            Twin::Advance(ms) => {
                let to = a.now + ms;
                a.advance_to(to);
                b.advance_to(to);
            }
            Twin::Lagged { which, outcome, value, lag } => {
                let Some(&(provider, started, timed_out)) = a.out.get(which % a.out.len().max(1)) else { continue };
                let now = a.now;
                let reply = || respond(host, provider, outcome, value, 0, now).0;
                let started_any = a.hand_in(provider, now, now, reply());
                // Handled late, with nothing else due meanwhile: whatever the
                // first run started, the second would start later.
                let lag = match a.poll() {
                    _ if timed_out || started_any => 0,
                    Some(next) => lag.min(next.saturating_sub(now + 1)),
                    None => lag,
                };
                b.hand_in(provider, now, now + lag, reply());
                if !timed_out && now + lag > started + TIMEOUT_MS {
                    seen.lagged_past_deadline = 1;
                }
                a.advance_to(now + lag);
                b.advance_to(now + lag);
            }
            Twin::Late { which, outcome, value, extra } => {
                let Some(&(provider, started, timed_out)) = a.out.get(which % a.out.len().max(1)) else { continue };
                let reply = |returned: u64| respond(host, provider, outcome, value, 0, returned).0;
                if timed_out {
                    let now = a.now;
                    for lone in [&mut a, &mut b] {
                        lone.hand_in(provider, now, now, reply(now));
                        lone.advance_to(now);
                    }
                    continue;
                }
                let deadline = started + TIMEOUT_MS;
                a.advance_to(deadline - 1);
                b.advance_to(deadline - 1);
                // The second run handles the deadline first ...
                let started_any = b.timeout(deadline);
                let returned = b.poll().map_or(deadline + extra, |next| (deadline + extra).min(next.saturating_sub(1)));
                if started_any || returned <= deadline {
                    // ... and something else was due then: so does the first.
                    a.timeout(deadline);
                    let returned = deadline + extra;
                    for lone in [&mut a, &mut b] {
                        lone.advance_to(returned);
                        lone.hand_in(provider, returned, returned, reply(returned));
                        lone.advance_to(returned);
                    }
                } else {
                    // ... the first is handed the read before it.
                    seen.late_before_deadline = 1;
                    for lone in [&mut a, &mut b] {
                        lone.hand_in(provider, returned, returned, reply(returned));
                        lone.advance_to(returned);
                    }
                }
            }
            Twin::Swapped { first, second, value } => {
                if host.grid.is_some() {
                    continue;
                }
                let ready: Vec<ProviderId> = a.out.iter().filter(|read| !read.2).map(|read| read.0).collect();
                if ready.len() < 2 {
                    continue;
                }
                let p = ready[first % ready.len()];
                let q = ready[(first + 1 + second % (ready.len() - 1)) % ready.len()];
                let now = a.now;
                let reply = |provider| respond(host, provider, Outcome::Samples(Answered::Every), value, 0, now).0;
                for (lone, order) in [(&mut a, [p, q]), (&mut b, [q, p])] {
                    for provider in order {
                        lone.hand_in(provider, now, now, reply(provider));
                    }
                    lone.advance_to(now);
                }
                seen.swapped = 1;
            }
        }
    }
    a.wind_up(host);
    b.wind_up(host);

    let spans = |lone: &Lone| lone.settled.keys().copied().collect::<Vec<_>>();
    assert_eq!(spans(&a), spans(&b), "AC/MEAS-91, AC/MEAS-98: the same spans settle both times");
    for (span, first) in &a.settled {
        let second = &b.settled[span];
        let what = format!("{span:?}");
        same_per_source(&first.per_source, &second.per_source, &what);
        same_usage(&first.total, &second.total, &format!("{what} in total"));
        same_usage(&first.exclusive, &second.exclusive, &format!("{what} itself"));
        assert_eq!(first.duration, second.duration, "{what}'s duration");
        assert_eq!(first.samples, second.samples, "AC/MEAS-91, AC/MEAS-98: the samples {what} had");
    }
    let (first, second) = (a.ended.as_ref().expect("ended"), b.ended.as_ref().expect("ended"));
    same_per_source(&first.per_source, &second.per_source, "the session");
    same_usage(&first.total, &second.total, "the session in total");
    same_usage(&first.claimed, &second.claimed, "the spans");
    same_usage(&first.unclaimed, &second.unclaimed, "the root");
    assert_eq!(first.duration, second.duration, "the session's duration");
    assert_eq!(first.samples, second.samples, "AC/MEAS-91, AC/MEAS-98: the samples the session had");
    seen
}

fn same_usage(first: &Usage, second: &Usage, what: &str) {
    let grams = |usage: &Usage| usage.emissions.map(|grams| grams.get());
    assert!(
        close(first.energy.get(), second.energy.get())
            && match (grams(first), grams(second)) {
                (Some(first), Some(second)) => close(first, second),
                (None, None) => true,
                _ => false,
            },
        "AC/MEAS-91, AC/MEAS-98, AC/TST-25: {what} used {first:?} in one run and {second:?} in the other"
    );
}

fn same_per_source(first: &HashMap<SourceId, Usage>, second: &HashMap<SourceId, Usage>, what: &str) {
    let keys = |map: &HashMap<SourceId, Usage>| map.keys().copied().collect::<BTreeSet<_>>();
    assert_eq!(keys(first), keys(second), "the sources {what} reports");
    for (source, usage) in first {
        same_usage(usage, &second[source], &format!("{what} on {source:?}"));
    }
}

proptest! {
    #![proptest_config(config())]

    /// AC/MEAS-98, AC/MEAS-91, AC/TST-25: the order a late read and its
    /// deadline are handled in, a delay in handling a read back in time, and
    /// the order two providers' landings are handed in change no report.
    #[test]
    fn handling_order_and_lag_change_no_report((host, steps) in (host(), twin_steps())) {
        run_twice(&host, &steps);
    }
}

/// AC/TST-33: the comparison runs make each difference often enough.
#[test]
fn the_comparison_runs_make_every_difference() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let mut total = Perturbed::default();
    for _ in 0..300 {
        let (host, steps) = (host(), twin_steps()).new_tree(&mut runner).expect("generates").current();
        let seen = run_twice(&host, &steps);
        total.cases += seen.cases;
        total.lagged_past_deadline += seen.lagged_past_deadline;
        total.late_before_deadline += seen.late_before_deadline;
        total.swapped += seen.swapped;
        total.work_at_start += seen.work_at_start;
        total.split += seen.split;
    }
    let share = |count: usize| count as f64 / total.cases as f64;
    assert!(share(total.lagged_past_deadline) > 0.1, "reads back in time handled past their deadline: {total:?}");
    assert!(share(total.late_before_deadline) > 0.2, "late reads handed in before their deadline: {total:?}");
    assert!(share(total.swapped) > 0.1, "landings handed in in both orders: {total:?}");
    assert!(share(total.work_at_start) > 0.2, "work at a span's start in one run only: {total:?}");
    assert!(share(total.split) > 0.2, "a mark split in two at one instant: {total:?}");
}

// ── coverage of the generated cases ──────────────────────────────────────

/// What the generated cases exercised: per case 0 or 1, counted across a run.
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
    /// Everything was accounted while an opening read was out.
    opening_waited: usize,
    /// A `Never` provider was exhausted by a read that did not answer every
    /// source itself.
    cumulative: usize,
    /// A read returned past its deadline before the deadline was handled.
    past_deadline: usize,
    /// The session ended with an abandoned read still hanging.
    hung: usize,
    /// A query waited for segments.
    query_waited: usize,
    /// ... one of them ending at the query's time.
    query_on_end: usize,
    /// A cut past the grid's held value waited for its next read.
    intensity_waited: usize,
    /// Samples stamped past a read's cut reached further.
    reached: usize,
    /// A command on a span closed by its ancestor's stop was refused.
    refused_descendant: usize,
    /// A segment had an active span that did not claim it.
    shadowed: usize,
    /// A stop cut a source only a closing descendant selected.
    descendant_sources: usize,
    /// A query a segment cut after it may have answered early: the known
    /// defect, not checked.
    query_cut_after: usize,
    /// A segment shared by work was split other than evenly.
    weighed: usize,
    /// ... and was accounted after its providers covered it, for its work.
    waited_for_work: usize,
    /// Work of a span's kind was placed at its start and ignored.
    work_at_start: usize,
    /// Spans weighing different kinds claimed one segment.
    mixed_work: usize,
    /// Work of a span's kind was placed at the instant of its latest mark.
    same_instant: usize,
    /// A usage so far left out a segment waiting for work.
    work_pending: usize,
}

impl Seen {
    fn add(&mut self, other: &Seen) {
        self.settled += other.settled;
        self.timed_out += other.timed_out;
        self.panicked += other.panicked;
        self.shared += other.shared;
        self.nested += other.nested;
        self.late_but_in_time += other.late_but_in_time;
        self.late_return += other.late_return;
        self.late_panic += other.late_panic;
        self.joined += other.joined;
        self.moved_up += other.moved_up;
        self.opening_waited += other.opening_waited;
        self.cumulative += other.cumulative;
        self.past_deadline += other.past_deadline;
        self.hung += other.hung;
        self.query_waited += other.query_waited;
        self.query_on_end += other.query_on_end;
        self.intensity_waited += other.intensity_waited;
        self.reached += other.reached;
        self.refused_descendant += other.refused_descendant;
        self.shadowed += other.shadowed;
        self.descendant_sources += other.descendant_sources;
        self.query_cut_after += other.query_cut_after;
        self.weighed += other.weighed;
        self.waited_for_work += other.waited_for_work;
        self.work_at_start += other.work_at_start;
        self.mixed_work += other.mixed_work;
        self.same_instant += other.same_instant;
        self.work_pending += other.work_pending;
    }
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
        assert!(share(seen.opening_waited) > 0.01, "sessions accounted before an opening read landed: {seen:?}");
        assert!(share(seen.cumulative) > 0.01, "never-providers answering their sources over several reads: {seen:?}");
        assert!(share(seen.past_deadline) > 0.05, "reads returned past their deadline before it was handled: {seen:?}");
        assert!(share(seen.hung) > 0.05, "sessions ending with a read hanging: {seen:?}");
        assert!(share(seen.query_waited) > 0.1, "queries waiting for segments: {seen:?}");
        assert!(share(seen.query_on_end) > 0.05, "queries at a segment's end: {seen:?}");
        assert!(share(seen.intensity_waited) > 0.1, "cuts waiting for the grid: {seen:?}");
        assert!(share(seen.reached) > 0.1, "samples reaching past a read's cut: {seen:?}");
        assert!(share(seen.refused_descendant) > 0.03, "commands on spans an ancestor closed: {seen:?}");
        assert!(share(seen.shadowed) > 0.15, "parents active under a claiming child: {seen:?}");
        assert!(share(seen.descendant_sources) > 0.01, "stops cutting a descendant's sources: {seen:?}");
        assert!(share(seen.weighed) > 0.05, "segments shared by work: {seen:?}");
        assert!(share(seen.waited_for_work) > 0.06, "segments waiting for work: {seen:?}");
        assert!(share(seen.work_at_start) > 0.06, "work at a span's start: {seen:?}");
        assert!(share(seen.mixed_work) > 0.05, "mixed kinds on a segment: {seen:?}");
        assert!(share(seen.same_instant) > 0.02, "work at the instant of a span's latest mark: {seen:?}");
        assert!(share(seen.work_pending) > 0.02, "a usage so far leaving out a segment waiting for work: {seen:?}");
    });
}

/// AC/PROF-34, AC/PROF-35, AC/TST-37: found by the model suite. A query
/// waits for every segment that ended by its time, whenever it was cut: a
/// cut placed after it, moved up to its time and covered at once, does not
/// answer it while an earlier segment still waits.
#[test]
fn a_cut_placed_after_a_query_never_hastens_it() {
    let power = |cooldown_ms| PowerProvider {
        cooldown_ms,
        domain: PowerDomain::Gpu,
        two: false,
        opening: Opening { at_once: true, value: 0.5, answered: Answered::Every },
    };
    // P is read once a second; Q, `Never`, is gone once it answers.
    let host = Host { powers: vec![power(Some(1_000)), power(None)], grid: None, pue: 1.0, hang: false };
    let (p, q) = (Host::provider(0), Host::provider(1));
    let base = Instant::now();
    let mut state = host.open(base);
    for provider in [p, q] {
        let (outcome, _) = respond(&host, provider, Outcome::Samples(Answered::Every), 0.5, 0, 0);
        state.handle_read(ReadResult { provider, returned_at: base, outcome }, base);
    }
    let start = |id: usize, source: SourceId| TrackerCommand::Start {
        id: SpanId::new(id),
        name: format!("span {id}"),
        parent: None,
        sources: SourceSelection::Sources(vec![source]),
        weigh: None,
        at: at(1),
    };
    // P's segment up to 1 ms waits for P's next read, at 1 s.
    state.handle_command(start(1, host.serves(p)[0]), base);
    state.handle_query(QueryId(0), Query::SessionStats { at: at(1) });
    // A cut on Q's source after the query, at its time, is covered at once.
    state.handle_command(start(2, host.serves(q)[0]), base);
    let answered = std::iter::from_fn(|| state.poll_effect())
        .any(|effect| matches!(effect, TrackerEffect::QueryAnswered { .. }));
    assert!(!answered, "AC/PROF-35: answered before P's segment up to 1 ms was accounted");
}
