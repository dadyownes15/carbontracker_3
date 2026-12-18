//! Record format 1. Units are in field names (`_kwh`, `_g`, `_s`,
//! `_g_per_kwh`), ids are strings and durations are seconds.
//!
//! The types are closed: every struct denies unknown fields, every line kind
//! is listed, and every closed vocabulary is an enum with no catch-all. A
//! format 1 file holds nothing else, so a reader never meets a value it
//! doesn't know. Until 3.0.0 this format is amended in place; from then it is
//! frozen, and a change is a new format (see [super]).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// One line of a record, with its UTC timestamp.
///
/// Its fields other than `at` belong to the [Line], whose types deny the
/// ones they don't know. (Serde can't deny them here, beside `flatten`.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub at: DateTime<Utc>,
    #[serde(flatten)]
    pub line: Line,
}

/// A line's content, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Line {
    /// The first line: what wrote the record, and its configuration.
    Run(Header),
    /// The second line: what probing found, candidate by candidate.
    Probe(Probe),
    /// The third line: the sources being measured.
    Catalog(Catalog),
    Readout(Readout),
    SpanStarted(SpanStarted),
    SpanStopped(SpanStopped),
    Marked(Marked),
    /// A start, stop or mark refused by the engine.
    Refused(Refused),
    SpanSettled(SpanSettled),
    /// An external source, written when it is declared.
    ExternalSource(ExternalSource),
    /// A measurement at an external source.
    External(External),
    /// Events were lost at this point. A struct variant, so that a field on
    /// it is denied like any other.
    Gap {},
    /// How the run ended.
    Outcome(Outcome),
    /// The last line, written when the session ends normally.
    Session(Session),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    /// The record format version.
    pub format: u32,
    /// The carbontracker version that wrote the record.
    pub carbontracker: String,
    pub frontend: Frontend,
    /// How this process was started: its command line.
    pub command: Vec<String>,
    pub config: Config,
    /// `None` if the run has no epochs.
    pub epochs: Option<Epochs>,
    /// The project the run belongs to, e.g. `saintslab/codeq`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The run's name, for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub interval_s: f64,
    pub pue: f64,
    /// The power domains measured; `None` for all.
    pub components: Option<Vec<Domain>>,
    /// The grid location, stated or estimated; `None` if unknown.
    pub location: Option<Location>,
}

impl Config {
    /// Whether the user asked for the world-average grid.
    pub fn global(&self) -> bool {
        self.location == Some(Location::Stated(Grid::Global))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Location {
    Stated(Grid),
    Estimated {
        country: String,
        /// `[latitude, longitude]`.
        coordinates: Option<[f64; 2]>,
        /// The estimator, e.g. `ip-geolocation`.
        by: String,
    },
}

/// A grid location, e.g. `{"zone": "DK-DK2"}`, `{"country": "DK"}`,
/// `{"coordinates": [55.68, 12.57]}` or `"global"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Grid {
    Zone(String),
    Country(String),
    Coordinates([f64; 2]),
    DataCenter { provider: String, region: String },
    Global,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Epochs {
    pub planned: u64,
    pub monitor: u64,
    pub before_prediction: i64,
}

/// What probing found: every candidate in chain order, with its verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub candidates: Vec<Candidate>,
}

/// One probe candidate. A serving candidate also says what it serves: a
/// power or intensity candidate its `sources`, a location candidate its
/// `location`, a forecast candidate its `forecast`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub name: String,
    pub verdict: Verdict,
    /// The source ids a serving power or intensity candidate serves, in the
    /// order it offered them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// Where a serving location candidate found the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    /// What a serving forecast candidate forecasts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast: Option<Forecast>,
}

/// What a forecast candidate forecasts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forecast {
    /// The grid; absent when it isn't known, as for a stated intensity with
    /// no location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Grid>,
    pub fidelity: Fidelity,
    /// How far ahead the curve reaches.
    pub horizon_s: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub sources: Vec<Source>,
    /// Each power source's intensity source, by id.
    pub pairs: BTreeMap<String, String>,
}

/// A catalog source, tagged by `role`: each role has only its own fields, so
/// an intensity can't be written in watts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    Power {
        /// The source id used by other lines, e.g. `"3.0"`.
        id: String,
        /// The probe candidate serving it, e.g. `nvml-energy`.
        provider: String,
        device: String,
        domain: Domain,
        scope: Scope,
        /// The unit of the readout samples.
        unit: PowerUnit,
        fidelity: Fidelity,
    },
    Intensity {
        /// The source id used by other lines, e.g. `"7.0"`.
        id: String,
        /// The probe candidate serving it, e.g. `electricity-maps`.
        provider: String,
        /// The grid it measures; absent when its provider doesn't know.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<Grid>,
        /// What its grams count: the unit of its samples, and of the
        /// emissions billed at it.
        unit: IntensityUnit,
        fidelity: Fidelity,
    },
}

impl Source {
    /// The source id used by other lines.
    pub fn id(&self) -> &str {
        match self {
            Self::Power { id, .. } | Self::Intensity { id, .. } => id,
        }
    }

    /// The probe candidate serving it.
    pub fn provider(&self) -> &str {
        match self {
            Self::Power { provider, .. } | Self::Intensity { provider, .. } => provider,
        }
    }

    pub fn fidelity(&self) -> Fidelity {
        match self {
            Self::Power { fidelity, .. } | Self::Intensity { fidelity, .. } => *fidelity,
        }
    }
}

/// One readout: each source it read, by id, under what became of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Readout {
    /// `[time, value]` samples per source id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub samples: BTreeMap<String, Vec<(DateTime<Utc>, f64)>>,
    /// Sources that were read and had nothing new, so the last value stands.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unchanged: BTreeSet<String>,
    /// Sources not read while all is well, and why.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skipped: BTreeMap<String, Skip>,
    /// Sources not read, or not readable, and what went wrong.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub failed: BTreeMap<String, Failed>,
}

/// What went wrong with one source in one readout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failed {
    pub failure: Failure,
    /// For a provider's failure, what kind it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProviderError>,
    /// For people: the provider's detail, or a panic's message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpanStarted {
    pub span: u64,
    pub name: String,
    pub parent: Option<u64>,
    pub billed: Billed,
}

/// What a span is billed for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Billed {
    All,
    Domains(Vec<Domain>),
    Sources(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpanStopped {
    pub span: u64,
    pub work: Vec<WorkEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkEntry {
    pub kind: String,
    pub amount: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Marked {
    pub span: u64,
    pub work: Vec<WorkEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refused {
    pub span: u64,
    /// For people: the tracker's message. Free text: nothing reads it.
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpanSettled {
    pub span: u64,
    pub name: String,
    pub duration_s: f64,
    pub energy_kwh: f64,
    /// In the unit of the catalog's intensity. `None` where energy was drawn
    /// with no intensity to bill it against.
    pub emissions_g: Option<f64>,
    /// Excluding what child spans used.
    pub exclusive_energy_kwh: f64,
    pub exclusive_emissions_g: Option<f64>,
    pub per_source: BTreeMap<String, Usage>,
    /// Per power source id, the samples it had.
    pub samples: BTreeMap<String, u64>,
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub energy_kwh: f64,
    /// `None` where energy was drawn with no intensity to bill it against.
    pub emissions_g: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub ended: Ended,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epochs_done: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    /// Python: all planned epochs ran, or a run without epochs stopped.
    Completed,
    /// Python: tracking stopped after `monitor_epochs`.
    Monitored,
    /// Python: `stop()` was called early.
    Interrupted,
    /// Python: tracking failed with `ignore_errors` set.
    Failed,
    /// CLI: the command exited with `code`.
    Exited,
    /// CLI: the command was killed by a signal.
    Signalled,
}

impl Ended {
    /// The serialized name, e.g. `completed`.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Monitored => "monitored",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
            Self::Exited => "exited",
            Self::Signalled => "signalled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    pub duration_s: f64,
    pub energy_kwh: f64,
    /// `None` where energy was drawn with no intensity to bill it against.
    pub emissions_g: Option<f64>,
    /// Usage attributed to spans.
    pub claimed: Usage,
    /// Usage while no span was running.
    pub unclaimed: Usage,
    pub per_source: BTreeMap<String, Usage>,
    /// Per power source id, the samples it had.
    pub samples: BTreeMap<String, u64>,
    /// The intensity sources the power sources were billed against.
    pub intensities: Vec<Intensity>,
    pub warnings: Vec<Warning>,
    /// Usage recorded at external sources, apart from the usage above;
    /// absent when there was none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalTotals>,
}

/// A place work runs that this run does not measure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalSource {
    /// Its id in the run; `external` lines name it.
    pub id: u32,
    /// Where the work ran, for people.
    pub label: String,
    /// The intensity as given; absent when none was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intensity: Option<ExternalIntensity>,
    /// How its energy is known.
    pub energy: ExternalEnergy,
}

/// An external source's intensity, as given.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalIntensity {
    /// A figure the caller gave.
    Pinned { g_per_kwh: f64 },
    /// A zone, priced at its country's average from the shipped table.
    Zone { zone: String, g_per_kwh: f64 },
}

/// How an external source's energy is known.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalEnergy {
    /// Given by the caller and taken as is; `measured` labels it measured
    /// rather than stated, and changes no number.
    Given { measured: bool },
    /// Estimated from inputs by the estimator `name` at `version`.
    Estimated { name: String, version: String },
}

/// What a measurement gave an estimator: its type, and its fields beside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalInputs {
    #[serde(rename = "type")]
    pub input_type: String,
    #[serde(flatten)]
    pub fields: BTreeMap<String, f64>,
}

/// One measurement at an external source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct External {
    /// The `external_source` line's id.
    pub source: u32,
    /// The span it is billed to; absent for the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<u64>,
    /// The inputs it reported, estimated or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<ExternalInputs>,
    pub energy_kwh: Option<f64>,
    /// The estimator's low bound on the energy, when it gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_low_kwh: Option<f64>,
    /// The estimator's high bound on the energy, when it gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_high_kwh: Option<f64>,
    pub intensity_g_per_kwh: Option<f64>,
    pub emissions_g: Option<f64>,
    /// The energy's: measured or stated when given, modelled when estimated.
    pub energy_fidelity: Option<Fidelity>,
    /// The intensity's, from the source.
    pub intensity_fidelity: Option<Fidelity>,
    /// What is missing from it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<ExternalGap>,
}

/// Something missing from an `external` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalGap {
    /// Energy at a source with no intensity: emissions not counted.
    EnergyWithoutIntensity,
    /// Inputs nothing estimated: energy not counted.
    Unestimated,
    /// Emissions given without energy: energy not counted.
    EmissionsWithoutEnergy,
}

/// The session's external usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalTotals {
    pub energy_kwh: f64,
    /// The emissions known: lines without add none.
    pub emissions_g: f64,
    pub measurements: u64,
    /// Energy and emissions by the energy's fidelity.
    pub by_fidelity: BTreeMap<Fidelity, Usage>,
    /// How many lines had each gap.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gaps: BTreeMap<ExternalGap, u64>,
}

/// One intensity source the session was billed against. The catalog says
/// what it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intensity {
    pub source: String,
    /// Emissions divided by energy, over the power sources paired with this
    /// source; `None` if they used no energy.
    pub mean_g_per_kwh: Option<f64>,
}

/// Something a reader of the totals should know: of what `kind`, and which
/// sources it concerns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Warning {
    pub kind: WarningKind,
    /// For `thin_coverage`: the fewest samples any of `sources` had inside
    /// the span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<u64>,
    /// The ids of the sources it concerns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
}

/// The kind of a [Warning].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningKind {
    /// Fewer than two samples of the sources landed inside the span, so
    /// their energy is a held level or interpolated, not an integrated curve.
    ThinCoverage,
    /// The sources drew energy with no intensity to bill it against, so the
    /// emissions are absent.
    NoIntensity,
    /// The intensity sources reported nothing inside the span, so the
    /// emissions rest on a value read before it began.
    HeldIntensity,
    /// Part of the total is an estimate, not a counter on this machine.
    Estimated,
    /// The span selected sources nothing on this host resolved, so its
    /// totals are zero rather than unmeasured.
    NoSelectedSources,
}

/// What wrote the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Frontend {
    Cli,
    Python,
    Slurm,
}

impl Frontend {
    /// The serialized name, e.g. `cli`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Python => "python",
            Self::Slurm => "slurm",
        }
    }
}

/// What a probe candidate decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Serving,
    Declined,
    Covered,
    NotWanted,
}

/// A power domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Domain {
    Cpu,
    Gpu,
    Ram,
    Ane,
    System,
}

/// What a power source's reading covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    DeviceTotal,
    Process,
    Job,
    Container,
}

/// The unit of a power source's readout samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PowerUnit {
    /// Power at one moment.
    #[serde(rename = "W")]
    Watts,
    /// A running total of energy.
    #[serde(rename = "J")]
    Joules,
}

/// What an intensity's grams count. Emissions in different units are never
/// added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum IntensityUnit {
    /// Grams of CO2 alone.
    #[serde(rename = "gCO2/kWh")]
    GramsCo2,
    /// Grams of CO2 equivalent.
    #[serde(rename = "gCO2eq/kWh")]
    GramsCo2eq,
}

impl IntensityUnit {
    /// Its name in a record, e.g. `gCO2eq/kWh`.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::GramsCo2 => "gCO2/kWh",
            Self::GramsCo2eq => "gCO2eq/kWh",
        }
    }
}

/// How close a number is to the thing it describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fidelity {
    Measured,
    Stated,
    Modelled,
    Assumed,
}

/// Why a source was not read while all was well.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Skip {
    Cooldown,
    Busy,
}

/// What went wrong with a source in a readout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    /// The provider answered with an error: see [Failed::error].
    Provider,
    Unanswered,
    TimedOut,
    Stalled,
    Panicked,
    Retired,
}

/// The kind of a provider's error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderError {
    Unavailable,
    Denied,
    RateLimited,
    Invalid,
}

/// AC/REC-28: every value of every closed vocabulary round-trips. Each list
/// is checked by an exhaustive `match` beside it, so a new variant fails to
/// compile until it is listed here.
#[cfg(test)]
mod tests {
    use super::*;

    /// Writes and reads back each of `values`, which must be all of `T`'s.
    fn round_trip<T>(values: &[(T, &str)])
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        for (value, name) in values {
            let written = serde_json::to_string(value).unwrap();
            assert_eq!(written, format!("\"{name}\""));
            assert_eq!(&serde_json::from_str::<T>(&written).unwrap(), value);
        }
        assert!(serde_json::from_str::<T>("\"from_a_later_format\"").is_err());
    }

    /// The values of a closed vocabulary, each with its name, and an
    /// exhaustive match over the same variants.
    macro_rules! every {
        ($type:ident: $($variant:ident => $name:literal),+ $(,)?) => {{
            fn listed(value: $type) {
                match value {
                    $($type::$variant)|+ => {}
                }
            }
            let values = [$(($type::$variant, $name)),+];
            values.iter().for_each(|(value, _)| listed(*value));
            values
        }};
    }

    #[test]
    fn every_frontend() {
        round_trip(&every!(Frontend: Cli => "cli", Python => "python", Slurm => "slurm"));
        for frontend in [Frontend::Cli, Frontend::Python, Frontend::Slurm] {
            assert_eq!(serde_json::to_string(&frontend).unwrap(), format!("\"{}\"", frontend.name()));
        }
    }

    #[test]
    fn every_verdict() {
        round_trip(&every!(Verdict:
            Serving => "serving", Declined => "declined", Covered => "covered", NotWanted => "not_wanted"));
    }

    #[test]
    fn every_domain() {
        round_trip(&every!(Domain: Cpu => "cpu", Gpu => "gpu", Ram => "ram", Ane => "ane", System => "system"));
    }

    #[test]
    fn every_scope() {
        round_trip(&every!(Scope:
            DeviceTotal => "device_total", Process => "process", Job => "job", Container => "container"));
    }

    #[test]
    fn every_power_unit() {
        round_trip(&every!(PowerUnit: Watts => "W", Joules => "J"));
    }

    /// AC/REC-28, AC/REC-33
    #[test]
    fn every_intensity_unit() {
        round_trip(&every!(IntensityUnit:
            GramsCo2 => "gCO2/kWh", GramsCo2eq => "gCO2eq/kWh"));
        for (unit, name) in [(IntensityUnit::GramsCo2, "gCO2/kWh"), (IntensityUnit::GramsCo2eq, "gCO2eq/kWh")] {
            assert_eq!(unit.symbol(), name);
        }
    }

    /// Each role has only its own fields: an intensity can't be written in
    /// watts, nor a power source with a grid. AC/REC-33
    #[test]
    fn a_source_has_only_its_roles_fields() {
        let intensity = r#"{"role":"intensity","id":"7.0","provider":"energinet","unit":"gCO2/kWh","fidelity":"measured"}"#;
        assert!(matches!(
            serde_json::from_str::<Source>(intensity).unwrap(),
            Source::Intensity { unit: IntensityUnit::GramsCo2, location: None, .. }
        ));
        for refused in [
            r#"{"role":"intensity","id":"7.0","provider":"energinet","unit":"W","fidelity":"measured"}"#,
            r#"{"role":"power","id":"3.0","provider":"macmon","device":"M2","domain":"cpu","scope":"device_total","unit":"gCO2/kWh","fidelity":"measured"}"#,
            r#"{"role":"power","id":"3.0","provider":"macmon","device":"M2","domain":"cpu","scope":"device_total","unit":"W","fidelity":"measured","location":{"zone":"DK"}}"#,
            r#"{"role":"intensity","id":"7.0","provider":"energinet","unit":"g/kWh","fidelity":"measured"}"#,
            r#"{"role":"grid","id":"7.0","provider":"energinet","unit":"gCO2/kWh","fidelity":"measured"}"#,
        ] {
            assert!(serde_json::from_str::<Source>(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn every_fidelity() {
        round_trip(&every!(Fidelity:
            Measured => "measured", Stated => "stated", Modelled => "modelled", Assumed => "assumed"));
    }

    #[test]
    fn every_skip() {
        round_trip(&every!(Skip: Cooldown => "cooldown", Busy => "busy"));
    }

    #[test]
    fn every_failure() {
        round_trip(&every!(Failure:
            Provider => "provider", Unanswered => "unanswered", TimedOut => "timed_out",
            Stalled => "stalled", Panicked => "panicked", Retired => "retired"));
    }

    #[test]
    fn every_provider_error() {
        round_trip(&every!(ProviderError:
            Unavailable => "unavailable", Denied => "denied", RateLimited => "rate_limited", Invalid => "invalid"));
    }

    #[test]
    fn every_warning_kind() {
        round_trip(&every!(WarningKind:
            ThinCoverage => "thin_coverage", NoIntensity => "no_intensity", HeldIntensity => "held_intensity",
            Estimated => "estimated", NoSelectedSources => "no_selected_sources"));
    }

    #[test]
    fn every_ending() {
        let values = every!(Ended:
            Completed => "completed", Monitored => "monitored", Interrupted => "interrupted",
            Failed => "failed", Exited => "exited", Signalled => "signalled");
        round_trip(&values);
        for (ended, name) in values {
            assert_eq!(ended.name(), name);
        }
    }
}
