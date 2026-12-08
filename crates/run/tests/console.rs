//! The [ConsoleSink] through its public seam: scripted items in, the lines it
//! prints out, at each verbosity.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use carbontracker::{
    CatalogReport, Failure, Fidelity, GridLocation, IntensityUnit, Joules, Observation, PowerDomain, PowerScope, ProviderError,
    ProviderId, ReadoutId, ReportWarning, Sample, SampleKind, SessionReport, Skip, SourceDescription, SourceId,
    SourceSelection, SpanId, SpanReport, Timestamp, TrackerError, TrackerEvent, Usage, Work,
};
use carbontracker_run::{Block, ConsoleSink, ForecastSource, Item, Layout, Started, Verbosity, deliver, record};
use common::Shared;

const VERBOSITIES: [Verbosity; 3] = [Verbosity::Quiet, Verbosity::Normal, Verbosity::Everything];

fn nvml() -> SourceId {
    SourceId::new(ProviderId(1), 0)
}

fn world() -> SourceId {
    SourceId::new(ProviderId(2), 0)
}

fn xeon() -> SourceId {
    SourceId::new(ProviderId(5), 0)
}

/// The power sources a report names: the GPU, and a modelled CPU.
fn power_sources() -> HashMap<SourceId, SourceDescription> {
    let device = |name: &str, domain, fidelity| SourceDescription::Power {
        device_name: name.to_owned(),
        domain,
        scope: PowerScope::DeviceTotal,
        sample_kind: SampleKind::Instant,
        fidelity,
    };
    HashMap::from([
        (nvml(), device("NVIDIA A100", PowerDomain::Gpu, Fidelity::Measured)),
        (xeon(), device("Intel Xeon", PowerDomain::Cpu, Fidelity::Modelled)),
    ])
}

/// The intensity a report names: the world-average grid.
fn intensity_sources() -> HashMap<SourceId, SourceDescription> {
    let grid = SourceDescription::Intensity { location: Some(GridLocation::Global), fidelity: Fidelity::Assumed, unit: IntensityUnit::GramsCo2eq };
    HashMap::from([(world(), grid)])
}

/// The thin-coverage warning for the GPU, as printed.
const THIN: &str = "no samples of NVIDIA A100 (gpu) landed inside this span; it was probably shorter than the \
                    sampling interval, so lower the interval or lengthen the span";

fn t(seconds: i64) -> Timestamp {
    chrono::DateTime::from_timestamp(1_761_659_000 + seconds, 0).unwrap()
}

/// A console at `verbosity`, and what it prints.
fn console(verbosity: Verbosity) -> (ConsoleSink, Shared) {
    let out = Shared::default();
    let sink = ConsoleSink::new(out.clone(), verbosity, Layout::Summary { title: "train".to_owned() }, None)
        .with_clock(|| "14:03:12".to_owned());
    (sink, out)
}

/// A start with one GPU, served by NVML, on the world-average grid nobody
/// asked for.
fn started() -> Item {
    started_on(None)
}

/// A start with one GPU, served by NVML, and the world-average grid, with the
/// grid's `location` as recorded.
fn started_on(location: Option<record::Location>) -> Item {
    let mut catalog = CatalogReport::default();
    catalog.sources.insert(nvml(), power_sources()[&nvml()].clone());
    catalog.sources.insert(world(), intensity_sources()[&world()].clone());
    Item::Started(Arc::new(Started {
        header: record::Header {
            format: record::FORMAT,
            carbontracker: "3.0.0".to_owned(),
            frontend: record::Frontend::Python,
            command: Vec::new(),
            config: record::Config { interval_s: 1.0, pue: 1.0, components: None, location },
            epochs: None,
            project: None,
            name: None,
        },
        probe: record::Probe { candidates: Vec::new() },
        catalog,
        served_by: HashMap::from([(nvml(), "nvml"), (world(), "global-average")]),
        cooldowns: HashMap::new(),
        fetch_timeout: Duration::from_secs(10),
        forecast: None,
    }))
}

/// A start with the projected forecast, and the run's `epochs`.
fn started_forecasting(epochs: Option<record::Epochs>) -> Item {
    let Item::Started(started) = started_on(None) else { unreachable!() };
    let mut started = Started::clone(&started);
    started.header.epochs = epochs;
    started.forecast = Some(ForecastSource {
        location: Some(GridLocation::Global),
        horizon: Duration::from_secs(24 * 3600),
        fidelity: Fidelity::Assumed,
        served_by: "projection",
    });
    Item::Started(Arc::new(started))
}

/// AC/OUT-37
#[test]
fn the_forecast_line_prints_only_when_a_prediction_reads_it() {
    let printed = |epochs| {
        let (mut sink, out) = console(Verbosity::Normal);
        deliver(&mut sink, &started_forecasting(epochs)).unwrap();
        out.text()
    };
    let epochs = |before_prediction| Some(record::Epochs { planned: 5, monitor: 5, before_prediction });
    let line = "forecast   fallback   projects the current intensity (projection)";
    assert!(!printed(None).contains("forecast"), "{}", printed(None));
    assert!(!printed(epochs(0)).contains("forecast"), "{}", printed(epochs(0)));
    assert!(printed(epochs(1)).contains(line), "{}", printed(epochs(1)));
}

fn readout(id: usize, observation: Observation) -> Item {
    Item::Event(TrackerEvent::ReadoutLanded {
        readout: ReadoutId(id),
        outcomes: Arc::new(HashMap::from([(nvml(), observation)])),
    })
}

/// NVML's readouts: samples, three failures, then an unchanged and a skipped
/// read.
fn nvml_readouts() -> Vec<Item> {
    let unavailable = || Observation::Failed(Failure::Provider(ProviderError::Unavailable("driver gone".to_owned())));
    vec![
        readout(1, Observation::Samples(vec![Sample::new(t(1), 210.0)])),
        readout(2, unavailable()),
        readout(3, unavailable()),
        readout(4, unavailable()),
        readout(5, Observation::Unchanged),
        readout(6, Observation::Skipped(Skip::Cooldown)),
    ]
}

/// The warning lines in `text`.
fn warnings(text: &str) -> Vec<&str> {
    text.lines().filter(|line| line.contains("WARNING - ")).collect()
}

/// AC/OUT-3, AC/OUT-7, AC/OUT-11, AC/OUT-12, AC/OUT-15, AC/OUT-20, AC/OUT-30
#[test]
fn every_failed_read_is_a_warning_at_every_verbosity_and_nothing_else_is() {
    let mut printed = Vec::new();
    for verbosity in VERBOSITIES {
        let (mut sink, out) = console(verbosity);
        deliver(&mut sink, &started()).unwrap();
        for item in nvml_readouts() {
            deliver(&mut sink, &item).unwrap();
        }
        let text = out.text();
        let warnings: Vec<String> = warnings(&text).into_iter().map(str::to_owned).collect();
        assert_eq!(warnings.len(), 3, "{verbosity:?}: {text}");
        for warning in &warnings {
            assert!(warning.contains("nvml") && warning.contains("unavailable"), "{verbosity:?}: {warning}");
            // What was read, then its provider in one pair of brackets, as check names it.
            assert!(warning.starts_with("CarbonTracker: WARNING - gpu (nvml) was not read: "), "{verbosity:?}: {warning}");
        }
        printed.push(warnings);
    }
    // The same text at every verbosity.
    assert_eq!(printed[0], printed[1]);
    assert_eq!(printed[0], printed[2]);
}

/// AC/OUT-13
#[test]
fn each_failed_read_is_written_before_the_next_readout() {
    let (mut sink, out) = console(Verbosity::Quiet);
    deliver(&mut sink, &started()).unwrap();
    let mut seen = Vec::new();
    for item in nvml_readouts() {
        deliver(&mut sink, &item).unwrap();
        seen.push(warnings(&out.text()).len());
    }
    assert_eq!(seen, [0, 1, 2, 3, 3, 3]);
}

/// AC/OUT-25
#[test]
fn a_refused_command_is_a_warning_naming_the_span() {
    let inner = SpanId::new(2);
    for verbosity in VERBOSITIES {
        let (mut sink, out) = console(verbosity);
        deliver(&mut sink, &started()).unwrap();
        let events = [
            TrackerEvent::SpanStarted {
                span: inner,
                name: "inner".to_owned(),
                parent: None,
                selection: SourceSelection::All,
                at: t(1),
            },
            TrackerEvent::SpanStopped { span: inner, work: Work::default(), at: t(2) },
            TrackerEvent::CommandRefused { span: inner, error: TrackerError::AlreadyClosed(inner) },
        ];
        for event in events {
            deliver(&mut sink, &Item::Event(event)).unwrap();
        }
        let text = out.text();
        let [warning] = warnings(&text)[..] else { panic!("{verbosity:?}: {text}") };
        assert!(warning.contains("inner") && warning.contains("refused"), "{verbosity:?}: {warning}");
    }
}

/// AC/OUT-2, AC/OUT-11, AC/OUT-23
#[test]
fn errors_and_lost_events_print_at_quiet() {
    let (mut sink, out) = console(Verbosity::Quiet);
    deliver(&mut sink, &started()).unwrap();
    deliver(&mut sink, &Item::Gap).unwrap();
    deliver(&mut sink, &Item::Error("the engine stopped".to_owned())).unwrap();
    assert_eq!(
        out.text(),
        "CarbonTracker: WARNING - events were lost here: the record is incomplete\n\
         CarbonTracker: ERROR - the engine stopped\n"
    );
}

/// A session that ended with `warnings`.
fn ended(warnings: Vec<ReportWarning>) -> Item {
    let none = Usage { energy: Joules::new(0.0).unwrap(), emissions: None };
    Item::Event(TrackerEvent::SessionEnded {
        report: Arc::new(SessionReport {
            per_source: HashMap::new(),
            sources: power_sources(),
            total: none,
            claimed: none,
            unclaimed: none,
            intensities: intensity_sources(),
            duration: Duration::from_secs(1),
            samples: HashMap::new(),
            warnings,
        }),
    })
}

/// AC/OUT-21, AC/OUT-35
#[test]
fn an_estimate_leaves_out_the_world_average_only_when_it_was_asked_for() {
    let estimated = || {
        ended(vec![ReportWarning::Estimated { sources: vec![world(), xeon()] }])
    };
    let printed = |location| {
        let (mut sink, out) = console(Verbosity::Quiet);
        deliver(&mut sink, &started_on(location)).unwrap();
        deliver(&mut sink, &estimated()).unwrap();
        out.text()
    };
    let prefix = "CarbonTracker: WARNING - part of this total is an estimate, not measured on this machine: ";
    assert_eq!(printed(None), format!("{prefix}assumed world-average grid, modelled Intel Xeon (cpu)\n"));
    let global = Some(record::Location::Stated(record::Grid::Global));
    assert_eq!(printed(global), format!("{prefix}modelled Intel Xeon (cpu)\n"));
}

/// The span `epoch` settled with `warnings`.
fn settled(warnings: Vec<ReportWarning>) -> Item {
    settled_as("epoch", warnings)
}

/// The span `name` settled with `warnings`.
fn settled_as(name: &str, warnings: Vec<ReportWarning>) -> Item {
    let none = Usage { energy: Joules::new(0.0).unwrap(), emissions: None };
    Item::Event(TrackerEvent::SpanSettled {
        report: Arc::new(SpanReport {
            span_id: SpanId::new(1),
            span_name: name.to_owned(),
            per_source: HashMap::new(),
            sources: power_sources(),
            total: none,
            exclusive: none,
            intensities: intensity_sources(),
            duration: Duration::from_secs(1),
            samples: HashMap::new(),
            warnings,
            selection: SourceSelection::All,
        }),
    })
}

/// AC/OUT-11, AC/OUT-12, AC/OUT-33
#[test]
fn a_span_reports_warning_names_the_span_at_every_verbosity() {
    let thin = ReportWarning::ThinCoverage { samples: 0, sources: vec![nvml()] };
    let expected = format!("CarbonTracker: WARNING - epoch: {THIN}");
    for verbosity in VERBOSITIES {
        let (mut sink, out) = console(verbosity);
        deliver(&mut sink, &started()).unwrap();
        deliver(&mut sink, &settled(vec![thin.clone()])).unwrap();
        let text = out.text();
        assert_eq!(warnings(&text), [expected.as_str()], "{verbosity:?}: {text}");
    }
}

/// AC/OUT-36
#[test]
fn a_session_warning_a_span_already_printed_prints_once() {
    let thin = ReportWarning::ThinCoverage { samples: 0, sources: vec![nvml()] };
    let (mut sink, out) = console(Verbosity::Quiet);
    deliver(&mut sink, &started()).unwrap();
    deliver(&mut sink, &settled_as("train", vec![thin.clone()])).unwrap();
    deliver(&mut sink, &ended(vec![thin.clone()])).unwrap();
    assert_eq!(out.text(), format!("CarbonTracker: WARNING - train: {THIN}\n"));
}

/// AC/OUT-36
#[test]
fn a_span_reports_warning_prints_once_per_run() {
    let thin = ReportWarning::ThinCoverage { samples: 0, sources: vec![nvml()] };
    let (mut sink, out) = console(Verbosity::Quiet);
    deliver(&mut sink, &started()).unwrap();
    for name in ["epoch", "epoch", "epoch", "eval"] {
        deliver(&mut sink, &settled_as(name, vec![thin.clone()])).unwrap();
    }
    assert_eq!(
        out.text(),
        format!("CarbonTracker: WARNING - epoch: {THIN}\nCarbonTracker: WARNING - eval: {THIN}\n")
    );
}

/// AC/OUT-35
#[test]
fn a_span_reports_estimate_leaves_out_an_asked_for_world_average() {
    let estimated = ReportWarning::Estimated { sources: vec![world()] };
    let (mut sink, out) = console(Verbosity::Quiet);
    deliver(&mut sink, &started_on(Some(record::Location::Stated(record::Grid::Global)))).unwrap();
    deliver(&mut sink, &settled(vec![estimated])).unwrap();
    assert_eq!(out.text(), "");
}

/// A block with one line and one warning.
#[derive(Debug)]
struct Warned;

impl Block for Warned {
    fn lines(&self, _: &Layout) -> Vec<String> {
        vec!["a block".to_owned()]
    }
    fn warnings(&self) -> Vec<String> {
        vec!["the block rests on one epoch".to_owned()]
    }
}

/// AC/OUT-28, AC/OUT-34
#[test]
fn a_blocks_warnings_print_without_the_block_at_quiet() {
    for verbosity in VERBOSITIES {
        let (mut sink, out) = console(verbosity);
        deliver(&mut sink, &started()).unwrap();
        deliver(&mut sink, &Item::Block(Arc::new(Warned))).unwrap();
        let text = out.text();
        assert_eq!(warnings(&text), ["CarbonTracker: WARNING - the block rests on one epoch"], "{verbosity:?}: {text}");
        assert_eq!(text.contains("a block"), verbosity != Verbosity::Quiet, "{verbosity:?}: {text}");
    }
}

/// A run on a grid whose figures count `unit`, served by `provider`: its
/// start, a reading of the grid, a settled epoch and the session's end, each
/// with emissions.
fn run_counting(provider: &'static str, unit: IntensityUnit) -> Vec<Item> {
    let grid = SourceId::new(ProviderId(7), 0);
    let dk1 = SourceDescription::Intensity {
        location: Some(GridLocation::Zone { zone_id: "DK-DK1".to_owned() }),
        fidelity: Fidelity::Measured,
        unit,
    };
    let Item::Started(started) = started_on(None) else { unreachable!() };
    let mut started = Started::clone(&started);
    started.catalog.sources.remove(&world());
    started.catalog.sources.insert(grid, dk1.clone());
    started.served_by = HashMap::from([(nvml(), "nvml"), (grid, provider)]);
    let usage = Usage { energy: Joules::new(36_000.0).unwrap(), emissions: Some(carbontracker::Grams::new(1.5).unwrap()) };
    let intensities = HashMap::from([(grid, dk1)]);
    vec![
        Item::Started(Arc::new(started)),
        Item::Event(TrackerEvent::ReadoutLanded {
            readout: ReadoutId(1),
            outcomes: Arc::new(HashMap::from([(grid, Observation::Samples(vec![Sample::new(t(1), 150.0)]))])),
        }),
        Item::Event(TrackerEvent::SpanSettled {
            report: Arc::new(SpanReport {
                span_id: SpanId::new(1),
                span_name: "epoch".to_owned(),
                per_source: HashMap::new(),
                sources: power_sources(),
                total: usage,
                exclusive: usage,
                intensities: intensities.clone(),
                duration: Duration::from_secs(1),
                samples: HashMap::new(),
                warnings: Vec::new(),
                selection: SourceSelection::All,
            }),
        }),
        Item::Event(TrackerEvent::SessionEnded {
            report: Arc::new(SessionReport {
                per_source: HashMap::new(),
                sources: power_sources(),
                total: usage,
                claimed: usage,
                unclaimed: Usage { energy: Joules::new(0.0).unwrap(), emissions: None },
                intensities,
                duration: Duration::from_secs(1),
                samples: HashMap::new(),
                warnings: Vec::new(),
            }),
        }),
    ]
}

/// AC/OUT-39: the reading, the settled span and the summary say what the
/// grams count, as the grid's publisher states it; none hard-codes CO2eq.
#[test]
fn every_figure_names_its_intensitys_unit() {
    let printed = |provider, unit| {
        let (mut sink, out) = console(Verbosity::Everything);
        for item in run_counting(provider, unit) {
            deliver(&mut sink, &item).unwrap();
        }
        out.text()
    };

    let energinet = printed("energinet", IntensityUnit::GramsCo2);
    for expected in ["grid DK-DK1 150 gCO2/kWh", "epoch settled: 0:00:01, 0.0100 kWh, 1.50 gCO2\n", "Intensity:  150 gCO2/kWh (average)", "CO2:        1.50 g"] {
        assert!(energinet.contains(expected), "{expected:?} in {energinet}");
    }
    assert!(!energinet.contains("CO2eq"), "{energinet}");
    assert!(!energinet.contains("equivalent to"), "the equivalents are in CO2eq: {energinet}");

    let electricity_maps = printed("electricity-maps", IntensityUnit::GramsCo2eq);
    for expected in ["grid DK-DK1 150 gCO2eq/kWh", "1.50 gCO2eq\n", "Intensity:  150 gCO2eq/kWh (average)", "CO2eq:      1.50 g"] {
        assert!(electricity_maps.contains(expected), "{expected:?} in {electricity_maps}");
    }

    let stated = printed("static", IntensityUnit::Unstated);
    for expected in ["grid DK-DK1 150 g/kWh", "1.50 g\n", "Intensity:  150 g/kWh (average)", "Emissions:  1.50 g"] {
        assert!(stated.contains(expected), "{expected:?} in {stated}");
    }
    assert!(!stated.contains("CO2"), "{stated}");
}
