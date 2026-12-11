//! [start]: the composition root. Wires the sources a registry made, the
//! meter that reads them and the tracker, on a thread of their own.

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc;

use crate::adapters::inbound::handle::TrackerHandle;
use crate::adapters::outbound::system_clock::SystemClock;
use crate::adapters::outbound::reads::ProviderReads;
use crate::application::runtime::{Shell, run_tracker};
use crate::config::{ConfigError, TrackerConfig};
use crate::ports::outbound::Clock;
use crate::application::subscribers::{DEFAULT_CAPACITY, Subscriber, Subscription, subscription};
use crate::sources::Sources;
use crate::state::TrackerState;

/// Start a tracker over `sources`, and return its handle. Never probes:
/// a provider registry made `sources`.
///
/// The tracker gets a thread and a runtime of its own, so it keeps running
/// whatever the caller's thread is doing: a loop that never yields, a
/// single-threaded runtime, or no runtime at all. It stops once the session
/// is finished or every handle is dropped.
///
/// # Errors
///
/// [ConfigError] if `config` is invalid; nothing is started.
pub fn start(sources: Sources, config: TrackerConfig) -> Result<TrackerHandle, ConfigError> {
    config.validate()?;
    start_with(sources, config, Arc::new(SystemClock), None)
}

/// [start], with a subscription taken before the engine reads anything, so
/// it hears every event, the opening readouts included. A subscription taken
/// with [TrackerHandle::subscribe] after [start] can miss those.
///
/// # Errors
///
/// [ConfigError] if `config` is invalid; nothing is started.
pub fn start_subscribed(sources: Sources, config: TrackerConfig) -> Result<(TrackerHandle, Subscription), ConfigError> {
    config.validate()?;
    let (subscriber, subscription) = subscription(DEFAULT_CAPACITY);
    let handle = start_with(sources, config, Arc::new(SystemClock), Some(subscriber))?;
    Ok((handle, subscription))
}

/// [start] with `clock` stamping every cut, and `config` already valid.
/// `subscriber` is added before the engine reads anything.
pub(crate) fn start_with(
    sources: Sources,
    config: TrackerConfig,
    clock: Arc<dyn Clock>,
    subscriber: Option<Subscriber>,
) -> Result<TrackerHandle, ConfigError> {
    let (sender, receiver) = mpsc::unbounded_channel();
    let handle = TrackerHandle::new(sender, Arc::clone(&clock));

    // Each provider's cooldown is asked here, on the caller's thread.
    let (providers, samplers, catalog) = sources.split(&config.fetch, config.readout_interval)?;
    let shell = Shell::new(config.announce, catalog.report(), subscriber);
    let opened_at = clock.now();
    let pue = config.pue;
    std::thread::Builder::new()
        .name("carbontracker".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                // Names the threads reads run on; the tracker keeps its own.
                .thread_name("carbontracker-read")
                .enable_all()
                .build()
                .expect("the tracker's runtime starts");
            runtime.block_on(async move {
                let state = TrackerState::open(catalog, samplers, pue, opened_at, Instant::now());
                run_tracker(state, ProviderReads::new(providers), receiver, shell).await;
            });
            // A read still hung is abandoned, not waited for.
            runtime.shutdown_background();
        })
        .expect("the tracker thread starts");

    Ok(handle)
}
