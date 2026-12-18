//! [TrackerState]: the spans, the timelines, the samplers and the store, and
//! the rules that tie them together.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use super::ledgers::Ledgers;
use super::samplers::{Landed, ReadResult, SamplerConfig, Samplers};
use super::spans::Spans;
use super::timelines::Timelines;
use crate::domain::accounting::{bill, count_samples};
use crate::domain::report::{ReportInput, session_report, span_report};
use crate::domain::timeline::Segment;
use crate::domain::{
    Failure, Observation, PowerUsageEffectiveness, ProviderError, ProviderId, SampleStore, SampleStoreError,
    SessionReport, SourceCatalog, SourceDescription, SourceId, SourceSelection, SpanId, SpanReport, Timestamp,
    TrackerCommand, TrackerError, Work,
};

/// Initial per-series capacity (~1 h at 1 Hz).
const SERIES_CAPACITY: usize = 4096;

/// Names a query, so its answer finds its reply in the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct QueryId(pub u64);

/// What a caller may ask. Each answers with usage so far: everything ended
/// at or before `at` (AC/PROF-34, AC/PROF-35).
#[derive(Debug, Clone)]
pub(crate) enum Query {
    SpanReport { span: SpanId, at: Timestamp },
    SessionStats { at: Timestamp },
}

#[derive(Debug, Clone)]
pub(crate) enum QueryAnswer {
    Span(SpanReport),
    Session(SessionReport),
}

/// What the core asks the shell to do. Plain values: the shell shares them.
#[derive(Debug)]
pub(crate) enum TrackerEffect {
    /// Read this provider.
    StartRead(ProviderId),
    /// A read landed, or timed out: per source its provider serves, what
    /// became of it. Never empty.
    ReadLanded { outcomes: HashMap<SourceId, Observation> },
    SpanStarted { span: SpanId, name: String, parent: Option<SpanId>, selection: SourceSelection, at: Timestamp },
    SpanStopped { span: SpanId, work: Work, at: Timestamp },
    Marked { span: SpanId, work: Work, at: Timestamp },
    CommandRefused { span: SpanId, error: TrackerError },
    /// A closed span settled; its final report.
    SpanSettled(SpanReport),
    /// The session ended. The last effect.
    SessionEnded(SessionReport),
    QueryAnswered { query: QueryId, answer: Result<QueryAnswer, TrackerError> },
}

/// A query waiting for the segments it covers to be accounted.
/// A query on `span` as of `at` waits for `segment`: it ended by `at` with
/// `span` running, whenever it was cut (AC/PROF-34, AC/PROF-35).
fn waits_on(segment: &Segment, span: SpanId, at: Timestamp) -> bool {
    segment.to <= at && segment.active.contains(&span)
}

struct WaitingQuery {
    id: QueryId,
    span: SpanId,
    at: Timestamp,
}

enum Lifecycle {
    Running,
    /// The finish placed the last cut here. `root_settled` once everything
    /// it cut is accounted; the session ends then, or once every provider's
    /// opening read has landed if that is later.
    Finishing { at: Timestamp, root_settled: bool },
    Ended,
}

pub(crate) struct TrackerState {
    catalog: SourceCatalog,
    pue: PowerUsageEffectiveness,
    sample_store: SampleStore,
    spans: Spans,
    ledgers: Ledgers,
    timelines: Timelines,
    /// Segments cut and not accounted yet, in the order cut.
    segments: Vec<Segment>,
    samplers: Samplers,
    queries: Vec<WaitingQuery>,
    lifecycle: Lifecycle,
    effects: VecDeque<TrackerEffect>,
    /// Providers whose opening read has not landed. The session does not end
    /// before it has (AC/MEAS-4).
    unread_since_open: HashSet<ProviderId>,
}

impl TrackerState {
    /// Open a session over `catalog` at `opened_at`, reading each provider as
    /// `samplers` says, scaling all usage by `pue`. Every provider is read at
    /// once.
    pub(crate) fn open(
        catalog: SourceCatalog,
        samplers: HashMap<ProviderId, SamplerConfig>,
        pue: PowerUsageEffectiveness,
        opened_at: Timestamp,
        now: Instant,
    ) -> Self {
        let powers: Vec<SourceId> = catalog
            .descriptions
            .iter()
            .filter(|(_, description)| matches!(description, SourceDescription::Power { .. }))
            .map(|(&id, _)| id)
            .collect();
        let mut ledgers = Ledgers::default();
        ledgers.open_ledger(SpanId::ROOT);
        let mut state = Self {
            sample_store: SampleStore::new_from_source(&catalog.descriptions, SERIES_CAPACITY)
                .expect("a map's keys are distinct"),
            spans: Spans::new(opened_at, powers.clone()),
            timelines: Timelines::new(opened_at, powers),
            catalog,
            pue,
            ledgers,
            segments: Vec::new(),
            unread_since_open: samplers.keys().copied().collect(),
            samplers: Samplers::new(samplers),
            queries: Vec::new(),
            lifecycle: Lifecycle::Running,
            effects: VecDeque::new(),
        };
        state.start_due_reads(now);
        state
    }

    // ── inputs ───────────────────────────────────────────────────────────

    /// A start, stop or mark from a handle, stamped `at` by the caller.
    pub(crate) fn handle_command(&mut self, command: TrackerCommand, now: Instant) {
        if !matches!(self.lifecycle, Lifecycle::Running) {
            let span = command_span(&command);
            self.spans.note_handed_out(span);
            return self.refuse(span, TrackerError::Closed);
        }
        match command {
            TrackerCommand::Start { id, name, parent, sources: selection, at } => {
                self.start(id, name, parent, selection, at)
            }
            TrackerCommand::Stop { id, work, at } => self.stop(id, work, at),
            TrackerCommand::Mark { id, work, at } => self.mark(id, work, at),
        }
        self.account_covered_segments();
        self.start_due_reads(now);
    }

    /// A query: answered once everything it covers is accounted.
    pub(crate) fn handle_query(&mut self, id: QueryId, query: Query) {
        let (span, at) = match query {
            Query::SpanReport { span, at } => {
                if let Err(error) = self.spans.check_open(span) {
                    return self.effects.push_back(TrackerEffect::QueryAnswered { query: id, answer: Err(error) });
                }
                (span, at)
            }
            Query::SessionStats { at } => (SpanId::ROOT, at),
        };
        if self.segments.iter().any(|segment| waits_on(segment, span, at)) {
            self.queries.push(WaitingQuery { id, span, at });
        } else {
            self.answer(id, span, at);
        }
    }

    /// The finish: the session's last cut at `at`, closing every span. The
    /// session ends once everything is accounted. A second finish changes
    /// nothing.
    pub(crate) fn handle_finish(&mut self, at: Timestamp, now: Instant) {
        if !matches!(self.lifecycle, Lifecycle::Running) {
            return;
        }
        let at = self.timelines.place(at);
        let every_source = self.spans.span(SpanId::ROOT).expect("the root is held").sources.clone();
        self.cut(&every_source, at);
        let closed = self.spans.close_all(at);
        self.lifecycle = Lifecycle::Finishing { at, root_settled: false };
        self.account_covered_segments();
        self.settle(self.spans.ready_among(&closed));
        self.start_due_reads(now);
    }

    /// A read came back.
    pub(crate) fn handle_read(&mut self, result: ReadResult, now: Instant) {
        if let Some(landed) = self.samplers.take_returned(result, self.timelines.latest_cut()) {
            self.land(landed);
            self.account_covered_segments();
        }
        self.start_due_reads(now);
    }

    /// Time reached `now`: reads past their timeout land timed out, and
    /// reads that are due start.
    pub(crate) fn handle_timeout(&mut self, now: Instant) {
        let landed = self.samplers.expire_overdue(now);
        if !landed.is_empty() {
            for landed in landed {
                self.land(landed);
            }
            self.account_covered_segments();
        }
        self.start_due_reads(now);
    }

    // ── outputs ──────────────────────────────────────────────────────────

    pub(crate) fn poll_effect(&mut self) -> Option<TrackerEffect> {
        self.effects.pop_front()
    }

    /// When to call [TrackerState::handle_timeout] next; `None` once ended.
    pub(crate) fn poll_timeout(&self) -> Option<Instant> {
        if self.is_done() { None } else { self.samplers.next_deadline() }
    }

    /// Whether the session has ended.
    pub(crate) fn is_done(&self) -> bool {
        matches!(self.lifecycle, Lifecycle::Ended)
    }

    /// The latest cut placed, for tests.
    #[cfg(test)]
    pub(crate) fn timelines_latest_cut(&self) -> Timestamp {
        self.timelines.latest_cut()
    }

    /// How many spans, samples and ledger entries are held, for the memory
    /// tests.
    #[cfg(test)]
    pub(crate) fn held(&self) -> (usize, usize, usize) {
        (self.spans.len(), self.sample_store.len(), self.ledgers.entries())
    }

    // ── commands ─────────────────────────────────────────────────────────

    fn start(&mut self, id: SpanId, name: String, parent: Option<SpanId>, selection: SourceSelection, at: Timestamp) {
        let sources = match self.resolve(&selection) {
            Ok(sources) => sources,
            Err(error) => {
                self.spans.note_handed_out(id);
                return self.refuse(id, error);
            }
        };
        if let Err(error) = self.spans.check_parent(parent.unwrap_or(SpanId::ROOT)) {
            self.spans.note_handed_out(id);
            return self.refuse(id, error);
        }
        let at = self.timelines.place_start(at);
        self.cut(&sources, at);
        self.spans.add(id, name.clone(), parent, selection.clone(), sources, at).expect("the parent was checked");
        self.ledgers.open_ledger(id);
        self.effects.push_back(TrackerEffect::SpanStarted { span: id, name, parent, selection, at });
    }

    fn stop(&mut self, id: SpanId, work: Work, at: Timestamp) {
        if let Err(error) = self.spans.check_open(id) {
            return self.refuse(id, error);
        }
        let at = self.timelines.place(at);
        // Cut while they still run, so they are active up to the stop.
        let sources = self.spans.sources_of(&self.spans.closing(id));
        self.cut(&sources, at);
        let closing = self.spans.close(id, at).expect("checked open");
        self.effects.push_back(TrackerEffect::SpanStopped { span: id, work, at });
        self.settle(self.spans.ready_among(&closing));
    }

    fn mark(&mut self, id: SpanId, work: Work, at: Timestamp) {
        if let Err(error) = self.spans.check_open(id) {
            return self.refuse(id, error);
        }
        let at = self.timelines.place(at);
        let sources = self.spans.sources_of(&[id]);
        self.cut(&sources, at);
        self.effects.push_back(TrackerEffect::Marked { span: id, work, at });
    }

    fn refuse(&mut self, span: SpanId, error: TrackerError) {
        self.effects.push_back(TrackerEffect::CommandRefused { span, error });
    }

    /// The power sources `selection` selects, sorted.
    fn resolve(&self, selection: &SourceSelection) -> Result<Vec<SourceId>, TrackerError> {
        if let SourceSelection::Sources(named) = selection
            && let Some(&unknown) = named
                .iter()
                .find(|source| !matches!(self.catalog.descriptions.get(source), Some(SourceDescription::Power { .. })))
        {
            return Err(TrackerError::UnknownSource(unknown));
        }
        let mut sources: Vec<SourceId> = self
            .catalog
            .descriptions
            .iter()
            .filter(|(_, description)| matches!(description, SourceDescription::Power { .. }))
            .filter(|&(&id, description)| selection.matches(id, description))
            .map(|(&id, _)| id)
            .collect();
        sources.sort();
        Ok(sources)
    }

    // ── cuts ─────────────────────────────────────────────────────────────

    /// Cut each of `sources` at `at`: eject the stretch since its last cut
    /// with who ran on it, and ask its providers to reach `at`.
    fn cut(&mut self, sources: &[SourceId], at: Timestamp) {
        for &source in sources {
            let active = self.spans.running_on(source);
            let claimants = self.spans.claimants(&active);
            let Some(segment) = self.timelines.eject(source, at, active, claimants) else { continue };
            self.spans.add_unaccounted(&segment.active);
            for provider in self.providers_read_by(source).collect::<Vec<_>>() {
                self.samplers.want_through(provider, at);
            }
            self.segments.push(segment);
        }
    }

    /// The providers a segment on `source` reads: its own, and its intensity's.
    fn providers_read_by(&self, source: SourceId) -> impl Iterator<Item = ProviderId> + use<> {
        std::iter::once(source.provider()).chain(self.catalog.intensity_of(source).map(|i| i.provider()))
    }

    // ── reads and accounting ─────────────────────────────────────────────

    fn start_due_reads(&mut self, now: Instant) {
        if self.is_done() {
            return;
        }
        for provider in self.samplers.start_due(now, self.timelines.latest_cut()) {
            self.effects.push_back(TrackerEffect::StartRead(provider));
        }
    }

    /// Store what a read observed and announce it. Samples that break their
    /// kind's rule are not stored, and their source fails with them
    /// (AC/MEAS-70). A held intensity read with samples or nothing new was
    /// current when it landed (AC/PROF-49).
    fn land(&mut self, landed: Landed) {
        let Landed { provider, mut outcomes } = landed;
        let landed_at = self.timelines.latest_cut();
        let cooldown = self.samplers.cooldown(provider);
        for (&source, outcome) in &mut outcomes {
            if let Observation::Samples(samples) = outcome
                && let Err(SampleStoreError::Invalid(why)) = self.sample_store.store(source, samples.clone())
            {
                *outcome = Observation::Failed(Failure::Provider(ProviderError::Invalid(why.to_owned())));
            }
            if let (Some(cooldown), Observation::Samples(_) | Observation::Unchanged) = (cooldown, &outcome) {
                self.sample_store.read(source, landed_at, cooldown);
            }
        }
        self.effects.push_back(TrackerEffect::ReadLanded { outcomes });
        if self.unread_since_open.remove(&provider) {
            self.end_session_if_read();
        }
    }

    fn is_covered(&self, segment: &Segment) -> bool {
        self.providers_read_by(segment.source).all(|provider| self.samplers.covers(provider, segment.to))
    }

    /// Account every segment its providers now cover, in the order cut:
    /// bill it, count its samples, answer the queries it completes and
    /// settle the spans it makes final. Then drop the samples no segment
    /// needs any more.
    fn account_covered_segments(&mut self) {
        let (covered, waiting): (Vec<Segment>, Vec<Segment>) =
            std::mem::take(&mut self.segments).into_iter().partition(|segment| self.is_covered(segment));
        self.segments = waiting;
        if covered.is_empty() {
            return;
        }
        for (index, segment) in covered.iter().enumerate() {
            let billed = bill(&self.catalog, &self.sample_store, segment, self.pue);
            let counts = count_samples(&self.catalog, &self.sample_store, segment);
            let spans = &self.spans;
            self.ledgers.credit(segment.source, &billed, &counts, &segment.active, |id| spans.ancestors(id).collect());
            self.answer_queries_with_nothing_left(&covered[index + 1..]);
            let ready = self.spans.remove_unaccounted(&segment.active);
            self.settle(ready);
        }
        self.sample_store.delete_before_each(&self.needed_from_each());
    }

    /// Answer every waiting query with no segment of its span ending by its
    /// time left to account: none waiting, and none of `not_yet_credited`.
    /// Checked, not counted, so a segment cut after the query, at a time
    /// before it, is waited for too (AC/PROF-34).
    fn answer_queries_with_nothing_left(&mut self, not_yet_credited: &[Segment]) {
        let (done, waiting): (Vec<WaitingQuery>, Vec<WaitingQuery>) = std::mem::take(&mut self.queries)
            .into_iter()
            .partition(|query| !self.segments.iter().chain(not_yet_credited).any(|s| waits_on(s, query.span, query.at)));
        self.queries = waiting;
        for query in done {
            self.answer(query.id, query.span, query.at);
        }
    }

    /// Announce each final span with its final report and forget it; a
    /// parent made final settles next. The root settling ends the session.
    fn settle(&mut self, mut ready: Vec<SpanId>) {
        while let Some(span) = ready.pop() {
            if span == SpanId::ROOT {
                if let Lifecycle::Finishing { root_settled, .. } = &mut self.lifecycle {
                    *root_settled = true;
                }
                self.end_session_if_read();
                continue;
            }
            let report = self.report(span, self.timelines.latest_cut());
            self.effects.push_back(TrackerEffect::SpanSettled(report));
            self.ledgers.discard(span);
            ready.extend(self.spans.forget(span));
        }
    }

    /// End the session if the root has settled and every opening read has
    /// landed (AC/MEAS-4).
    fn end_session_if_read(&mut self) {
        let Lifecycle::Finishing { at, root_settled: true } = self.lifecycle else { return };
        if !self.unread_since_open.is_empty() {
            return;
        }
        let report = self.session_report(at);
        self.effects.push_back(TrackerEffect::SessionEnded(report));
        self.lifecycle = Lifecycle::Ended;
    }

    fn answer(&mut self, id: QueryId, span: SpanId, at: Timestamp) {
        let answer = if span == SpanId::ROOT {
            QueryAnswer::Session(self.session_report(at))
        } else {
            QueryAnswer::Span(self.report(span, at))
        };
        self.effects.push_back(TrackerEffect::QueryAnswered { query: id, answer: Ok(answer) });
    }

    fn report(&self, span: SpanId, at: Timestamp) -> SpanReport {
        let record = self.spans.span(span).expect("reported spans are held");
        let ledger = self.ledgers.ledger(span);
        // Every source the span is billed against, at zero if nothing was:
        // a run shorter than a joined cut has no segment at all.
        let mut subtree = ledger.subtree();
        for &source in &record.sources {
            subtree.entry(source).or_default();
        }
        span_report(&ReportInput {
            span,
            name: &record.name,
            selection: &record.selection,
            duration: record.open_for(at),
            own: &ledger.own,
            subtree,
            samples: &ledger.samples,
            catalog: &self.catalog,
        })
    }

    fn session_report(&self, at: Timestamp) -> SessionReport {
        let root = self.report(SpanId::ROOT, at);
        session_report(root, &self.ledgers.ledger(SpanId::ROOT).descendants)
    }

    /// Per series, the earliest time a segment still to be accounted reads
    /// it from: a power series from its oldest waiting segment, or its
    /// segment in progress; an intensity series from the earliest of the
    /// power sources paired with it (AC/MEAS-85).
    fn needed_from_each(&self) -> HashMap<SourceId, Timestamp> {
        let mut cutoffs: HashMap<SourceId, Timestamp> = HashMap::new();
        for &source in self.catalog.descriptions.keys() {
            let Some(since) = self.timelines.since(source) else { continue };
            let from = self.segments.iter().filter(|s| s.source == source).map(|s| s.from).min().unwrap_or(since);
            cutoffs.insert(source, from.min(since));
        }
        for (&power, &intensity) in &self.catalog.pairs {
            if let Some(&from) = cutoffs.get(&power) {
                let entry = cutoffs.entry(intensity).or_insert(from);
                *entry = (*entry).min(from);
            }
        }
        cutoffs
    }
}

fn command_span(command: &TrackerCommand) -> SpanId {
    match command {
        TrackerCommand::Start { id, .. } | TrackerCommand::Stop { id, .. } | TrackerCommand::Mark { id, .. } => *id,
    }
}
