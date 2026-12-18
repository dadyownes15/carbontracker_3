//! [start] and [RunHandle]: a run's lifecycle, and a frontend's only way
//! into the engine.

use std::sync::{Arc, Mutex};

use carbontracker::{
    ConfigError, SessionReport, SourceSelection, SpanId, Subscription,
    TrackerConfig, Work, TrackerError, TrackerHandle, TrackerQuery, WeakTrackerHandle,
};
use carbontracker_providers::{
    Forecaster, KeyedService, ProbeConfig, ProbeConfigError, ProviderRegistry, Resolution,
};

use crate::application::forwarder::ForwarderHandle;
use crate::application::view::View;
use crate::application::writer::WriterHandle;
use crate::domain::encode;
use carbontracker_providers::{Estimator, EstimatorId};

use crate::domain::external::{EnergyFrom, ExternalError, IntensityGiven, Ledger, Measurement, Totals};
use crate::domain::item::{ForecastSource, Item, Outcome, Started};
use crate::domain::{presentation, record};
use crate::ports::Projection;
use crate::ports::Sink;
use tokio::sync::oneshot;

/// The carbontracker version, written into each record.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What a run needs from its frontend.
pub struct RunConfig {
    pub probe: ProbeConfig,
    pub tracker: TrackerConfig,
    /// The record's `frontend`.
    pub frontend: record::Frontend,
    /// The project the run belongs to; checked with [check_project](crate::check_project).
    pub project: Option<String>,
    /// The run's name, for people.
    pub name: Option<String>,
    /// The command line the record names, as the frontend wants it shown:
    /// with no key in it.
    pub command: Vec<String>,
    /// Everything the run writes to, in this order.
    pub sinks: Vec<Box<dyn Sink>>,
}

/// Why a run couldn't start or finish.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(transparent)]
    Probe(#[from] ProbeConfigError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Tracker(#[from] TrackerError),
    #[error("cannot probe: {0}")]
    Io(#[from] std::io::Error),
}

/// Starts a run: probes, starts the engine, and the threads that project and
/// write what it does. Blocks until the run has started. Everything from the
/// first probe step on reaches `config.sinks`; if starting fails, they say
/// why before this returns.
///
/// `projection` builds the run's projection once the engine is up, from a
/// handle on it that never keeps it running, and the run's [Forecaster]: a
/// projection that wants the forecast asks it, through
/// [LatestForecast](crate::LatestForecast). `|_, _| ()` for none.
///
/// # Errors
///
/// An invalid configuration, or an engine that couldn't start.
pub fn start<P: Projection>(
    config: RunConfig,
    projection: impl FnOnce(&WeakTrackerHandle, &Forecaster) -> P,
) -> Result<RunHandle<P>, RunError> {
    let RunConfig {
        probe,
        tracker,
        frontend,
        project,
        name,
        command,
        sinks,
    } = config;
    let writer = WriterHandle::new(sinks);
    match begin(probe, tracker, frontend, project, name, command, &writer) {
        Ok((engine, forecaster, mut started, events, warnings)) => {
            let projection = projection(&engine.downgrade(), &forecaster);
            projection.describe(&mut started.header);
            let started = Arc::new(started);
            let view = View::new(projection);
            let (started_written, written) = oneshot::channel();
            let forwarder = ForwarderHandle::new(
                Arc::clone(&started),
                warnings,
                view.clone(),
                events,
                writer,
                started_written,
            );
            // A frontend starts its work only after what is measured is printed.
            let _ = written.blocking_recv();
            Ok(RunHandle {
                engine,
                forwarder,
                view,
                started,
                external: Mutex::default(),
            })
        }
        Err(error) => {
            writer.item(Item::Error(error.to_string()));
            writer.close_and_wait();
            Err(error)
        }
    }
}

/// Probes, builds the record's header and the warnings to print after it,
/// and starts the engine, subscribed before any span exists.
fn begin(
    probe: ProbeConfig,
    tracker: TrackerConfig,
    frontend: record::Frontend,
    project: Option<String>,
    name: Option<String>,
    command: Vec<String>,
    writer: &WriterHandle,
) -> Result<(TrackerHandle, Forecaster, Started, Subscription, Vec<String>), RunError> {
    let components = encode::components(&probe.measure);
    let keyed = probe.grid.api_keys.contains_key(&KeyedService::ElectricityMaps);
    let registry = ProviderRegistry::new(probe)?;
    // Some probes are network calls: a runtime that lives only for the probe.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let resolution = runtime.block_on(registry.probe_with(|step| writer.item(Item::Probing(step))));
    drop(runtime);

    let header = record::Header {
        format: record::FORMAT,
        carbontracker: VERSION.to_owned(),
        frontend,
        command,
        config: record::Config {
            interval_s: tracker.readout_interval.as_secs_f64(),
            pue: tracker.pue.get(),
            components,
            location: encode::location(resolution.location()),
        },
        epochs: None,
        project,
        name,
    };
    let assumed = (!header.config.global()).then(|| presentation::assumed_grid(resolution.location(), keyed));
    let warnings = presentation::start_warnings(resolution.sources(), assumed.as_deref());
    let probe = encode::probe(&resolution);
    let served_by = resolution
        .sources()
        .filter_map(|(id, _)| Some((id, resolution.served_by(id)?)))
        .collect();
    let cooldowns = resolution
        .sources()
        .filter_map(|(id, _)| Some((id, resolution.cooldown(id)?)))
        .collect();
    let fetch_timeout = tracker.fetch.timeout;

    let (sources, forecaster) = Resolution::resolve(resolution);
    let forecast = ForecastSource {
        location: forecaster.location().cloned(),
        horizon: forecaster.horizon(),
        fidelity: forecaster.fidelity(),
        served_by: forecaster.served_by(),
    };
    // Subscribed before the engine reads, so the record holds the opening readouts.
    let (engine, events) = carbontracker::start_subscribed(sources, tracker)?;
    let (reply, answer) = oneshot::channel();
    engine.query(TrackerQuery::Catalog { reply });
    let catalog = answer.blocking_recv().map_err(|_| TrackerError::Closed)??;
    Ok((
        engine,
        forecaster,
        Started {
            header,
            probe,
            catalog,
            served_by,
            cooldowns,
            fetch_timeout,
            forecast: Some(forecast),
        },
        events,
        warnings,
    ))
}

/// A running run. Span calls go straight to the engine and never wait;
/// [RunHandle::finish] ends the run once everything is written.
pub struct RunHandle<P: Projection = ()> {
    engine: TrackerHandle,
    forwarder: ForwarderHandle,
    view: View<P>,
    started: Arc<Started>,
    /// The external sources and the session's external sums.
    external: Mutex<Ledger>,
}

/// Where an external measurement was made.
#[derive(Debug, Clone, PartialEq)]
pub enum ExternalAt {
    /// A source declared with [RunHandle::external_source], by its id.
    Source(u32),
    /// A label, declaring its source on the spot.
    Label {
        label: String,
        intensity: Option<IntensityGiven>,
        energy: EnergyFrom,
    },
}

impl<P: Projection> RunHandle<P> {
    /// Opens a span under `parent`, or at the top level, billing `selection`.
    pub fn start_span(&self, name: &str, parent: Option<SpanId>, selection: SourceSelection) -> SpanId {
        self.engine.start_span(name, parent, selection)
    }

    /// Reports work done so far on an open span.
    pub fn mark(&self, span: SpanId, work: Work) {
        self.engine.mark(span, work);
    }

    /// Closes a span, reporting the work it did.
    pub fn stop_span(&self, span: SpanId, work: Work) {
        self.engine.stop_span(span, work);
    }

    /// Declares an external source, or finds the one `label` already names;
    /// returns its id. Cuts nothing and never waits.
    ///
    /// # Errors
    ///
    /// As [Ledger::declare]: nothing is written.
    pub fn external_source(
        &self,
        label: &str,
        intensity: Option<IntensityGiven>,
        energy: EnergyFrom,
    ) -> Result<u32, ExternalError> {
        let mut ledger = self.external.lock().expect("not poisoned");
        let declared = ledger.declare(label, intensity, energy)?;
        self.declared(declared.new, declared.warnings);
        Ok(declared.id)
    }

    /// Records usage at an external source, billed to `span`, or to the
    /// session for `None`. The span may be open or closed. Cuts nothing,
    /// asks no provider and never waits.
    ///
    /// # Errors
    ///
    /// As [Ledger::declare_for] and [Ledger::record]: nothing is written.
    pub fn external(&self, at: ExternalAt, span: Option<SpanId>, measurement: Measurement) -> Result<(), ExternalError> {
        let mut ledger = self.external.lock().expect("not poisoned");
        let (id, declared) = match at {
            ExternalAt::Source(id) => (id, None),
            ExternalAt::Label { label, intensity, energy } => {
                let declared = ledger.declare_for(&label, intensity, energy)?;
                (declared.id, Some(declared))
            }
        };
        let recorded = ledger.record(id, span, chrono::Utc::now(), measurement)?;
        // Under the lock, so a source's line comes before its measurements.
        if let Some(declared) = declared {
            self.declared(declared.new, declared.warnings);
        }
        self.forwarder.item(Item::External(Arc::new(recorded.entry)));
        for warning in recorded.warnings {
            self.forwarder.item(Item::Warning(warning));
        }
        Ok(())
    }

    /// The id of the estimator `name` at `version`, or of its greatest
    /// version when `version` is `None`.
    ///
    /// # Errors
    ///
    /// No such estimator.
    pub fn estimator(&self, name: &str, version: Option<&str>) -> Result<EstimatorId, ExternalError> {
        self.external.lock().expect("not poisoned").estimator(name, version)
    }

    /// Adds a caller's estimator for this run; returns its id.
    ///
    /// # Errors
    ///
    /// Its id is already an estimator's.
    pub fn add_estimator(&self, estimator: Arc<dyn Estimator>) -> Result<EstimatorId, ExternalError> {
        self.external.lock().expect("not poisoned").add_estimator(estimator)
    }

    /// The estimators this run can name, with the input type each takes.
    pub fn estimators(&self) -> Vec<(EstimatorId, &'static str)> {
        self.external.lock().expect("not poisoned").estimators().list()
    }

    /// The session's external usage so far.
    pub fn external_totals(&self) -> Totals {
        self.external.lock().expect("not poisoned").totals().clone()
    }

    fn declared(&self, new: Option<crate::domain::external::ExternalSource>, warnings: Vec<String>) {
        if let Some(source) = new {
            self.forwarder.item(Item::ExternalSource(Arc::new(source)));
        }
        for warning in warnings {
            self.forwarder.item(Item::Warning(warning));
        }
    }

    /// The projection, readable at any time.
    pub fn view(&self) -> &View<P> {
        &self.view
    }

    /// What the run started with: its header, the probe and the catalog.
    pub fn started(&self) -> &Started {
        &self.started
    }

    /// Ends the run: says how it ended, finishes the engine, and returns once
    /// every sink has written everything. Returns the session and the view,
    /// which still reads the projection's final state.
    ///
    /// # Errors
    ///
    /// If the engine stopped before it could report the session.
    pub fn finish(self, outcome: Outcome) -> Result<(SessionReport, View<P>), RunError> {
        // Before the engine finishes, so the outcome comes before the session.
        let written = self.forwarder.finish(outcome);
        let report = futures::executor::block_on(self.engine.finish());
        let _ = written.blocking_recv();
        Ok((report?, self.view))
    }
}
