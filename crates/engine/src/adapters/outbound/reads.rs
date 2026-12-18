//! [ProviderReads]: runs each provider's blocking `read` on a thread the
//! runtime lends it, one read of a provider at a time, and hands the provider
//! back when it returns (AC/MEAS-30). The tracker thread never runs provider
//! code: not a read, and not a drop.

use std::collections::HashMap;
use std::time::Instant;

use tokio::task::{Id, JoinSet};

use crate::domain::ProviderId;
use crate::ports::outbound::Provider;
use crate::state::{ReadOutcome, ReadResult};

pub(crate) struct ProviderReads {
    /// Providers not being read.
    idle: HashMap<ProviderId, Box<dyn Provider>>,
    /// Reads under way. Each hands its provider back with what it read.
    in_flight: JoinSet<(Box<dyn Provider>, ReadResult)>,
    /// Which provider each read under way is reading, so a panic can be named.
    reading: HashMap<Id, ProviderId>,
}

impl ProviderReads {
    pub(crate) fn new(providers: HashMap<ProviderId, Box<dyn Provider>>) -> Self {
        Self { idle: providers, in_flight: JoinSet::new(), reading: HashMap::new() }
    }

    /// Start reading `provider`. Nothing happens if it is being read already,
    /// or was dropped after a panic.
    pub(crate) fn start(&mut self, provider: ProviderId) {
        let Some(mut reader) = self.idle.remove(&provider) else { return };
        let read = self.in_flight.spawn_blocking(move || {
            let outcome = ReadOutcome::Read(reader.read());
            // Stamped where it returned: lateness is judged on this (AC/MEAS-98).
            let returned_at = Instant::now();
            (reader, ReadResult { provider, returned_at, outcome })
        });
        self.reading.insert(read.id(), provider);
    }

    /// Whether a read is under way.
    pub(crate) fn is_reading(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// The next read to come back. A read that panicked comes back as
    /// [ReadOutcome::Panicked]; its provider was dropped with the panic, on
    /// its own thread. Pending while nothing is being read. Cancel safe.
    pub(crate) async fn next_returned(&mut self) -> Option<ReadResult> {
        loop {
            match self.in_flight.join_next_with_id().await? {
                Ok((id, (reader, result))) => {
                    self.reading.remove(&id);
                    self.idle.insert(result.provider, reader);
                    return Some(result);
                }
                Err(error) => {
                    let Some(provider) = self.reading.remove(&error.id()) else { continue };
                    if !error.is_panic() {
                        continue;
                    }
                    let panic = error.into_panic();
                    let message = panic
                        .downcast_ref::<&str>()
                        .map(|message| (*message).to_owned())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "a read panicked".to_owned());
                    return Some(ReadResult { provider, returned_at: Instant::now(), outcome: ReadOutcome::Panicked(message) });
                }
            }
        }
    }

    /// The session ended: drop every idle provider off this thread, and let
    /// reads still under way drop theirs when they return (AC/MEAS-60).
    pub(crate) fn abandon_all(self) {
        let Self { idle, in_flight, .. } = self;
        // Dropping the set detaches the blocking reads; each drops its
        // provider on its own thread when it returns.
        drop(in_flight);
        if !idle.is_empty() {
            let _ = std::thread::Builder::new()
                .name("carbontracker-drop".to_owned())
                .spawn(move || drop(idle));
        }
    }
}
