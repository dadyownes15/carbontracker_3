//! The model suite: generated sessions through the tracker state, one input
//! at a time, with time as input (AC/TST-31).
//!
//! The world is not constant: each read brings a drawn value, a power sample
//! stamped when its read returned or ahead of it, a grid sample when it
//! returned or behind it. What each span is billed is integrated from the
//! samples the driver returned, on those that had landed when 08's rules say
//! its segment is accounted (AC/TST-15, AC/PROF-31). When that is, and when
//! each provider is read, follows the coverage and cooldown rules of 08
//! (AC/MEAS-14, AC/MEAS-49, AC/MEAS-99 to AC/MEAS-101), kept in the
//! reference's own types; who is billed follows 09's span tree.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::*;
use crate::domain::{
    Cooldown, Failure, Fidelity, GridLocation, IntensityUnit, Observation, PowerDomain, PowerScope,
    PowerUsageEffectiveness, ProviderError, ProviderId, Sample, SampleKind, SessionReport, SourceCatalog,
    SourceDescription, SourceId, SourceSelection, SpanId, SpanReport, Timestamp, TrackerCommand, Usage, Work,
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
#[derive(Debug, Clone)]
enum Step {
    /// Start the next span under the `parent`-th open span, or the root, on
    /// the `only`-th power source, or every one.
    Start { parent: Option<usize>, only: Option<usize>, offset: u64 },
    Stop(usize, u64),
    Mark(usize, u64),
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
        let start = (prop::option::of(0..open.max(1)), prop::option::of(0..sources), offset())
            .prop_map(move |(parent, only, offset)| Step::Start { parent: parent.filter(|_| open > 0), only, offset });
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
                3 => (0..open, offset()).prop_map(|(index, offset)| Step::Stop(index, offset)),
                3 => (0..open, offset()).prop_map(|(index, offset)| Step::Mark(index, offset)),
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
            Step::Stop(index, _) | Step::Mark(index, _) => *index < state.open.len(),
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
            Step::Stop(index, _) => {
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

// ── the reference ────────────────────────────────────────────────────────

/// A read out, as the reference sees it.
#[derive(Debug, Clone, Copy)]
struct Out {
    /// When it started, in ms.
    started: u64,
    /// The latest cut when it started, in µs: the cuts it covers.
    covers: u64,
    /// Past its timeout: it landed timed out, and may still come back.
    abandoned: bool,
}

/// One provider by 08's rules: how far its reads reach, and when the next
/// may start. Times in ms, cuts in µs.
#[derive(Debug, Clone)]
struct Feed {
    intensity: bool,
    /// `None`: read until it has answered every source (AC/MEAS-58).
    cooldown: Option<u64>,
    watchdog: u64,
    serves: Vec<SourceId>,
    last_start: Option<u64>,
    out: Option<Out>,
    /// Every cut up to here has been read past (AC/MEAS-99).
    watermark: Option<u64>,
    /// The latest cut it does not cover, if a cut asked for a read.
    wanted: Option<u64>,
    exhausted: bool,
    /// The sources it answered with samples, over every read (AC/MEAS-15).
    answered: BTreeSet<SourceId>,
    /// Its opening read landed (AC/MEAS-4).
    landed: bool,
}

impl Feed {
    fn new(intensity: bool, cooldown: Option<u64>, serves: Vec<SourceId>) -> Self {
        Self {
            intensity,
            cooldown,
            watchdog: watchdog(cooldown),
            serves,
            last_start: None,
            out: None,
            watermark: None,
            wanted: None,
            exhausted: false,
            answered: BTreeSet::new(),
            landed: false,
        }
    }

    /// How far it reaches: a power provider to its watermark (AC/MEAS-100),
    /// an intensity one cooldown past it (AC/MEAS-101), an exhausted one
    /// everywhere (AC/MEAS-15, AC/MEAS-57).
    fn reach(&self) -> Option<u64> {
        if self.exhausted {
            return Some(u64::MAX);
        }
        let watermark = self.watermark?;
        Some(if self.intensity { watermark + self.cooldown.unwrap_or(0) * 1_000 } else { watermark })
    }

    fn covers(&self, at: u64) -> bool {
        self.reach().is_some_and(|reach| reach >= at)
    }

    fn raise(&mut self, to: u64) {
        self.watermark = Some(self.watermark.map_or(to, |watermark| watermark.max(to)));
        if self.wanted.is_some_and(|wanted| self.covers(wanted)) {
            self.wanted = None;
        }
    }

    /// A cut at `at` needs it: covered already, covered at once on held
    /// values while its read is abandoned (AC/MEAS-56), or one more read
    /// wanted, shared by every cut until it starts (AC/MEAS-14).
    fn want(&mut self, at: u64) {
        if self.covers(at) {
            return;
        }
        if self.out.is_some_and(|out| out.abandoned) {
            return self.raise(at);
        }
        self.wanted = Some(self.wanted.map_or(at, |wanted| wanted.max(at)));
    }

    /// The earliest the next read may start: one cooldown after the last
    /// started if a cut wants one (AC/MEAS-49), else at the watchdog.
    fn earliest_start(&self) -> Option<u64> {
        if self.exhausted || self.out.is_some() {
            return None;
        }
        let last = self.last_start?;
        let watchdog = last + self.watchdog;
        Some(if self.wanted.is_some() { (last + self.cooldown.unwrap_or(0)).min(watchdog) } else { watchdog })
    }

    fn due(&self, now: u64) -> bool {
        !self.exhausted
            && self.out.is_none()
            && (self.last_start.is_none() || self.earliest_start().is_some_and(|at| at <= now))
    }

    /// When the tracker must next be woken for it.
    fn deadline(&self) -> Option<u64> {
        match self.out {
            Some(out) if !out.abandoned => Some(out.started + TIMEOUT_MS),
            Some(_) => None,
            None => self.earliest_start(),
        }
    }
}

/// What a read came back with, per source it serves.
#[derive(Debug, Clone, Copy)]
enum Reply {
    /// One sample: stamped this many µs, at this value.
    Sample(u64, f64),
    Unchanged,
    LeftOut,
}

/// What the driver hands back for a read.
#[derive(Debug, Clone)]
enum Handed {
    Panicked,
    Failed,
    Replies(BTreeMap<SourceId, Reply>),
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

/// A span as the caller built the tree.
#[derive(Debug, Clone)]
struct Run {
    /// `None` only for the root.
    parent: Option<SpanId>,
    selection: SourceSelection,
    sources: Vec<SourceId>,
    opened: u64,
    closed: Option<u64>,
    /// Closed by an ancestor's stop, not its own.
    closed_by_ancestor: bool,
    settled: bool,
}

impl Run {
    fn selects(&self, source: SourceId) -> bool {
        match &self.selection {
            SourceSelection::Sources(named) => named.contains(&source),
            _ => true,
        }
    }
}

/// The stretch of one source between two cuts, and who ran on it.
#[derive(Debug, Clone)]
struct Seg {
    source: SourceId,
    from: u64,
    to: u64,
    active: Vec<SpanId>,
    claimants: Vec<SpanId>,
}

/// What a span has been billed so far.
#[derive(Debug, Clone, Default)]
struct Book {
    own: BTreeMap<SourceId, Use>,
    descendants: BTreeMap<SourceId, Use>,
    samples: BTreeMap<SourceId, usize>,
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

/// A query waiting for segments.
#[derive(Debug, Clone)]
struct Waiting {
    id: QueryId,
    span: SpanId,
    at: u64,
    remaining: usize,
}

/// What one input should make the tracker do.
#[derive(Debug, Default)]
struct Due {
    /// Where the command's cut is placed, if it was not refused.
    placed: Option<u64>,
    refused: bool,
    started: Vec<ProviderId>,
    landed: Vec<(ProviderId, BTreeMap<SourceId, Kind>)>,
    settled: Vec<(SpanId, Expected)>,
    /// `None`: refused.
    answered: Vec<(QueryId, Option<Expected>)>,
    ended: Option<Expected>,
}

/// The reference: the span tree and the cuts from the program, the samples
/// from the world, and when 08 says each provider is read and each segment
/// accounted. Every expected bill is integrated here from the samples the
/// driver returned, on those landed by then (AC/MEAS-81).
struct Oracle {
    /// Every power source, sorted.
    sources: Vec<SourceId>,
    grid: bool,
    pue: f64,
    feeds: BTreeMap<ProviderId, Feed>,
    runs: BTreeMap<SpanId, Run>,
    /// Open spans in opening order, the root first.
    open: Vec<SpanId>,
    /// Where each power source's segment in progress starts.
    since: BTreeMap<SourceId, u64>,
    latest_cut: u64,
    /// Every place a cut moved the latest cut to.
    cuts: Vec<u64>,
    /// Segments cut and not accounted, in the order cut.
    pending: Vec<Seg>,
    books: HashMap<SpanId, Book>,
    /// Every sample landed, per source, sorted by time then value.
    series: HashMap<SourceId, Vec<(u64, f64)>>,
    finishing: Option<u64>,
    ended: bool,
    queries: Vec<Waiting>,
    seen: Seen,
}

impl Oracle {
    fn new(host: &Host) -> Self {
        let sources = host.sources();
        let mut feeds = BTreeMap::new();
        for (index, power) in host.powers.iter().enumerate() {
            let provider = Host::provider(index);
            feeds.insert(provider, Feed::new(false, power.cooldown_ms, host.serves(provider)));
        }
        if let Some(grid) = &host.grid {
            feeds.insert(GRID, Feed::new(true, Some(grid.cooldown_ms), vec![grid_source()]));
        }
        let root = Run {
            parent: None,
            selection: SourceSelection::All,
            sources: sources.clone(),
            opened: 0,
            closed: None,
            closed_by_ancestor: false,
            settled: false,
        };
        let mut series: HashMap<SourceId, Vec<(u64, f64)>> =
            sources.iter().map(|&source| (source, Vec::new())).collect();
        if host.grid.is_some() {
            series.insert(grid_source(), Vec::new());
        }
        Self {
            since: sources.iter().map(|&source| (source, 0)).collect(),
            sources,
            grid: host.grid.is_some(),
            pue: host.pue,
            feeds,
            runs: BTreeMap::from([(SpanId::ROOT, root)]),
            open: vec![SpanId::ROOT],
            latest_cut: 0,
            cuts: vec![0],
            pending: Vec::new(),
            books: HashMap::new(),
            series,
            finishing: None,
            ended: false,
            queries: Vec::new(),
            seen: Seen::default(),
        }
    }

    /// Reads out, oldest first, the abandoned ones included.
    fn reads_out(&self) -> Vec<ProviderId> {
        let mut out: Vec<(u64, ProviderId)> =
            self.feeds.iter().filter_map(|(&provider, feed)| Some((feed.out?.started, provider))).collect();
        out.sort();
        out.into_iter().map(|(_, provider)| provider).collect()
    }

    /// When the tracker must next be woken; `None` once ended.
    fn next_deadline(&self) -> Option<u64> {
        if self.ended { None } else { self.feeds.values().filter_map(Feed::deadline).min() }
    }

    fn is_open(&self, span: SpanId) -> bool {
        span != SpanId::ROOT && self.runs.get(&span).is_some_and(|run| run.closed.is_none())
    }

    /// `span`'s ancestors, its parent first, the root last.
    fn ancestors(&self, span: SpanId) -> Vec<SpanId> {
        std::iter::successors(self.runs[&span].parent, |id| self.runs[id].parent).collect()
    }

    fn place(&mut self, at: u64) -> u64 {
        if at > self.latest_cut {
            self.latest_cut = at;
            self.cuts.push(at);
        }
        self.latest_cut
    }

    /// The opening: every provider read at once (AC/MEAS-4).
    fn open(&mut self) -> Due {
        let mut due = Due::default();
        self.start_due(0, &mut due);
        due
    }

    fn command(&mut self, command: &TrackerCommand, now: u64) -> Due {
        let mut due = Due::default();
        if self.finishing.is_some() {
            // AC/PROF-17
            due.refused = true;
            return due;
        }
        match command {
            TrackerCommand::Start { id, parent, sources: selection, at, .. } => {
                let parent = parent.unwrap_or(SpanId::ROOT);
                if parent != SpanId::ROOT && !self.is_open(parent) {
                    // AC/PROF-18
                    due.refused = true;
                } else {
                    // Joined to the latest cut if less than 1 ms after it (AC/PROF-53).
                    let stamp = micros(*at);
                    let at = if stamp >= self.latest_cut + 1_000 { self.place(stamp) } else { self.latest_cut };
                    let sources: Vec<SourceId> = self
                        .sources
                        .iter()
                        .copied()
                        .filter(|&source| match selection {
                            SourceSelection::Sources(named) => named.contains(&source),
                            _ => true,
                        })
                        .collect();
                    self.cut(&sources, at);
                    let run = Run {
                        parent: Some(parent),
                        selection: selection.clone(),
                        sources,
                        opened: at,
                        closed: None,
                        closed_by_ancestor: false,
                        settled: false,
                    };
                    self.runs.insert(*id, run);
                    self.open.push(*id);
                    due.placed = Some(at);
                }
            }
            TrackerCommand::Stop { id, at, .. } | TrackerCommand::Mark { id, at, .. } => {
                if !self.is_open(*id) {
                    if self.runs.get(id).is_some_and(|run| run.closed_by_ancestor) {
                        self.seen.refused_descendant = 1;
                    }
                    due.refused = true;
                } else {
                    let at = self.place(micros(*at));
                    let stop = matches!(command, TrackerCommand::Stop { .. });
                    // A stop closes the span and every open descendant (AC/PROF-10).
                    let closing: Vec<SpanId> = if stop {
                        self.open.iter().copied().filter(|&open| open == *id || self.ancestors(open).contains(id)).collect()
                    } else {
                        vec![*id]
                    };
                    let mut sources: Vec<SourceId> =
                        closing.iter().flat_map(|span| self.runs[span].sources.iter().copied()).collect();
                    sources.sort();
                    sources.dedup();
                    if sources.len() > self.runs[id].sources.len() {
                        self.seen.descendant_sources = 1;
                    }
                    let cut_before = self.pending.len();
                    self.cut(&sources, at);
                    if stop {
                        for span in &closing {
                            let run = self.runs.get_mut(span).expect("open spans are held");
                            run.closed = Some(at);
                            run.closed_by_ancestor = span != id;
                        }
                        self.open.retain(|open| !closing.contains(open));
                    }
                    due.placed = Some(at);
                    if self.pending.len() > cut_before {
                        self.account(&mut due);
                        self.settle(&mut due);
                        self.start_due(now, &mut due);
                        if due.started.is_empty() {
                            self.seen.shared = 1;
                        }
                        return due;
                    }
                }
            }
        }
        self.account(&mut due);
        self.settle(&mut due);
        self.start_due(now, &mut due);
        due
    }

    /// The finish: the last cut on every source, closing every span; a
    /// second changes nothing. It announces no cut of its own.
    fn finish(&mut self, stamp: u64, now: u64) -> Due {
        let mut due = Due::default();
        if self.finishing.is_some() {
            return due;
        }
        let at = self.place(stamp);
        let sources = self.sources.clone();
        self.cut(&sources, at);
        for span in std::mem::take(&mut self.open) {
            self.runs.get_mut(&span).expect("open spans are held").closed = Some(at);
        }
        self.finishing = Some(at);
        self.account(&mut due);
        self.settle(&mut due);
        self.start_due(now, &mut due);
        due
    }

    /// Cut each of `sources` at `at`, while who runs there still runs.
    fn cut(&mut self, sources: &[SourceId], at: u64) {
        for &source in sources {
            let active: Vec<SpanId> =
                self.open.iter().copied().filter(|span| self.runs[span].sources.contains(&source)).collect();
            // The innermost running spans that selected it; the root with
            // none (AC/PROF-19, AC/PROF-21).
            let innermost: Vec<SpanId> = active
                .iter()
                .copied()
                .filter(|&span| {
                    span != SpanId::ROOT && !active.iter().any(|&other| self.ancestors(other).contains(&span))
                })
                .collect();
            let claimants = if innermost.is_empty() { vec![SpanId::ROOT] } else { innermost };
            if active.len() > claimants.len() + 1 {
                self.seen.shadowed = 1;
            }
            let from = self.since.insert(source, at).expect("every power source is cut");
            if from < at {
                self.pending.push(Seg { source, from, to: at, active, claimants });
                self.feeds.get_mut(&source.provider()).expect("a feed per provider").want(at);
                if self.grid {
                    let grid = self.feeds.get_mut(&GRID).expect("the grid");
                    grid.want(at);
                    if grid.wanted.is_some() {
                        self.seen.intensity_waited = 1;
                    }
                }
            }
        }
    }

    /// A read came back at `returned`, handled at `now`.
    fn read(&mut self, provider: ProviderId, returned: u64, now: u64, handed: &Handed) -> Due {
        let mut due = Due::default();
        let latest_cut = self.latest_cut;
        let feed = self.feeds.get_mut(&provider).expect("a feed per provider");
        let out = feed.out.take().expect("only a read out comes back");
        let serves = feed.serves.clone();
        let all = |kind: Kind| serves.iter().map(|&source| (source, kind)).collect::<BTreeMap<_, _>>();
        if out.abandoned {
            // Dropped; a panic still drops its provider (AC/MEAS-56, AC/MEAS-57).
            if matches!(handed, Handed::Panicked) {
                feed.exhausted = true;
            }
        } else if returned > out.started + TIMEOUT_MS {
            // Returned past its deadline: timed out, as if the deadline had
            // been handled first, then this result (AC/MEAS-98): the cuts it
            // covered and those waiting on it are covered, and a panic still
            // drops its provider (AC/MEAS-56, AC/MEAS-57).
            feed.raise(out.covers);
            if let Some(wanted) = feed.wanted.take() {
                feed.raise(wanted);
            }
            if matches!(handed, Handed::Panicked) {
                feed.exhausted = true;
            }
            feed.landed = true;
            due.landed.push((provider, all(Kind::TimedOut)));
            self.seen.past_deadline = 1;
            self.account(&mut due);
        } else {
            let mut reached = None;
            let kinds = match handed {
                Handed::Panicked => {
                    feed.exhausted = true;
                    all(Kind::Panicked)
                }
                Handed::Failed => all(Kind::Provider),
                Handed::Replies(replies) => {
                    let kinds: BTreeMap<SourceId, Kind> = replies
                        .iter()
                        .map(|(&source, reply)| {
                            let kind = match reply {
                                Reply::Sample(..) => Kind::Samples,
                                Reply::Unchanged => Kind::Unchanged,
                                Reply::LeftOut => Kind::Unanswered,
                            };
                            (source, kind)
                        })
                        .collect();
                    let sampled: Vec<SourceId> =
                        kinds.iter().filter(|(_, kind)| **kind == Kind::Samples).map(|(&source, _)| source).collect();
                    if feed.cooldown.is_none() {
                        feed.answered.extend(sampled.iter().copied());
                        feed.exhausted = serves.iter().all(|source| feed.answered.contains(source));
                        if feed.exhausted && sampled.len() < serves.len() {
                            self.seen.cumulative = 1;
                        }
                    }
                    // Samples stamped past the cut the read covers reach
                    // further, never past the latest cut (AC/MEAS-100).
                    if sampled.len() == serves.len() {
                        reached = replies
                            .values()
                            .filter_map(|reply| match reply {
                                Reply::Sample(stamp, _) => Some(*stamp),
                                _ => None,
                            })
                            .min()
                            .map(|newest| newest.min(latest_cut));
                    }
                    for (&source, reply) in replies {
                        if let Reply::Sample(stamp, value) = *reply {
                            let series = self.series.get_mut(&source).expect("a series per source");
                            let index = series.partition_point(|&(t, v)| (t, v) <= (stamp, value));
                            series.insert(index, (stamp, value));
                        }
                    }
                    kinds
                }
            };
            let feed = self.feeds.get_mut(&provider).expect("a feed per provider");
            let to = reached.map_or(out.covers, |reached: u64| reached.max(out.covers));
            if to > out.covers {
                self.seen.reached = 1;
            }
            feed.raise(to);
            feed.landed = true;
            due.landed.push((provider, kinds));
            self.account(&mut due);
        }
        self.settle(&mut due);
        self.start_due(now, &mut due);
        due
    }

    /// Time reached `now`: every read past its timeout lands timed out,
    /// covering what it would have and every cut waiting on it (AC/MEAS-56).
    fn timeout(&mut self, now: u64) -> Due {
        let mut due = Due::default();
        for (&provider, feed) in &mut self.feeds {
            let Some(out) = feed.out.as_mut() else { continue };
            if out.abandoned || now < out.started + TIMEOUT_MS {
                continue;
            }
            out.abandoned = true;
            let covers = out.covers;
            feed.raise(covers);
            if let Some(wanted) = feed.wanted.take() {
                feed.raise(wanted);
            }
            feed.landed = true;
            due.landed.push((provider, feed.serves.iter().map(|&source| (source, Kind::TimedOut)).collect()));
        }
        if !due.landed.is_empty() {
            self.account(&mut due);
        }
        self.settle(&mut due);
        self.start_due(now, &mut due);
        due
    }

    fn query(&mut self, id: QueryId, span: Option<SpanId>, at: u64) -> Due {
        let mut due = Due::default();
        let span = match span {
            Some(span) if !self.is_open(span) => {
                due.answered.push((id, None));
                return due;
            }
            Some(span) => span,
            None => SpanId::ROOT,
        };
        // Everything ended at or before its time, and no later (AC/PROF-34, AC/PROF-35).
        let remaining = self.pending.iter().filter(|seg| seg.to <= at && seg.active.contains(&span)).count();
        if self.pending.iter().any(|seg| seg.to == at && seg.active.contains(&span)) {
            self.seen.query_on_end = 1;
        }
        if remaining == 0 {
            due.answered.push((id, Some(self.expect(span, at))));
        } else {
            self.seen.query_waited = 1;
            self.queries.push(Waiting { id, span, at, remaining });
        }
        due
    }

    fn start_due(&mut self, now: u64, due: &mut Due) {
        if self.ended {
            return;
        }
        for (&provider, feed) in &mut self.feeds {
            if feed.due(now) {
                feed.last_start = Some(now);
                feed.out = Some(Out { started: now, covers: self.latest_cut, abandoned: false });
                due.started.push(provider);
            }
        }
    }

    fn covered(&self, seg: &Seg) -> bool {
        self.feeds[&seg.source.provider()].covers(seg.to) && (!self.grid || self.feeds[&GRID].covers(seg.to))
    }

    /// Account every segment both its providers cover, in the order cut, on
    /// the samples landed by now (AC/MEAS-81).
    fn account(&mut self, due: &mut Due) {
        for seg in std::mem::take(&mut self.pending) {
            if !self.covered(&seg) {
                self.pending.push(seg);
                continue;
            }
            self.bill(&seg);
            let mut answered = Vec::new();
            for query in &mut self.queries {
                if seg.to <= query.at && seg.active.contains(&query.span) {
                    query.remaining -= 1;
                    if query.remaining == 0 {
                        answered.push((query.id, query.span, query.at));
                    }
                }
            }
            self.queries.retain(|query| query.remaining > 0);
            for (id, span, at) in answered {
                due.answered.push((id, Some(self.expect(span, at))));
            }
        }
    }

    /// Bill `seg` to its claimants, each an even share of PUE × `∫P dt`
    /// and `∫P·I dt` over it, and count its samples for every span active
    /// in it (AC/PROF-22 to AC/PROF-25, AC/PROF-41).
    fn bill(&mut self, seg: &Seg) {
        let power = &self.series[&seg.source];
        let count = power.iter().filter(|&&(t, _)| seg.from <= t && t < seg.to).count();
        for &span in &seg.active {
            *self.books.entry(span).or_default().samples.entry(seg.source).or_default() += count;
        }
        if power.is_empty() {
            // Nothing to read it from: nothing billed (AC/MEAS-75).
            return;
        }
        let joules = energy(power, seg.from, seg.to);
        let grams = if self.grid {
            let grid = &self.series[&grid_source()];
            (!grid.is_empty()).then(|| emissions(power, grid, seg.from, seg.to) / 3.6e6)
        } else {
            None
        };
        let part = Use { joules, grams }.scale(self.pue).scale(1.0 / seg.claimants.len() as f64);
        for &claimant in &seg.claimants {
            self.books.entry(claimant).or_default().own.entry(seg.source).or_default().add(part);
            for ancestor in self.ancestors(claimant) {
                self.books.entry(ancestor).or_default().descendants.entry(seg.source).or_default().add(part);
            }
        }
    }

    /// Settle every closed span with nothing left to account and every
    /// child settled (AC/PROF-32, AC/PROF-33); end the session once the root
    /// is final and every opening read has landed (AC/MEAS-4).
    fn settle(&mut self, due: &mut Due) {
        loop {
            let ready: Vec<SpanId> = self
                .runs
                .iter()
                .filter(|&(&id, run)| {
                    id != SpanId::ROOT
                        && run.closed.is_some()
                        && !run.settled
                        && !self.pending.iter().any(|seg| seg.active.contains(&id))
                        && self.runs.values().all(|child| child.parent != Some(id) || child.settled)
                })
                .map(|(&id, _)| id)
                .collect();
            if ready.is_empty() {
                break;
            }
            for span in ready {
                due.settled.push((span, self.expect(span, self.latest_cut)));
                self.runs.get_mut(&span).expect("held").settled = true;
            }
        }
        let Some(at) = self.finishing else { return };
        if self.ended || !self.pending.is_empty() {
            return;
        }
        if !self.feeds.values().all(|feed| feed.landed) {
            self.seen.opening_waited = 1;
            return;
        }
        self.ended = true;
        due.ended = Some(self.expect(SpanId::ROOT, at));
    }

    /// `span`'s report as of `at`, from what it has been billed by now.
    fn expect(&self, span: SpanId, at: u64) -> Expected {
        let run = &self.runs[&span];
        let book = self.books.get(&span).cloned().unwrap_or_default();
        let mut subtree = book.own.clone();
        for (&source, &usage) in &book.descendants {
            subtree.entry(source).or_default().add(usage);
        }
        for &source in &run.sources {
            subtree.entry(source).or_default();
        }
        let per_source: BTreeMap<SourceId, Use> =
            subtree.into_iter().filter(|&(source, _)| run.selects(source)).collect();
        Expected {
            total: sum(per_source.values()),
            exclusive: sum(per_source.keys().filter_map(|source| book.own.get(source))),
            claimed: sum(per_source.keys().filter_map(|source| book.descendants.get(source))),
            duration_us: run.closed.unwrap_or(at).saturating_sub(run.opened),
            samples: per_source.keys().map(|&source| (source, book.samples.get(&source).copied().unwrap_or(0))).collect(),
            per_source,
        }
    }

    /// Why `span` may not settle yet, for the message.
    fn waiting_on(&self, span: SpanId) -> String {
        let segs: Vec<String> = self
            .pending
            .iter()
            .filter(|seg| seg.active.contains(&span))
            .map(|seg| {
                let reach = |provider: ProviderId| self.feeds.get(&provider).map(Feed::reach);
                format!(
                    "{:?} {}..{} µs (reach {:?}, grid {:?})",
                    seg.source,
                    seg.from,
                    seg.to,
                    reach(seg.source.provider()),
                    reach(GRID)
                )
            })
            .collect();
        format!("waiting on {segs:?}")
    }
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

/// The tracker state, the reference, and what the test saw.
struct Driven {
    state: TrackerState,
    base: Instant,
    /// Now, in ms.
    now: u64,
    /// The `now` the input being handled was given, in ms.
    input_now: u64,
    host: Host,
    oracle: Oracle,
    settled: HashSet<SpanId>,
    next_query: u64,
    finished: bool,
    /// When the session ended, in ms, and its report.
    ended_now: Option<u64>,
    ended: Option<SessionReport>,
    /// The reference's open spans before the step being applied.
    open: Vec<usize>,
}

impl Driven {
    fn instant(&self, ms: u64) -> Instant {
        self.base + Duration::from_millis(ms)
    }

    fn drain(&mut self) -> Vec<TrackerEffect> {
        std::iter::from_fn(|| self.state.poll_effect()).collect()
    }

    /// Check what the input just handled did against what it should have.
    fn check(&mut self, due: Due) {
        let effects = self.drain();
        let now = self.input_now;
        let mut started = Vec::new();
        let mut landed = Vec::new();
        let mut settled = Vec::new();
        let mut answered = Vec::new();
        let mut placed = None;
        let mut refused = false;
        let mut ended_now = false;
        let count = effects.len();
        for (index, effect) in effects.into_iter().enumerate() {
            match effect {
                TrackerEffect::StartRead(provider) => started.push(provider),
                TrackerEffect::ReadLanded { outcomes } => {
                    let kinds: BTreeMap<SourceId, Kind> =
                        outcomes.iter().map(|(&source, observation)| (source, kind(observation))).collect();
                    let provider = kinds.keys().next().expect("a read lands for every source it serves").provider();
                    landed.push((provider, kinds));
                }
                TrackerEffect::SpanStarted { at, .. }
                | TrackerEffect::SpanStopped { at, .. }
                | TrackerEffect::Marked { at, .. } => placed = Some(micros(at)),
                TrackerEffect::CommandRefused { .. } => refused = true,
                TrackerEffect::SpanSettled(report) => {
                    let span = report.span_id;
                    assert!(span != SpanId::ROOT, "AC/TST-16: the root settled as a span");
                    assert!(self.oracle.runs.contains_key(&span), "AC/TST-16: {span:?} settled but never started");
                    assert!(self.settled.insert(span), "AC/PROF-33: {span:?} settled twice");
                    assert!(
                        self.oracle.runs.iter().all(|(child, run)| run.parent != Some(span) || self.settled.contains(child)),
                        "AC/PROF-33: {span:?} settled before a child"
                    );
                    for usage in report.per_source.values().chain([&report.total, &report.exclusive]) {
                        assert_non_negative(usage, &format!("{span:?}"));
                    }
                    settled.push(report);
                }
                TrackerEffect::SessionEnded(report) => {
                    assert!(self.ended.is_none(), "the session ended twice");
                    assert_eq!(index + 1, count, "AC/ENG-27: the session's end is its last effect");
                    for usage in report.per_source.values().chain([&report.total, &report.claimed, &report.unclaimed]) {
                        assert_non_negative(usage, "the session");
                    }
                    self.ended_now = Some(now);
                    self.ended = Some(report);
                    ended_now = true;
                }
                TrackerEffect::QueryAnswered { query, answer } => answered.push((query, answer)),
            }
        }
        assert_eq!(
            started, due.started,
            "AC/MEAS-14, AC/MEAS-49, AC/MEAS-50, AC/MEAS-57, AC/MEAS-58: the reads started at {now} ms"
        );
        assert_eq!(landed, due.landed, "AC/MEAS-56, AC/MEAS-57, AC/MEAS-59, AC/MEAS-98: the reads landed at {now} ms");
        assert_eq!(refused, due.refused, "AC/PROF-17, AC/PROF-18, AC/MEAS-2: whether the command was refused");
        assert_eq!(placed, due.placed, "AC/PROF-6, AC/PROF-53: where the command's cut was placed");

        let actual: BTreeSet<SpanId> = settled.iter().map(|report| report.span_id).collect();
        for report in &settled {
            assert!(
                due.settled.iter().any(|(span, _)| *span == report.span_id),
                "AC/MEAS-100, AC/MEAS-101, AC/PROF-32: {:?} settled at {now} ms, {}",
                report.span_id,
                self.oracle.waiting_on(report.span_id)
            );
        }
        for (span, expected) in &due.settled {
            assert!(actual.contains(span), "AC/PROF-32, AC/MEAS-81: {span:?} is final at {now} ms and did not settle");
            let report = settled.iter().find(|report| report.span_id == *span).expect("settled");
            assert_span_report(report, expected);
        }

        assert!(
            !ended_now || due.ended.is_some(),
            "AC/MEAS-4, AC/MEAS-81: the session ended at {now} ms with opening reads out ({:?}) or {}",
            self.oracle.feeds.iter().filter(|(_, feed)| !feed.landed).map(|(provider, _)| *provider).collect::<Vec<_>>(),
            self.oracle.waiting_on(SpanId::ROOT)
        );
        if let Some(expected) = &due.ended {
            assert!(ended_now, "AC/PROF-35, AC/MEAS-4: everything is accounted at {now} ms and the session did not end");
            assert_session_report(self.ended.as_ref().expect("ended"), expected);
        }

        let mut ids: Vec<u64> = answered.iter().map(|(query, _)| query.0).collect();
        let mut expected_ids: Vec<u64> = due.answered.iter().map(|(query, _)| query.0).collect();
        ids.sort();
        expected_ids.sort();
        assert_eq!(
            ids, expected_ids,
            "AC/PROF-34, AC/PROF-35: the queries answered at {now} ms, once each, once what ended by their time is accounted"
        );
        for (query, answer) in answered {
            let expected = &due.answered.iter().find(|(id, _)| *id == query).expect("expected").1;
            match (answer, expected) {
                (Err(_), None) => {}
                (Ok(QueryAnswer::Span(report)), Some(expected)) => assert_span_report(&report, expected),
                (Ok(QueryAnswer::Session(report)), Some(expected)) => assert_session_report(&report, expected),
                (answer, expected) => panic!("AC/PROF-34, AC/PROF-35: {query:?} answered {answer:?}, not {expected:?}"),
            }
        }

        // Woken when the next read may start or the next read out times
        // out, and no later.
        let next = self.state.poll_timeout().map(|at| at.saturating_duration_since(self.base).as_millis() as u64);
        assert_eq!(
            next,
            self.oracle.next_deadline(),
            "AC/MEAS-14, AC/MEAS-49, AC/MEAS-54, AC/MEAS-56: the next deadline after {now} ms"
        );
    }

    /// Let time reach `ms`, handling each deadline on the way in order.
    fn advance_to(&mut self, ms: u64) {
        let mut handled = 0;
        while let Some(deadline) = self.state.poll_timeout() {
            let deadline_ms = deadline.saturating_duration_since(self.base).as_millis() as u64;
            if deadline_ms > ms {
                break;
            }
            handled += 1;
            assert!(handled < 10_000, "AC/MEAS-54: deadlines keep coming at {deadline_ms} ms");
            self.now = self.now.max(deadline_ms);
            self.input_now = deadline_ms;
            let due = self.oracle.timeout(deadline_ms);
            if !due.landed.is_empty() {
                self.oracle.seen.timed_out = 1;
            }
            self.state.handle_timeout(deadline);
            self.check(due);
        }
        self.now = self.now.max(ms);
    }

    /// Hand in `command`, stamped `stamp` µs.
    fn command(&mut self, command: TrackerCommand, stamp: u64) {
        let latest = self.oracle.latest_cut;
        let start = matches!(command, TrackerCommand::Start { .. });
        let nested = matches!(command, TrackerCommand::Start { parent: Some(_), .. });
        self.input_now = self.now;
        let due = self.oracle.command(&command, self.now);
        if due.placed.is_some() {
            let seen = &mut self.oracle.seen;
            if start && stamp > latest && stamp < latest + 1_000 {
                seen.joined = 1;
            }
            if stamp < latest {
                seen.moved_up = 1;
            }
            if nested {
                seen.nested = 1;
            }
        }
        self.state.handle_command(command, self.instant(self.now));
        self.check(due);
    }

    /// The finish, stamped `stamp` µs: placed like a stop (AC/PROF-6).
    fn finish(&mut self, stamp: u64) {
        self.finished = true;
        self.input_now = self.now;
        let due = self.oracle.finish(stamp, self.now);
        self.state.handle_finish(at_us(stamp), self.instant(self.now));
        self.check(due);
    }

    fn query(&mut self, span: Option<SpanId>, at: u64) {
        let id = QueryId(self.next_query);
        self.next_query += 1;
        self.input_now = self.now;
        let due = self.oracle.query(id, span, at);
        let query = match span {
            Some(span) => Query::SpanReport { span, at: at_us(at) },
            None => Query::SessionStats { at: at_us(at) },
        };
        self.state.handle_query(id, query);
        self.check(due);
    }

    /// What the world hands back for `provider`'s read, returned at `returned` ms.
    fn hand(&self, provider: ProviderId, back: &Back, returned: u64) -> (ReadOutcome, Handed) {
        match back.outcome {
            Outcome::Panicked => (ReadOutcome::Panicked("boom".to_owned()), Handed::Panicked),
            Outcome::Failed => (ReadOutcome::Read(Err(ProviderError::Unavailable("gone".to_owned()))), Handed::Failed),
            Outcome::Unchanged | Outcome::Samples(_) => {
                let serves = self.host.serves(provider);
                let mut response = ProviderResponse::new();
                let mut replies = BTreeMap::new();
                for (slot, &source) in serves.iter().enumerate() {
                    let reply = match back.outcome {
                        Outcome::Samples(answered) if answered.answers(slot, serves.len()) => {
                            let stamp =
                                if provider == GRID { returned.saturating_sub(back.shift) } else { returned + back.shift };
                            Reply::Sample(stamp * 1_000, Host::value(provider, slot, back.value))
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

    fn return_read(&mut self, back: Back) {
        let reads = self.oracle.reads_out();
        if reads.is_empty() {
            return self.advance_to(self.now + back.lag);
        }
        self.return_provider(reads[back.which % reads.len()], back);
    }

    fn return_provider(&mut self, provider: ProviderId, back: Back) {
        let out = self.oracle.feeds[&provider].out.expect("a read out");
        // A read past its deadline may return before the tracker handles
        // the deadline (AC/MEAS-98).
        let returned = match back.past_deadline {
            Some(extra) if !out.abandoned => self.now.max(out.started + TIMEOUT_MS + extra),
            _ => self.now,
        };
        let (outcome, handed) = self.hand(provider, &back, returned);
        // Handled `lag` later, before any deadline still waiting (AC/MEAS-98).
        self.now = returned + back.lag;
        self.input_now = self.now;
        let due = self.oracle.read(provider, returned, self.now, &handed);
        let seen = &mut self.oracle.seen;
        if out.abandoned {
            seen.late_return = 1;
            if matches!(back.outcome, Outcome::Panicked) {
                seen.late_panic = 1;
            }
        } else if returned <= out.started + TIMEOUT_MS && self.now > out.started + TIMEOUT_MS {
            seen.late_but_in_time = 1;
        }
        if matches!(back.outcome, Outcome::Panicked) {
            seen.panicked = 1;
        }
        self.state.handle_read(ReadResult { provider, returned_at: self.instant(returned), outcome }, self.instant(self.now));
        self.check(due);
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
            let provider = Host::provider(index);
            let serves = host.serves(provider);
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
                if host.grid.is_some() {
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
        if let Some(grid) = &host.grid {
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
        let base = Instant::now();
        let catalog = SourceCatalog { descriptions, pairs };
        let pue = PowerUsageEffectiveness::new(host.pue).expect("at least 1");
        let mut oracle = Oracle::new(&host);
        let due = oracle.open();
        let state = TrackerState::open(catalog, samplers, pue, at(0), base);
        let mut driven = Driven {
            state,
            base,
            now: 0,
            input_now: 0,
            host,
            oracle,
            settled: HashSet::new(),
            next_query: 0,
            finished: false,
            ended_now: None,
            ended: None,
            open: Vec::new(),
        };
        driven.check(due);
        // An opening read back at once brings the probe's answer (AC/MEAS-37);
        // one left out is returned by a later step, or times out.
        let openings: Vec<(ProviderId, Opening)> = driven
            .host
            .powers
            .iter()
            .enumerate()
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
                driven.return_provider(provider, back);
            }
        }
        driven
    }

    fn apply(mut driven: Driven, reference: &Reference, step: Step) -> Driven {
        match step {
            Step::Start { parent, only, offset } => {
                // The reference already applied the step: the new span is the
                // last opened, unless it was refused after the finish.
                let id = reference.next_id - 1;
                let parent = parent.and_then(|p| driven.open.get(p)).map(|&p| SpanId::new(p));
                let sources = match only {
                    Some(index) => SourceSelection::Sources(vec![driven.host.sources()[index]]),
                    None => SourceSelection::All,
                };
                let stamp = driven.now * 1_000 + offset;
                let command =
                    TrackerCommand::Start { id: SpanId::new(id), name: format!("span {id}"), parent, sources, at: at_us(stamp) };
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
            Step::Return(back) => driven.return_read(back),
            Step::Query { span, cut, delta } => {
                let span = span.and_then(|index| driven.open.get(index)).map(|&id| SpanId::new(id));
                let cuts = &driven.oracle.cuts;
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
        if let Some(report) = &driven.ended {
            let claimed = report.claimed.energy.get();
            let unclaimed = report.unclaimed.energy.get();
            let total = report.total.energy.get();
            assert!((claimed + unclaimed - total).abs() <= 1e-6 * total.max(1.0), "AC/PROF-52");
        }
    }

    /// Finish, then either let every read come back or let every read hang,
    /// and check the session ends (AC/TST-17), within what its final cut's
    /// reads can take when they hang (AC/ENG-27), with every span settled
    /// once (AC/TST-16) and every query answered.
    fn teardown(mut driven: Driven, _reference: Reference) {
        if !driven.finished {
            let stamp = driven.now * 1_000;
            driven.finish(stamp);
        }
        // Every read hanging from here, the finish's cut is covered within
        // what its reads can take from now, however long ago it was placed.
        let hang_from = driven.now;
        let mut steps = 0;
        while driven.ended.is_none() {
            steps += 1;
            assert!(steps < 1_000, "AC/TST-17: the session never ended");
            let reads = driven.oracle.reads_out();
            if driven.host.hang || reads.is_empty() {
                let next = driven.state.poll_timeout().expect("AC/ENG-27: the session waits on nothing and never ends");
                let ms = next.saturating_duration_since(driven.base).as_millis() as u64;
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
                driven.return_provider(reads[0], back);
            }
        }
        if driven.host.hang {
            let slowest =
                driven.oracle.feeds.values().map(|feed| feed.cooldown.unwrap_or(0).max(TIMEOUT_MS) + TIMEOUT_MS).max();
            let ended_now = driven.ended_now.expect("ended");
            assert!(
                ended_now <= hang_from + slowest.unwrap_or(0),
                "AC/ENG-27, AC/MEAS-54: finished, every read hanging from {hang_from} ms, ended at {ended_now} ms"
            );
            if driven.oracle.feeds.values().any(|feed| feed.out.is_some_and(|out| out.abandoned)) {
                driven.oracle.seen.hung = 1;
            }
        }
        let started: HashSet<SpanId> = driven.oracle.runs.keys().copied().filter(|&span| span != SpanId::ROOT).collect();
        assert_eq!(driven.settled, started, "AC/TST-16: every span started settles once");
        assert!(driven.oracle.queries.is_empty(), "AC/PROF-35: queries left unanswered at the end");
        let mut seen = std::mem::take(&mut driven.oracle.seen);
        seen.settled = usize::from(!driven.settled.is_empty());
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
    /// Samples stamped past a read's cut raised its watermark further.
    reached: usize,
    /// A command on a span closed by its ancestor's stop was refused.
    refused_descendant: usize,
    /// A segment had an active span that did not claim it.
    shadowed: usize,
    /// A stop cut a source only a closing descendant selected.
    descendant_sources: usize,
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
    });
}
