//! The forwarder: a thread that takes the engine's events, projects each
//! item, and passes it on to the writer. It does no I/O and never touches
//! Python, so it never falls behind the engine's bounded queue.

use std::sync::Arc;
use std::thread;
use std::time::Instant;

use carbontracker::{Subscription, SubscriptionEnded, TrackerEvent};
use tokio::sync::{mpsc, oneshot};

use crate::application::view::View;
use crate::application::writer::WriterHandle;
use crate::domain::item::{Item, Outcome, Started};
use crate::ports::Projection;

struct Finish {
    outcome: Outcome,
    done: oneshot::Sender<()>,
}

/// Gives the forwarder the frontend's own items, and tells it how the run
/// ended.
pub(crate) struct ForwarderHandle {
    finish: oneshot::Sender<Finish>,
    items: mpsc::UnboundedSender<Item>,
}

impl ForwarderHandle {
    pub fn new<P: Projection>(
        started: Arc<Started>,
        warnings: Vec<String>,
        view: View<P>,
        events: Subscription,
        writer: WriterHandle,
        started_written: oneshot::Sender<()>,
    ) -> Self {
        let (finish, finished) = oneshot::channel();
        let (items, from_frontend) = mpsc::unbounded_channel();
        let actor = ForwarderActor {
            events,
            items: from_frontend,
            finished: Some(finished),
            view,
            writer,
        };
        thread::Builder::new()
            .name("carbontracker-forwarder".to_owned())
            .spawn(move || run_forwarder(actor, started, warnings, started_written))
            .expect("a thread can be spawned");
        Self { finish, items }
    }

    /// Passes on an item the frontend made, such as an external measurement:
    /// after the items sent before it, and before how the run ended. Never
    /// waits.
    pub fn item(&self, item: Item) {
        let _ = self.items.send(item);
    }

    /// Sends how the run ended; the receiver answers once everything is
    /// written.
    pub fn finish(self, outcome: Outcome) -> oneshot::Receiver<()> {
        let (done, written) = oneshot::channel();
        let _ = self.finish.send(Finish { outcome, done });
        written
    }
}

/// Generic over the projection; [ForwarderHandle] is not.
struct ForwarderActor<P: Projection> {
    events: Subscription,
    /// The frontend's own items.
    items: mpsc::UnboundedReceiver<Item>,
    finished: Option<oneshot::Receiver<Finish>>,
    view: View<P>,
    /// The only one: the writer stops once it is dropped or closed.
    writer: WriterHandle,
}

impl<P: Projection> ForwarderActor<P> {
    /// Projects one item, then passes on the blocks it returned and the item.
    fn forward(&self, item: Item) {
        let blocks = self.view.lock().project(&item);
        for block in blocks {
            self.writer.item(Item::Block(Arc::from(block)));
        }
        self.writer.item(item);
    }

    /// Wakes the projection, then passes on the blocks it returned.
    fn wake(&self) {
        let blocks = self.view.lock().wake();
        for block in blocks {
            self.writer.item(Item::Block(Arc::from(block)));
        }
    }

    /// The next of the frontend's items or the engine's events, or a wake
    /// once the projection asked for one.
    fn next(&mut self, clock: &tokio::runtime::Runtime) -> Next {
        let wake_at: Option<Instant> = self.view.lock().wake_at();
        let (events, items) = (&mut self.events, &mut self.items);
        clock.block_on(async move {
            let wake = async {
                match wake_at {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                Some(item) = items.recv() => Next::Item(item),
                event = events.recv() => Next::Event(event),
                () = wake => Next::Wake,
            }
        })
    }

    /// Passes on the frontend's items still waiting.
    fn drain(&mut self) {
        while let Ok(item) = self.items.try_recv() {
            self.forward(item);
        }
    }
}

enum Next {
    Item(Item),
    Event(Result<TrackerEvent, SubscriptionEnded>),
    Wake,
}

/// The run's start and its warnings, its events, how it ended, then closes
/// the writer. `started_written` answers once the start and its warnings
/// reach every sink.
fn run_forwarder<P: Projection>(
    mut actor: ForwarderActor<P>,
    started: Arc<Started>,
    warnings: Vec<String>,
    started_written: oneshot::Sender<()>,
) {
    actor.forward(Item::Started(started));
    for warning in warnings {
        actor.forward(Item::Warning(warning));
    }
    actor.writer.written(started_written);

    // The engine's events, until the session ends or the engine stops,
    // waking the projection when it asks.
    let clock = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a runtime can be built");
    let ended = loop {
        match actor.next(&clock) {
            Next::Wake => actor.wake(),
            Next::Item(item) => actor.forward(item),
            Next::Event(Ok(event @ TrackerEvent::SessionEnded { .. })) => break Some(event),
            Next::Event(Ok(event)) => actor.forward(Item::Event(event)),
            Next::Event(Err(SubscriptionEnded::CutOff)) => {
                actor.forward(Item::Gap);
                break None;
            }
            Next::Event(Err(SubscriptionEnded::Closed)) => break None,
        }
    };
    // The frontend sent these before it finished the run: they belong
    // before its outcome and the session's end.
    actor.drain();

    // How the run ended: sent before the engine finished, so it's here
    // already. An error means the RunHandle was dropped without finish.
    let finish = actor
        .finished
        .take()
        .and_then(|finished| finished.blocking_recv().ok());
    if let Some(Finish { outcome, .. }) = &finish {
        actor.forward(Item::Outcome(*outcome));
    }
    if let Some(event) = ended {
        actor.forward(Item::Event(event));
    }

    match finish {
        Some(Finish { done, .. }) => actor.writer.close(done),
        None => drop(actor.writer),
    }
}
