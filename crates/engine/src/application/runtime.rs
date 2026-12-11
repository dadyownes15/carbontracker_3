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
