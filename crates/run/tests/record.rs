//! The record format, through its public seam: what [JsonlSink] writes and
//! [record::read] reads.
//!
//! Each format has one golden, `fixtures/records/v<N>/golden.jsonl`, written
//! by a realistic run in that format. Every release reads every one of them.
//! The current format's golden is what this release writes for a fixed run;
//! when that changes on purpose before the format is released, rewrite it
//! with `CARBONTRACKER_BLESS=1 cargo test`. A released format's golden is
//! frozen: a change to what is written is a new format, with a golden of its
//! own.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use carbontracker::{
    Failure, Skip, CatalogReport, Fidelity, Grams, GridLocation, SampleKind, Joules, Observation, PowerDomain,
    PowerScope, ProviderError, ProviderId, ReadoutId, ReportWarning, Sample, SessionReport,
    SourceDescription, SourceId, SourceSelection, SpanId, SpanReport, Timestamp, TrackerError,
    TrackerEvent, Usage, Work,
};
use carbontracker_run::record;
use carbontracker_run::domain::external::Ledger;
use carbontracker_run::{
    EnergyEstimate, EnergyFrom, Estimator, EstimatorId, Inputs, IntensityGiven, JsonlSink, Measurement, Outcome, Sink,
    Started, Tokens,
};

/// An estimator for the golden: 1 Wh per thousand output tokens, ±50%.
struct PerOutputToken;

impl Estimator for PerOutputToken {
    fn id(&self) -> &EstimatorId {
        static ID: std::sync::LazyLock<EstimatorId> =
            std::sync::LazyLock::new(|| EstimatorId { name: "per-output-token".into(), version: "1".into() });
        &ID
    }

    fn input_type(&self) -> &'static str {
        Tokens::INPUT_TYPE
    }

    #[allow(clippy::cast_precision_loss)]
    fn estimate(&self, _: &str, inputs: &dyn Inputs) -> EnergyEstimate {
        let tokens = inputs.as_any().downcast_ref::<Tokens>().expect("the ledger checked the type");
        let kwh = tokens.output as f64 / 1_000_000.0;
        EnergyEstimate::Energy { kwh, range: Some((kwh * 0.5, kwh * 1.5)) }
    }
}
use chrono::{DateTime, TimeDelta};
use carbontracker::IntensityUnit;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/records");

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn t(seconds: i64) -> Timestamp {
    DateTime::from_timestamp(1_761_379_923, 0).unwrap() + TimeDelta::seconds(seconds)
}

fn cpu() -> SourceId {
    SourceId::new(ProviderId(3), 0)
}

fn grid() -> SourceId {
    SourceId::new(ProviderId(7), 0)
}

/// Paired with [north].
fn gpu() -> SourceId {
    SourceId::new(ProviderId(4), 0)
}

fn north() -> SourceId {
    SourceId::new(ProviderId(8), 0)
}

/// Paired with no intensity source.
fn ram() -> SourceId {
    SourceId::new(ProviderId(5), 0)
}

fn unbilled(kwh: f64) -> Usage {
    Usage {
        energy: Joules::new(kwh * 3_600_000.0).unwrap(),
        emissions: None,
    }
}

fn power(device: &str, domain: PowerDomain) -> SourceDescription {
    SourceDescription::Power {
        device_name: device.to_owned(),
        domain,
        scope: PowerScope::DeviceTotal,
        sample_kind: SampleKind::Instant,
        fidelity: Fidelity::Measured,
    }
}

fn usage(kwh: f64, grams: f64) -> Usage {
    Usage {
        energy: Joules::new(kwh * 3_600_000.0).unwrap(),
        emissions: Some(Grams::new(grams).unwrap()),
    }
}

fn catalog() -> CatalogReport {
    let mut catalog = CatalogReport::default();
    catalog.sources.insert(cpu(), power("Apple M2 Pro", PowerDomain::Cpu));
    catalog.sources.insert(gpu(), power("NVIDIA A100", PowerDomain::Gpu));
    catalog.sources.insert(ram(), power("Apple M2 Pro", PowerDomain::Ram));
    let dk2 = SourceDescription::Intensity {
        location: Some(GridLocation::Zone {
            zone_id: "DK-DK2".to_owned(),
        }),
        fidelity: Fidelity::Measured,
        unit: IntensityUnit::GramsCo2eq,
    };
    catalog.sources.insert(grid(), dk2);
    let se3 = SourceDescription::Intensity {
        location: Some(GridLocation::Zone {
            zone_id: "SE-SE3".to_owned(),
        }),
        fidelity: Fidelity::Measured,
        unit: IntensityUnit::GramsCo2eq,
    };
    catalog.sources.insert(north(), se3);
    catalog.pairs = HashMap::from([(cpu(), grid()), (gpu(), north())]);
    catalog
}

fn epoch(id: usize, kwh: f64, grams: f64) -> TrackerEvent {
    TrackerEvent::SpanSettled {
        report: Arc::new(SpanReport {
            span_id: SpanId::new(id),
            span_name: "epoch".to_owned(),
            per_source: HashMap::from([(cpu(), usage(kwh, grams))]),
            sources: HashMap::new(),
            total: usage(kwh, grams),
            exclusive: usage(kwh, grams),
            intensities: HashMap::new(),
            duration: Duration::from_secs(60),
            samples: HashMap::from([(cpu(), 60)]),
            warnings: Vec::new(),
            selection: SourceSelection::All,
        }),
    }
}

/// The header [python_monitored] writes.
fn header() -> record::Header {
    record::Header {
        format: record::FORMAT,
        carbontracker: "3.0.0".to_owned(),
        frontend: record::Frontend::Python,
        command: vec!["train.py".to_owned(), "--lr".to_owned(), "0.1".to_owned()],
        config: record::Config {
            interval_s: 1.0,
            pue: 1.58,
            components: None,
            location: Some(record::Location::Estimated {
                country: "DK".to_owned(),
                coordinates: Some([55.68, 12.57]),
                by: "ip-geolocation".to_owned(),
            }),
        },
        epochs: Some(record::Epochs {
            planned: 10,
            monitor: 2,
            before_prediction: 1,
        }),
        project: None,
        name: None,
    }
}

/// A probe candidate, serving `sources` if any.
fn candidate(name: &str, verdict: record::Verdict, sources: &[&str]) -> record::Candidate {
    record::Candidate {
        name: name.to_owned(),
        verdict,
        sources: sources.iter().map(|&id| id.to_owned()).collect(),
        location: None,
        forecast: None,
    }
}

/// The candidate serving each source of [catalog].
fn served_by() -> HashMap<SourceId, &'static str> {
    HashMap::from([
        (cpu(), "macmon"),
        (gpu(), "nvml-energy"),
        (ram(), "macmon"),
        (grid(), "electricity-maps"),
        (north(), "electricity-maps"),
    ])
}

/// The probe [python_monitored] writes.
fn probe() -> record::Probe {
    record::Probe {
        candidates: vec![
            candidate("macmon", record::Verdict::Serving, &["3.0", "5.0"]),
            candidate("nvml-energy", record::Verdict::Serving, &["4.0"]),
            candidate("powermetrics", record::Verdict::Covered, &[]),
            record::Candidate {
                location: header().config.location,
                ..candidate("ip-geolocation", record::Verdict::Serving, &[])
            },
            candidate("electricity-maps", record::Verdict::Serving, &["7.0", "8.0"]),
            record::Candidate {
                forecast: Some(record::Forecast {
                    location: Some(record::Grid::Zone("DK-DK2".to_owned())),
                    fidelity: record::Fidelity::Measured,
                    horizon_s: 86_400.0,
                }),
                ..candidate("electricity-maps-forecast", record::Verdict::Serving, &[])
            },
        ],
    }
}

/// Two monitored epochs of ten, an eval span inside the first, three
/// readouts, a refused stop, a gap; then the outcome and the session. Of
/// three power sources, the CPU and GPU are each paired with a grid of their
/// own, and the RAM with none.
fn python_monitored() -> String {
    let out = Shared::default();
    let mut clock = 0;
    let mut sink = JsonlSink::new(out.clone()).with_clock(move || {
        clock += 1;
        t(clock * 10)
    });
    let (first, eval, second) = (SpanId::new(1), SpanId::new(2), SpanId::new(3));
    sink.start(&Started {
        header: header(),
        probe: probe(),
        catalog: catalog(),
        served_by: served_by(),
        cooldowns: HashMap::new(),
        fetch_timeout: Duration::from_secs(10),
        forecast: None,
    })
    .unwrap();
    for event in [
        TrackerEvent::SpanStarted {
            span: first,
            name: "epoch".to_owned(),
            parent: None,
            selection: SourceSelection::All,
            at: t(1),
        },
        TrackerEvent::ReadoutLanded {
            readout: ReadoutId(1),
            outcomes: Arc::new(HashMap::from([
                (cpu(), Observation::Samples(vec![Sample::new(t(2), 3.21)])),
                (grid(), Observation::Failed(Failure::Provider(ProviderError::Unavailable("network down".to_owned())))),
            ])),
        },
        TrackerEvent::ReadoutLanded {
            readout: ReadoutId(2),
            outcomes: Arc::new(HashMap::from([
                (cpu(), Observation::Unchanged),
                (grid(), Observation::Skipped(Skip::Cooldown)),
            ])),
        },
        TrackerEvent::ReadoutLanded {
            readout: ReadoutId(3),
            outcomes: Arc::new(HashMap::from([
                (cpu(), Observation::Failed(Failure::Panicked("the driver exploded".to_owned()))),
                (grid(), Observation::Failed(Failure::TimedOut)),
            ])),
        },
        TrackerEvent::SpanStarted {
            span: eval,
            name: "eval".to_owned(),
            parent: Some(first),
            selection: SourceSelection::Domains(vec![PowerDomain::Cpu]),
            at: t(30),
        },
        TrackerEvent::Marked {
            span: eval,
            work: Work::of("samples", 64.0),
            at: t(31),
        },
        TrackerEvent::SpanStopped {
            span: eval,
            work: Work::of("batches", 2.0),
            at: t(40),
        },
        TrackerEvent::SpanStopped {
            span: first,
            work: Work::default(),
            at: t(61),
        },
        epoch(1, 0.0101, 1.52),
        TrackerEvent::CommandRefused {
            span: eval,
            error: TrackerError::AlreadyClosed(eval),
        },
        TrackerEvent::SpanStarted {
            span: second,
            name: "epoch".to_owned(),
            parent: None,
            selection: SourceSelection::All,
            at: t(62),
        },
        TrackerEvent::SpanStopped {
            span: second,
            work: Work::default(),
            at: t(122),
        },
        epoch(3, 0.0103, 1.55),
    ] {
        sink.event(&event).unwrap();
    }
    // External usage: a metered cluster with a pinned grid, measured on the
    // eval span after it closed; a stated service with no grid; a model whose
    // tokens an estimator prices; and tokens nothing estimates, on the session.
    let mut ledger = Ledger::default();
    let per_token = ledger.add_estimator(Arc::new(PerOutputToken)).unwrap();
    let cluster = ledger
        .declare("hendrix", Some(IntensityGiven::Pinned(120.0)), EnergyFrom::Given { measured: true })
        .unwrap();
    sink.external_source(cluster.new.as_ref().unwrap()).unwrap();
    let metered = Measurement { energy_kwh: Some(0.5), ..Measurement::default() };
    let entry = ledger.record(cluster.id, Some(eval), t(100), metered).unwrap().entry;
    sink.external(&entry).unwrap();
    let service = ledger.declare("ocr.example.com", None, EnergyFrom::Given { measured: false }).unwrap();
    sink.external_source(service.new.as_ref().unwrap()).unwrap();
    let stated = Measurement { energy_kwh: Some(0.02), ..Measurement::default() };
    sink.external(&ledger.record(service.id, Some(second), t(110), stated).unwrap().entry).unwrap();
    let model = ledger
        .declare("anthropic/claude-sonnet-4-5", Some(IntensityGiven::Pinned(400.0)), EnergyFrom::Estimated(per_token))
        .unwrap();
    sink.external_source(model.new.as_ref().unwrap()).unwrap();
    let call = Tokens { input: 3100, output: 420, latency_s: Some(2.5), ..Tokens::default() };
    let call = Measurement { inputs: Some(Arc::new(call)), ..Measurement::default() };
    sink.external(&ledger.record(model.id, Some(second), t(112), call).unwrap().entry).unwrap();
    let unpriced = ledger.declare("anthropic/claude-opus-5-5", None, EnergyFrom::Given { measured: false }).unwrap();
    sink.external_source(unpriced.new.as_ref().unwrap()).unwrap();
    let tokens = Measurement { inputs: Some(Arc::new(Tokens { output: 900, ..Tokens::default() })), ..Measurement::default() };
    sink.external(&ledger.record(unpriced.id, None, t(115), tokens).unwrap().entry).unwrap();
    sink.gap().unwrap();
    sink.outcome(&Outcome::Monitored { epochs_done: 2 })
        .unwrap();
    let mut session = SessionReport {
        per_source: HashMap::from([(cpu(), usage(0.0204, 3.04)), (gpu(), usage(0.004, 0.16)), (ram(), unbilled(0.0005))]),
        sources: catalog().sources,
        total: usage(0.0249, 3.20),
        claimed: usage(0.0247, 3.17),
        unclaimed: usage(0.0002, 0.03),
        intensities: [grid(), north()].into_iter().map(|id| (id, catalog().sources[&id].clone())).collect(),
        duration: Duration::from_secs(123),
        samples: HashMap::from([(cpu(), 123), (gpu(), 120), (ram(), 61)]),
        warnings: Vec::new(),
    };
    session.warnings.push(ReportWarning::NoIntensity { sources: vec![ram()] });
    sink.event(&TrackerEvent::SessionEnded {
        report: Arc::new(session),
    })
    .unwrap();
    sink.finish().unwrap();
    String::from_utf8(out.0.lock().unwrap().clone()).unwrap()
}

/// The current format's golden.
fn golden_path() -> std::path::PathBuf {
    Path::new(FIXTURES).join(format!("v{}/golden.jsonl", record::FORMAT))
}

/// AC/REC-25, AC/REC-27, AC/REC-3, AC/REC-6, AC/REC-7, AC/REC-8, AC/REC-9,
/// AC/REC-10, AC/REC-11, AC/REC-12, AC/REC-13, AC/REC-14, AC/REC-15,
/// AC/REC-16, AC/REC-17, AC/REC-22
#[test]
// AC/TST-26: rewritten only with CARBONTRACKER_BLESS set, and only the
// current format's golden.
fn a_record_is_what_this_release_writes_for_a_fixed_run() {
    let path = golden_path();
    let written = python_monitored();
    if std::env::var_os("CARBONTRACKER_BLESS").is_some() {
        std::fs::write(&path, &written).unwrap();
    }
    let golden = std::fs::read_to_string(&path).expect("the golden exists");
    assert_eq!(
        written, golden,
        "the record changed: see this file's header"
    );
}

/// The record says which candidate serves each source, so a catalog with a
/// source none serves is refused rather than written without one.
/// AC/REC-32
#[test]
fn a_catalog_source_with_no_provider_is_not_written() {
    let mut served_by = served_by();
    served_by.remove(&ram());
    let mut sink = JsonlSink::new(Shared::default());
    let started = Started {
        header: header(),
        probe: probe(),
        catalog: catalog(),
        served_by,
        cooldowns: HashMap::new(),
        fetch_timeout: Duration::from_secs(10),
        forecast: None,
    };
    let error = sink.start(&started).expect_err("the catalog names a source no candidate serves");
    assert_eq!(error.to_string(), "source 5.0 has no provider");
}

/// AC/REC-1
#[test]
fn a_record_names_its_writer_first_then_what_it_measures() {
    let written = python_monitored();
    let kinds: Vec<String> = written
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(kinds[..3], ["run", "probe", "catalog"]);
    assert_eq!(kinds.last().map(String::as_str), Some("session"));
    assert!(
        !kinds.iter().any(|kind| kind == "prediction"),
        "a record holds only what was measured"
    );
}

fn lines(text: &str) -> Vec<serde_json::Value> {
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

/// AC/REC-20, AC/REC-22
#[test]
fn absent_emissions_are_null_and_each_intensity_is_the_mean_of_its_own_pairs() {
    let lines = lines(&python_monitored());
    let session = lines.last().unwrap();
    let per_source = &session["per_source"];
    assert_eq!(per_source["5.0"], serde_json::json!({"energy_kwh": 0.0005, "emissions_g": null}));
    assert_eq!(per_source["4.0"]["emissions_g"], serde_json::json!(0.16));
    assert_eq!(session["samples"], serde_json::json!({"3.0": 123, "4.0": 120, "5.0": 61}));
    let intensities = session["intensities"].as_array().unwrap();
    let means: Vec<(&str, f64)> =
        intensities.iter().map(|entry| (entry["source"].as_str().unwrap(), entry["mean_g_per_kwh"].as_f64().unwrap())).collect();
    // By hand: 3.04 g over 0.0204 kWh for the CPU's grid, 0.16 over 0.004 for the GPU's.
    assert_eq!(means.len(), 2);
    assert!(means[0].0 == "7.0" && close(means[0].1, 3.04 / 0.0204), "{means:?}");
    assert!(means[1].0 == "8.0" && close(means[1].1, 40.0), "{means:?}");
    // What each intensity is, the catalog says.
    for entry in intensities {
        let fields: Vec<&String> = entry.as_object().unwrap().keys().collect();
        assert_eq!(fields, ["mean_g_per_kwh", "source"], "{entry}");
    }
    // 0.0204 kWh written as kWh, not J.
    assert_eq!(per_source["3.0"]["energy_kwh"], serde_json::json!(0.0204));
}

/// `line` parsed with the types of format `format`, and written back.
fn reread(format: u32, line: &str) -> Result<serde_json::Value, serde_json::Error> {
    match format {
        1 => serde_json::to_value(serde_json::from_str::<record::v1::Record>(line)?),
        format => panic!("no types for format {format}: add them here"),
    }
}

/// AC/REC-27, AC/REC-5
#[test]
fn each_format_has_a_golden_that_reads_with_its_own_types_and_round_trips() {
    let mut formats: Vec<String> = std::fs::read_dir(FIXTURES)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    formats.sort();
    let expected: Vec<String> = (1..=record::FORMAT).map(|format| format!("v{format}")).collect();
    assert_eq!(formats, expected, "one folder per format, up to the current one");
    for format in 1..=record::FORMAT {
        let folder = Path::new(FIXTURES).join(format!("v{format}"));
        let files: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(files, ["golden.jsonl"], "{}", folder.display());
        let text = std::fs::read_to_string(folder.join("golden.jsonl")).unwrap();
        let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["format"], format, "{}", folder.display());
        for (number, line) in text.lines().enumerate() {
            let again = reread(format, line).unwrap_or_else(|error| panic!("v{format} line {}: {error}", number + 1));
            assert_eq!(again, serde_json::from_str::<serde_json::Value>(line).unwrap(), "v{format} line {}", number + 1);
        }
        assert_eq!(record::read(&text).unwrap().len(), text.lines().count(), "v{format}");
    }
}

/// AC/REC-27, AC/REC-20
#[test]
fn the_current_golden_reads_back_as_what_the_run_was_given() {
    let records = record::read(&std::fs::read_to_string(golden_path()).unwrap()).unwrap();
    let lines: Vec<&record::Line> = records.iter().map(|record| &record.line).collect();
    assert_eq!(lines[0], &record::Line::Run(header()));
    assert_eq!(lines[1], &record::Line::Probe(probe()));

    let record::Line::Catalog(catalog) = lines[2] else { panic!("{:?}", lines[2]) };
    use record::{Domain, Fidelity::Measured, Grid, IntensityUnit, PowerUnit, Scope::DeviceTotal, Source};
    let power = |id: &str, provider: &str, device: &str, domain| Source::Power {
        id: id.to_owned(),
        provider: provider.to_owned(),
        device: device.to_owned(),
        domain,
        scope: DeviceTotal,
        unit: PowerUnit::Watts,
        fidelity: Measured,
    };
    let intensity = |id: &str, zone: &str| Source::Intensity {
        id: id.to_owned(),
        provider: "electricity-maps".to_owned(),
        location: Some(Grid::Zone(zone.to_owned())),
        unit: IntensityUnit::GramsCo2eq,
        fidelity: Measured,
    };
    assert_eq!(
        catalog.sources,
        [
            power("3.0", "macmon", "Apple M2 Pro", Domain::Cpu),
            power("4.0", "nvml-energy", "NVIDIA A100", Domain::Gpu),
            power("5.0", "macmon", "Apple M2 Pro", Domain::Ram),
            intensity("7.0", "DK-DK2"),
            intensity("8.0", "SE-SE3"),
        ]
    );

    let readouts: Vec<&record::Readout> =
        lines.iter().filter_map(|line| if let record::Line::Readout(readout) = line { Some(readout) } else { None }).collect();
    assert_eq!(readouts.len(), 3);
    let failed = |readout: &record::Readout, id: &str| {
        let record::Failed { failure, error, .. } = &readout.failed[id];
        (*failure, *error)
    };
    assert_eq!(failed(readouts[0], "7.0"), (record::Failure::Provider, Some(record::ProviderError::Unavailable)));
    assert_eq!(readouts[1].skipped["7.0"], record::Skip::Cooldown);
    assert_eq!(failed(readouts[2], "3.0"), (record::Failure::Panicked, None));
    assert_eq!(failed(readouts[2], "7.0"), (record::Failure::TimedOut, None));

    let billed: Vec<&record::Billed> = lines
        .iter()
        .filter_map(|line| if let record::Line::SpanStarted(started) = line { Some(&started.billed) } else { None })
        .collect();
    assert_eq!(billed, [&record::Billed::All, &record::Billed::Domains(vec![Domain::Cpu]), &record::Billed::All]);
    assert!(lines.contains(&&record::Line::Gap {}));
    let outcome = lines.iter().find_map(|line| if let record::Line::Outcome(outcome) = line { Some(outcome) } else { None });
    assert_eq!(outcome.map(|outcome| (outcome.ended, outcome.epochs_done)), Some((record::Ended::Monitored, Some(2))));
    let record::Line::Session(session) = lines.last().unwrap() else { panic!() };
    assert_eq!(
        session.warnings,
        [record::Warning { kind: record::WarningKind::NoIntensity, samples: None, sources: vec!["5.0".to_owned()] }]
    );
}

/// The current golden's lines, with line `number` (from 1) replaced by `with`.
fn golden_with(number: usize, with: impl FnOnce(&mut serde_json::Value)) -> String {
    let mut lines = lines(&std::fs::read_to_string(golden_path()).unwrap());
    with(&mut lines[number - 1]);
    lines.iter().map(|line| format!("{line}\n")).collect()
}

/// The number, from 1, of the first golden line of `kind`.
fn golden_line(kind: &str) -> usize {
    let text = std::fs::read_to_string(golden_path()).unwrap();
    1 + text.lines().position(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["kind"] == kind).unwrap()
}

/// AC/REC-26
#[test]
fn a_line_that_is_not_its_format_is_an_error_naming_the_line() {
    type Change = Box<dyn FnOnce(&mut serde_json::Value)>;
    let golden = lines(&std::fs::read_to_string(golden_path()).unwrap());
    let billed_domains = 1 + golden.iter().position(|line| line["billed"].get("domains").is_some()).unwrap();
    let cases: Vec<(&str, usize, Change)> = vec![
        ("an unknown kind", golden_line("marked"), Box::new(|line| line["kind"] = "from_the_future".into())),
        ("an unknown field", golden_line("marked"), Box::new(|line| line["later"] = true.into())),
        ("an unknown field on a gap", golden_line("gap"), Box::new(|line| line["later"] = true.into())),
        ("an unknown header field", 1, Box::new(|line| line["later"] = true.into())),
        ("an unknown nested field", 1, Box::new(|line| line["config"]["later"] = true.into())),
        ("an unknown frontend", 1, Box::new(|line| line["frontend"] = "slurmish".into())),
        ("an unknown component", 1, Box::new(|line| line["config"]["components"] = serde_json::json!(["npu"]))),
        ("an unknown verdict", 2, Box::new(|line| line["candidates"][0]["verdict"] = "maybe".into())),
        ("an unknown fidelity", 3, Box::new(|line| line["sources"][0]["fidelity"] = "guessed".into())),
        ("an unknown unit", 3, Box::new(|line| line["sources"][0]["unit"] = "kW".into())),
        ("an unknown role", 3, Box::new(|line| line["sources"][0]["role"] = "water".into())),
        ("an unknown scope", 3, Box::new(|line| line["sources"][0]["scope"] = "rack".into())),
        ("an unknown failure", golden_line("readout"), Box::new(|line| line["failed"]["7.0"]["failure"] = "melted".into())),
        ("an unknown error", golden_line("readout"), Box::new(|line| line["failed"]["7.0"]["error"] = "teapot".into())),
        ("an unknown billed domain", billed_domains, Box::new(|line| line["billed"]["domains"] = serde_json::json!(["npu"]))),
        ("an unknown ending", golden_line("outcome"), Box::new(|line| line["ended"] = "vanished".into())),
        ("an unknown warning kind", golden_line("session"), Box::new(|line| line["warnings"][0]["kind"] = "odd".into())),
        ("a warning as text", golden_line("session"), Box::new(|line| line["warnings"][0] = "no intensity".into())),
    ];
    for (case, number, change) in cases {
        let error = record::read(&golden_with(number, change)).expect_err(case);
        assert!(error.starts_with(&format!("line {number}: ")), "{case}: {error}");
    }
    let skipped = golden_line("readout") + 1;
    let error = record::read(&golden_with(skipped, |line| line["skipped"]["7.0"] = "napping".into())).unwrap_err();
    assert!(error.starts_with(&format!("line {skipped}: ")), "{error}");
}

/// AC/REC-26
#[test]
fn a_cut_off_last_line_is_dropped_and_the_rest_reads() {
    let text = std::fs::read_to_string(golden_path()).unwrap();
    let whole = record::read(&text).unwrap();
    let last = text.trim_end_matches('\n').rfind('\n').unwrap() + 1;
    let cut = &text[..last + (text.len() - last) / 2];
    let read = record::read(cut).unwrap();
    assert_eq!(read, whole[..whole.len() - 1]);
}

/// AC/REC-2
#[test]
fn a_reader_takes_every_format_up_to_its_own_and_rejects_newer() {
    let header = |format: u32| {
        format!(
            "{{\"at\":\"2026-10-25T10:00:00Z\",\"kind\":\"run\",\"format\":{format},\"carbontracker\":\"3.0.0\",\
             \"frontend\":\"cli\",\"command\":[],\"config\":{{\"interval_s\":1.0,\"pue\":1.0,\"components\":null,\
             \"location\":null}},\"epochs\":null}}\n"
        )
    };
    for format in 1..=record::FORMAT {
        assert!(record::read(&header(format)).is_ok(), "format {format}");
    }
    let error = record::read(&header(record::FORMAT + 1)).unwrap_err();
    assert!(error.contains(&format!("format {}", record::FORMAT + 1)), "{error}");
    assert!(record::read(&header(0)).unwrap_err().contains("format 0"));
}

/// AC/REC-21
#[test]
fn the_record_types_name_nothing_of_the_engine() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/domain/record");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        for word in ["carbontracker::", "use carbontracker", "carbontracker_providers"] {
            assert!(!text.contains(word), "{} names {word}", path.display());
        }
    }
}

/// AC/REC-31: the lint that refuses a `_ =>` arm, and so a
/// `#[non_exhaustive]` engine enum, in the writer's mapping. `make lint`
/// enforces it; this keeps it from being taken out.
#[test]
fn the_writers_mapping_refuses_a_wildcard_arm() {
    let encode = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/domain/encode.rs")).unwrap();
    assert!(encode.contains("#![deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)]"));
}
