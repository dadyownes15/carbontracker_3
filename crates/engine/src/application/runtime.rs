//! Runs the tracker on tokio: the shell around the sans-IO [TrackerState].
//! The shell holds what the core may not: channels, subscribers, replies and
//! provider reads. It hands each input to the core and carries out what the
//! core asks for.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc;
use tokio::time::sleep_until;

use crate::adapters::outbound::reads::ProviderReads;
use crate::application::subscribers::{Subscriber, Subscribers};
use crate::config::Announcements;
use crate::domain::{
    CatalogReport, ReadoutId, Reply, SessionReport, SpanReport, TrackerError, TrackerEvent, TrackerMessage,
    TrackerQuery,
};
use crate::state::{Query, QueryAnswer, QueryId, TrackerEffect, TrackerState};

/// Drive `state` until the session ends or every handle is dropped.
///
/// Each turn carries out what the core asked for, then waits for the next
/// input: a read that has come back, then a message from a handle, then the
/// core's next deadline. A message or a deadline never goes before a read
/// that has already returned, so no read is timed out because the shell
/// looked late (AC/MEAS-98).
pub(crate) async fn run_tracker(
    mut state: TrackerState,
    mut reads: ProviderReads,
    mut receiver: mpsc::UnboundedReceiver<TrackerMessage>,
    mut shell: Shell,
) {
    loop {
        shell.carry_out(&mut state, &mut reads);
        if state.is_done() {
            break;
        }
        tokio::select! {
            biased;
            Some(read) = reads.next_returned(), if reads.is_reading() => state.handle_read(read, Instant::now()),
            message = receiver.recv() => match message {
                Some(message) => shell.route(message, &mut state, Instant::now()),
                None => break,
            },
            () = wake_at(state.poll_timeout()) => state.handle_timeout(Instant::now()),
        }
    }
    // A finish sent while the session was finishing gets the same report.
    while let Ok(message) = receiver.try_recv() {
        if let TrackerMessage::Finish { reply, .. } = message {
            shell.answer_finish(reply);
        }
    }
    reads.abandon_all();
    // Dropping the shell ends every subscriber's stream, after SessionEnded.
}

/// What the shell keeps for the core: subscribers, and the replies waiting
/// for an answer.
pub(crate) struct Shell {
    subscribers: Subscribers,
    /// Which events are announced at all.
    announce: Announcements,
    /// The sources, fixed before the tracker runs: the shell answers for them.
    catalog: CatalogReport,
    next_query: u64,
    queries: HashMap<QueryId, QueryReply>,
    finishes: Vec<Reply<SessionReport>>,
    /// The session's report, once it has ended.
    ended: Option<SessionReport>,
    /// Numbers each readout announced.
    readouts: usize,
}

enum QueryReply {
    Span(Reply<SpanReport>),
    Session(Reply<SessionReport>),
}

impl Shell {
    pub(crate) fn new(announce: Announcements, catalog: CatalogReport, subscriber: Option<Subscriber>) -> Self {
        let mut subscribers = Subscribers::default();
        if let Some(subscriber) = subscriber {
            subscribers.add(subscriber);
        }
        Self {
            subscribers,
            announce,
            catalog,
            next_query: 0,
            queries: HashMap::new(),
            finishes: Vec::new(),
            ended: None,
            readouts: 0,
        }
    }

    /// Hand a message from a handle to the core, keeping its reply.
    fn route(&mut self, message: TrackerMessage, state: &mut TrackerState, now: Instant) {
        match message {
            TrackerMessage::Command(command) => state.handle_command(command, now),
            TrackerMessage::Query(TrackerQuery::SpanReport { span, at, reply }) => {
                let id = self.park(QueryReply::Span(reply));
                state.handle_query(id, Query::SpanReport { span, at });
            }
            TrackerMessage::Query(TrackerQuery::SessionStats { at, reply }) => {
                let id = self.park(QueryReply::Session(reply));
                state.handle_query(id, Query::SessionStats { at });
            }
            TrackerMessage::Query(TrackerQuery::Catalog { reply }) => {
                let _ = reply.send(Ok(self.catalog.clone()));
            }
            TrackerMessage::Subscribe(subscriber) => self.subscribers.add(subscriber),
            TrackerMessage::Finish { at, reply } => {
                self.answer_finish(reply);
                state.handle_finish(at, now);
            }
        }
    }

    fn park(&mut self, reply: QueryReply) -> QueryId {
        self.next_query += 1;
        let id = QueryId(self.next_query);
        self.queries.insert(id, reply);
        id
    }

    /// Answer a finish with the session's report, now if it has ended.
    fn answer_finish(&mut self, reply: Reply<SessionReport>) {
        match &self.ended {
            Some(report) => {
                let _ = reply.send(Ok(report.clone()));
            }
            None => self.finishes.push(reply),
        }
    }

    /// Carry out everything the core asked for since the last turn.
    fn carry_out(&mut self, state: &mut TrackerState, reads: &mut ProviderReads) {
        while let Some(effect) = state.poll_effect() {
            match effect {
                TrackerEffect::StartRead(provider) => reads.start(provider),
                TrackerEffect::QueryAnswered { query, answer } => self.answer(query, answer),
                TrackerEffect::SessionEnded(report) => {
                    self.subscribers.send(TrackerEvent::SessionEnded { report: Arc::new(report.clone()) });
                    for reply in self.finishes.drain(..) {
                        let _ = reply.send(Ok(report.clone()));
                    }
                    self.ended = Some(report);
                }
                effect => self.announce(effect),
            }
        }
    }

    /// Announce `effect` to every subscriber, if its kind is on and someone
    /// listens: an event that is off is never built.
    fn announce(&mut self, effect: TrackerEffect) {
        let on = match &effect {
            TrackerEffect::ReadLanded { .. } => self.announce.readouts,
            TrackerEffect::SpanStarted { .. } | TrackerEffect::SpanStopped { .. } | TrackerEffect::Marked { .. } => {
                self.announce.cuts
            }
            TrackerEffect::CommandRefused { .. } => self.announce.refusals,
            TrackerEffect::SpanSettled(_) => self.announce.settled,
            _ => false,
        };
        if let TrackerEffect::ReadLanded { .. } = effect {
            self.readouts += 1;
        }
        if !on || self.subscribers.is_empty() {
            return;
        }
        let event = match effect {
            TrackerEffect::ReadLanded { outcomes, .. } => {
                TrackerEvent::ReadoutLanded { readout: ReadoutId(self.readouts), outcomes: Arc::new(outcomes) }
            }
            TrackerEffect::SpanStarted { span, name, parent, selection, at } => {
                TrackerEvent::SpanStarted { span, name, parent, selection, at }
            }
            TrackerEffect::SpanStopped { span, work, at } => TrackerEvent::SpanStopped { span, work, at },
            TrackerEffect::Marked { span, work, at } => TrackerEvent::Marked { span, work, at },
            TrackerEffect::CommandRefused { span, error } => TrackerEvent::CommandRefused { span, error },
            TrackerEffect::SpanSettled(report) => TrackerEvent::SpanSettled { report: Arc::new(report) },
            _ => return,
        };
        self.subscribers.send(event);
    }

    fn answer(&mut self, query: QueryId, answer: Result<QueryAnswer, TrackerError>) {
        let Some(reply) = self.queries.remove(&query) else { return };
        match (reply, answer) {
            (QueryReply::Span(reply), Ok(QueryAnswer::Span(report))) => {
                let _ = reply.send(Ok(report));
            }
            (QueryReply::Session(reply), Ok(QueryAnswer::Session(report))) => {
                let _ = reply.send(Ok(report));
            }
            (QueryReply::Span(reply), Err(error)) => {
                let _ = reply.send(Err(error));
            }
            (QueryReply::Session(reply), Err(error)) => {
                let _ = reply.send(Err(error));
            }
            _ => unreachable!("a query is answered with its own kind"),
        }
    }
}

/// Ready at `at`; never, without one.
async fn wake_at(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(tokio::time::Instant::from_std(at)).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use tokio::sync::oneshot;

    use super::*;
    use crate::application::subscribers::{Subscription, subscription};
    use crate::domain::{
        Cooldown, Fidelity, PowerDomain, PowerScope, PowerUsageEffectiveness, ProviderId, Sample, SampleKind,
        SourceCatalog, SourceDescription, SourceId, SourceSelection, SpanId, Timestamp, TrackerCommand, Work,
    };
    use crate::ports::outbound::ProviderResponse;
    use crate::state::{ReadOutcome, ReadResult, Role, SamplerConfig};

    const GPU: ProviderId = ProviderId(1);

    fn gpu() -> SourceId {
        SourceId::new(GPU, 0)
    }

    /// `ms` milliseconds after the epoch, on the cuts' clock.
    fn at(ms: i64) -> Timestamp {
        chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::milliseconds(ms)
    }

    /// The shell around a tracker state over one GPU with no cooldown, with
    /// time as input. No provider is ever read: reads are handed in.
    struct Run {
        state: TrackerState,
        shell: Shell,
        reads: ProviderReads,
        base: Instant,
    }

    impl Run {
        fn open(announce: Announcements, subscriber: Option<crate::application::subscribers::Subscriber>) -> Self {
            let catalog = SourceCatalog {
                descriptions: HashMap::from([(
                    gpu(),
                    SourceDescription::Power {
                        device_name: "GPU".to_owned(),
                        domain: PowerDomain::Gpu,
                        scope: PowerScope::DeviceTotal,
                        sample_kind: SampleKind::Instant,
                        fidelity: Fidelity::Measured,
                    },
                )]),
                pairs: HashMap::new(),
            };
            let samplers = HashMap::from([(
                GPU,
                SamplerConfig {
                    role: Role::Power,
                    cooldown: Cooldown::After(Duration::ZERO),
                    timeout: Duration::from_secs(10),
                    watchdog: Duration::from_secs(60),
                    serves: vec![gpu()],
                },
            )]);
            let base = Instant::now();
            let state = TrackerState::open(catalog, samplers, PowerUsageEffectiveness::default(), at(0), base);
            let mut run = Self {
                state,
                shell: Shell::new(announce, CatalogReport::default(), subscriber),
                reads: ProviderReads::new(HashMap::new()),
                base,
            };
            run.carry_out();
            run
        }

        fn now(&self, ms: i64) -> Instant {
            self.base + Duration::from_millis(ms as u64)
        }

        fn carry_out(&mut self) {
            self.shell.carry_out(&mut self.state, &mut self.reads);
        }

        fn route(&mut self, message: TrackerMessage, ms: i64) {
            let now = self.now(ms);
            self.shell.route(message, &mut self.state, now);
            self.carry_out();
        }

        fn command(&mut self, command: TrackerCommand, ms: i64) {
            self.route(TrackerMessage::Command(command), ms);
        }

        /// The GPU read out returns at `ms`, drawing 10 W then.
        fn gpu_read(&mut self, ms: i64) {
            let mut response = ProviderResponse::new();
            response.samples(gpu(), vec![Sample::new(at(ms), 10.0)]);
            let result = ReadResult { provider: GPU, returned_at: self.now(ms), outcome: ReadOutcome::Read(Ok(response)) };
            self.state.handle_read(result, self.now(ms));
            self.carry_out();
        }

        fn finish(&mut self, ms: i64) -> oneshot::Receiver<Result<SessionReport, TrackerError>> {
            let (reply, answer) = oneshot::channel();
            self.route(TrackerMessage::Finish { at: at(ms), reply }, ms);
            answer
        }

        /// A session with one event of every kind: a read, a span started,
        /// marked, stopped and settled, a refused stop, and the end.
        fn every_kind(&mut self) {
            let span = SpanId::new(1);
            self.gpu_read(0);
            let start = TrackerCommand::Start {
                id: span,
                name: "work".to_owned(),
                parent: None,
                sources: SourceSelection::All,
                weigh: None,
                at: at(1_000),
            };
            self.command(start, 1_000);
            self.gpu_read(1_000);
            self.command(TrackerCommand::Mark { id: span, work: Work::default(), at: at(1_500) }, 1_500);
            self.gpu_read(1_500);
            self.command(TrackerCommand::Stop { id: span, work: Work::default(), at: at(2_000) }, 2_000);
            self.gpu_read(2_000);
            self.command(TrackerCommand::Stop { id: span, work: Work::default(), at: at(3_000) }, 3_000);
            drop(self.finish(4_000));
            self.gpu_read(4_000);
            assert!(self.state.is_done());
        }
    }

    fn kind(event: &TrackerEvent) -> &'static str {
        match event {
            TrackerEvent::ReadoutLanded { .. } => "ReadoutLanded",
            TrackerEvent::SpanStarted { .. } => "SpanStarted",
            TrackerEvent::SpanStopped { .. } => "SpanStopped",
            TrackerEvent::Marked { .. } => "Marked",
            TrackerEvent::CommandRefused { .. } => "CommandRefused",
            TrackerEvent::SpanSettled { .. } => "SpanSettled",
            TrackerEvent::SessionEnded { .. } => "SessionEnded",
        }
    }

    /// Every event queued for `events`, in order.
    fn received(events: &mut Subscription) -> Vec<TrackerEvent> {
        std::iter::from_fn(|| events.try_recv().ok().flatten()).collect()
    }

    /// How many events of each kind `announce` lets through [Run::every_kind].
    fn announced(announce: Announcements) -> BTreeMap<&'static str, usize> {
        let (subscriber, mut events) = subscription(64);
        let mut run = Run::open(announce, Some(subscriber));
        run.every_kind();
        let mut counts = BTreeMap::new();
        for event in received(&mut events) {
            *counts.entry(kind(&event)).or_default() += 1;
        }
        counts
    }

    /// AC/ENG-3, AC/ENG-10, AC/ENG-11, AC/ENG-12, AC/ENG-13, AC/ENG-14,
    /// AC/ENG-15, AC/ENG-16: every kind is announced by default, and turning
    /// one off suppresses exactly its own events. `SessionEnded` always is.
    #[test]
    fn each_announcement_off_alone_suppresses_exactly_its_events() {
        let all = announced(Announcements::default());
        let expected: BTreeMap<&str, usize> = BTreeMap::from([
            ("ReadoutLanded", 5),
            ("SpanStarted", 1),
            ("Marked", 1),
            ("SpanStopped", 1),
            ("SpanSettled", 1),
            ("CommandRefused", 1),
            ("SessionEnded", 1),
        ]);
        assert_eq!(all, expected, "all on by default");

        let on = Announcements::default();
        let cases: [(Announcements, &[&str]); 4] = [
            (Announcements { readouts: false, ..on }, &["ReadoutLanded"]),
            (Announcements { cuts: false, ..on }, &["SpanStarted", "SpanStopped", "Marked"]),
            (Announcements { settled: false, ..on }, &["SpanSettled"]),
            (Announcements { refusals: false, ..on }, &["CommandRefused"]),
        ];
        for (announce, suppressed) in cases {
            let mut expected = all.clone();
            expected.retain(|kind, _| !suppressed.contains(kind));
            assert_eq!(announced(announce), expected, "{announce:?}");
        }
    }

    /// AC/MEAS-1, AC/ENG-10: readouts are numbered by every read that
    /// landed, announced or not, so a number names one read in the session.
    #[test]
    fn readout_numbers_count_every_landed_read_even_unheard() {
        let mut run = Run::open(Announcements::default(), None);
        run.gpu_read(0);
        let (subscriber, mut events) = subscription(64);
        run.route(TrackerMessage::Subscribe(subscriber), 500);
        let start = TrackerCommand::Start {
            id: SpanId::new(1),
            name: "work".to_owned(),
            parent: None,
            sources: SourceSelection::All,
            weigh: None,
            at: at(1_000),
        };
        run.command(start, 1_000);
        run.gpu_read(1_000);
        run.command(TrackerCommand::Mark { id: SpanId::new(1), work: Work::default(), at: at(1_500) }, 1_500);
        run.gpu_read(1_500);

        let numbers: Vec<ReadoutId> = received(&mut events)
            .into_iter()
            .filter_map(|event| match event {
                TrackerEvent::ReadoutLanded { readout, .. } => Some(readout),
                _ => None,
            })
            .collect();
        assert_eq!(numbers, vec![ReadoutId(2), ReadoutId(3)], "the opening read, unheard, was the first");
    }

    /// AC/ENG-26: a second finish while finishing waits for the same report,
    /// one `SessionEnded` is sent, and a finish after the end gets it too.
    #[test]
    fn a_second_finish_while_finishing_gets_the_same_report() {
        let (subscriber, mut events) = subscription(64);
        let mut run = Run::open(Announcements::default(), Some(subscriber));
        run.gpu_read(0);

        let mut first = run.finish(2_000);
        let mut second = run.finish(2_100);
        assert!(!run.state.is_done(), "the final cut's read is out");
        assert!(first.try_recv().is_err() && second.try_recv().is_err(), "both wait for the report");

        run.gpu_read(2_000);
        assert!(run.state.is_done());
        let first = first.try_recv().expect("answered").expect("a report");
        let second = second.try_recv().expect("answered").expect("a report");
        let mut late = run.finish(3_000);
        let late = late.try_recv().expect("answered at once").expect("the report");
        for report in [&second, &late] {
            assert_eq!(report.total, first.total);
            assert_eq!(report.duration, first.duration);
            assert_eq!(report.samples, first.samples);
        }
        assert_eq!(first.duration, Duration::from_secs(2), "the first finish's cut ends it");

        let ended = received(&mut events).iter().filter(|e| matches!(e, TrackerEvent::SessionEnded { .. })).count();
        assert_eq!(ended, 1, "one SessionEnded");
    }
}
