//! External usage: energy and emissions a span caused on hardware this run
//! does not measure, such as a model behind an API or a job another meter
//! read.
//!
//! An [ExternalSource] is a place work runs: a label, the intensity of its
//! grid, and how its energy is known ([EnergyFrom]): given by the caller, or
//! estimated from inputs by a named estimator. A [Measurement] is what one
//! span used there. External energy is taken as reported, with the overheads
//! of where it ran: no PUE is applied to it, this host's or another. The
//! [Ledger] declares sources, turns each measurement into an [External]
//! entry, says what is missing from it, and keeps the session's sums. It cuts
//! nothing and asks no provider: an entry needs no cut.
//!
//! The ledger never reads [Inputs]: it records their type and fields and
//! hands them to the estimator. No estimator ships yet.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use carbontracker::{Fidelity, SpanId, Timestamp};
use carbontracker_providers::{Clash, EnergyEstimate, Estimator, EstimatorId, Estimators, Inputs};

/// Where a source's grid intensity comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum IntensityGiven {
    /// A figure the caller gives, in g/kWh.
    Pinned(f64),
    /// A zone, priced at its country's average from the table the package
    /// ships. A zone finer than a country, such as `DK-DK2`, takes its
    /// country's.
    Zone(String),
}

/// How a source's energy is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnergyFrom {
    /// Given by the caller, as energy or emissions, and taken as is.
    /// `measured` only labels it in reports, measured rather than stated; it
    /// changes no number.
    Given { measured: bool },
    /// Estimated from inputs by this estimator; modelled.
    Estimated(EstimatorId),
}

impl Default for EnergyFrom {
    fn default() -> Self {
        Self::Given { measured: false }
    }
}

/// The intensity a source resolved to when it was declared.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Intensity {
    pub g_per_kwh: f64,
    pub fidelity: Fidelity,
}

/// A place work runs, as declared.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalSource {
    /// Its id in the run, in the order sources were declared.
    pub id: u32,
    /// Where the work ran, for people.
    pub label: String,
    pub given: Option<IntensityGiven>,
    pub intensity: Option<Intensity>,
    pub energy: EnergyFrom,
}

/// What one span used at a source, as the caller gives it.
#[derive(Debug, Clone, Default)]
pub struct Measurement {
    pub inputs: Option<Arc<dyn Inputs>>,
    pub energy_kwh: Option<f64>,
    pub emissions_g: Option<f64>,
}

/// Inputs as recorded: their type's name and their fields.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedInputs {
    pub input_type: String,
    pub fields: BTreeMap<String, f64>,
}

impl RecordedInputs {
    fn of(inputs: &dyn Inputs) -> Self {
        Self {
            input_type: inputs.input_type().to_owned(),
            fields: inputs.fields().into_iter().map(|(name, value)| (name.to_owned(), value)).collect(),
        }
    }
}

/// Something missing from an entry. The entry is recorded with that part
/// absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Gap {
    /// Energy at a source with no intensity: emissions not counted.
    EnergyWithoutIntensity,
    /// Inputs nothing estimated, with no estimator or one that does not cover
    /// the label: energy not counted.
    Unestimated,
    /// Emissions given without energy: energy not counted.
    EmissionsWithoutEnergy,
}

impl Gap {
    /// The record's name for it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::EnergyWithoutIntensity => "energy_without_intensity",
            Self::Unestimated => "unestimated",
            Self::EmissionsWithoutEnergy => "emissions_without_energy",
        }
    }

    fn warning(self, label: &str) -> String {
        match self {
            Self::EnergyWithoutIntensity => format!("{label}: energy without intensity, emissions not counted"),
            Self::Unestimated => format!("{label}: inputs not estimated, energy not counted"),
            Self::EmissionsWithoutEnergy => format!("{label}: emissions without energy, energy not counted"),
        }
    }
}

/// One measurement as recorded: the source it was at, the span it is billed
/// to, and its usage with what is missing from it.
#[derive(Debug, Clone, PartialEq)]
pub struct External {
    pub source: u32,
    /// `None`: the session.
    pub span: Option<SpanId>,
    pub at: Timestamp,
    pub inputs: Option<RecordedInputs>,
    pub energy_kwh: Option<f64>,
    /// The estimator's low and high bound on the energy, when it gave them.
    pub energy_range_kwh: Option<(f64, f64)>,
    pub intensity_g_per_kwh: Option<f64>,
    pub emissions_g: Option<f64>,
    /// The energy's: measured or stated when given, modelled when estimated.
    pub energy_fidelity: Option<Fidelity>,
    /// The intensity's, from the source; for emissions given alone, theirs.
    pub intensity_fidelity: Option<Fidelity>,
    pub gaps: Vec<Gap>,
}

/// Why a declaration or a measurement was refused.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ExternalError {
    #[error("an external source needs a label")]
    NoLabel,
    #[error("{what} must be finite and at least zero, not {value}")]
    Invalid { what: String, value: f64 },
    #[error("no grid intensity is known for zone {0}")]
    UnknownZone(String),
    #[error("no estimator {0}")]
    UnknownEstimator(String),
    #[error(transparent)]
    Clash(#[from] Clash),
    #[error("{label} is already an external source with another intensity or energy")]
    Conflict { label: String },
    #[error("no external source {0}")]
    NoSource(u32),
    #[error("{label}: a measurement needs inputs, energy or emissions")]
    Empty { label: String },
    #[error("{label}: give energy or emissions, not both")]
    Both { label: String },
    #[error("{label}: its energy is estimated from inputs, so it takes no {what}")]
    NotTaken { label: String, what: &'static str },
    #[error("{label}: its estimator takes {expected} inputs, not {given}")]
    WrongInputs { label: String, expected: &'static str, given: &'static str },
}

/// The session's external usage.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub energy_kwh: f64,
    /// What is known: entries without emissions add none.
    pub emissions_g: f64,
    pub measurements: u64,
    /// Energy and emissions by the energy's fidelity.
    pub by_fidelity: BTreeMap<Fidelity, (f64, f64)>,
    /// How many entries had each gap.
    pub gaps: BTreeMap<Gap, u64>,
}

impl Totals {
    /// Adds an entry.
    pub fn add(&mut self, entry: &External) {
        let energy = entry.energy_kwh.unwrap_or(0.0);
        let emissions = entry.emissions_g.unwrap_or(0.0);
        self.energy_kwh += energy;
        self.emissions_g += emissions;
        self.measurements += 1;
        if let Some(fidelity) = entry.energy_fidelity {
            let sums = self.by_fidelity.entry(fidelity).or_default();
            sums.0 += energy;
            sums.1 += emissions;
        }
        for gap in &entry.gaps {
            *self.gaps.entry(*gap).or_default() += 1;
        }
    }
}

/// What declaring a source did.
#[derive(Debug, Clone, PartialEq)]
pub struct Declared {
    pub id: u32,
    /// The source, when this declared it: `None` when the label was already
    /// one.
    pub new: Option<ExternalSource>,
    /// Gaps already known from the declaration.
    pub warnings: Vec<String>,
}

/// What recording a measurement did.
#[derive(Debug, Clone, PartialEq)]
pub struct Recorded {
    pub entry: External,
    /// A gap's warning, the first time the source has it.
    pub warnings: Vec<String>,
}

/// A measurement's energy as its source knows it, before intensity.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct EnergyOf {
    kwh: Option<f64>,
    range: Option<(f64, f64)>,
    fidelity: Option<Fidelity>,
    /// Emissions given in place of energy, with their fidelity.
    emissions: Option<(f64, Fidelity)>,
    gap: Option<Gap>,
}

/// A run's external sources, the estimators it can name, and the session's
/// sums. Holds nothing per entry or per span.
#[derive(Debug)]
pub struct Ledger {
    sources: Vec<ExternalSource>,
    by_label: HashMap<String, u32>,
    estimators: Estimators,
    warned: HashSet<(u32, Gap)>,
    totals: Totals,
}

impl Default for Ledger {
    fn default() -> Self {
        Self::new(Estimators::shipped())
    }
}

impl Ledger {
    /// A ledger that can name `estimators`.
    pub fn new(estimators: Estimators) -> Self {
        Self {
            sources: Vec::new(),
            by_label: HashMap::new(),
            estimators,
            warned: HashSet::new(),
            totals: Totals::default(),
        }
    }

    /// The id of the estimator `name` at `version`, or of its greatest
    /// version when `version` is `None`.
    ///
    /// # Errors
    ///
    /// No such estimator.
    pub fn estimator(&self, name: &str, version: Option<&str>) -> Result<EstimatorId, ExternalError> {
        self.estimators.get(name, version).map(|estimator| estimator.id().clone()).ok_or_else(|| {
            ExternalError::UnknownEstimator(version.map_or_else(|| name.to_owned(), |version| format!("{name}@{version}")))
        })
    }

    /// Adds a caller's estimator for this run; returns its id.
    ///
    /// # Errors
    ///
    /// Its id is already an estimator's.
    pub fn add_estimator(&mut self, estimator: Arc<dyn Estimator>) -> Result<EstimatorId, ExternalError> {
        let id = estimator.id().clone();
        self.estimators.add(estimator)?;
        Ok(id)
    }

    /// The estimators this run can name.
    pub fn estimators(&self) -> &Estimators {
        &self.estimators
    }

    /// Declares a source, or finds the one `label` already names.
    ///
    /// # Errors
    ///
    /// No label, an invalid figure, a zone with no known intensity, or
    /// a label already declared with another intensity or energy.
    pub fn declare(
        &mut self,
        label: &str,
        given: Option<IntensityGiven>,
        energy: EnergyFrom,
    ) -> Result<Declared, ExternalError> {
        let label = label.trim();
        if label.is_empty() {
            return Err(ExternalError::NoLabel);
        }
        let intensity = given.as_ref().map(resolve).transpose()?;
        if let Some(&id) = self.by_label.get(label) {
            let known = &self.sources[id as usize];
            if known.given != given || known.energy != energy {
                return Err(ExternalError::Conflict { label: label.to_owned() });
            }
            return Ok(Declared { id, new: None, warnings: Vec::new() });
        }
        let id = u32::try_from(self.sources.len()).expect("fewer than 2^32 sources");
        let source = ExternalSource { id, label: label.to_owned(), given, intensity, energy };
        let mut warnings = Vec::new();
        if intensity.is_none() {
            warnings.push(format!("{label}: no intensity, so its emissions will not be counted"));
        }
        self.by_label.insert(source.label.clone(), id);
        self.sources.push(source.clone());
        Ok(Declared { id, new: Some(source), warnings })
    }

    /// Declares a source for a measurement given with a label in place of a
    /// source. Warns nothing: the measurement's gaps are warned with it.
    ///
    /// # Errors
    ///
    /// As [Ledger::declare].
    pub fn declare_for(
        &mut self,
        label: &str,
        given: Option<IntensityGiven>,
        energy: EnergyFrom,
    ) -> Result<Declared, ExternalError> {
        let declared = self.declare(label, given, energy)?;
        Ok(Declared { warnings: Vec::new(), ..declared })
    }

    /// The source `id` names.
    pub fn source(&self, id: u32) -> Option<&ExternalSource> {
        self.sources.get(id as usize)
    }

    /// Records `measurement` at source `id`, billed to `span`.
    ///
    /// # Errors
    ///
    /// An unknown source; nothing given; a figure not finite or below zero;
    /// energy and emissions both given; or something the source does not
    /// take.
    pub fn record(
        &mut self,
        id: u32,
        span: Option<SpanId>,
        at: Timestamp,
        measurement: Measurement,
    ) -> Result<Recorded, ExternalError> {
        let source = self.sources.get(id as usize).ok_or(ExternalError::NoSource(id))?.clone();
        let label = source.label.as_str();
        check_measurement(label, &measurement)?;
        let energy = self.energy_of(&source, &measurement)?;
        let mut gaps: Vec<Gap> = energy.gap.into_iter().collect();
        let (intensity, emissions, intensity_fidelity) = match (energy.kwh, energy.emissions, source.intensity) {
            (Some(kwh), _, Some(Intensity { g_per_kwh, fidelity })) => {
                (Some(g_per_kwh), Some(kwh * g_per_kwh), Some(fidelity))
            }
            (Some(_), _, None) => {
                gaps.push(Gap::EnergyWithoutIntensity);
                (None, None, None)
            }
            (None, Some((grams, fidelity)), _) => (None, Some(grams), Some(fidelity)),
            (None, None, _) => (None, None, None),
        };
        let entry = External {
            source: id,
            span,
            at,
            inputs: measurement.inputs.as_deref().map(RecordedInputs::of),
            energy_kwh: energy.kwh,
            energy_range_kwh: energy.range,
            intensity_g_per_kwh: intensity,
            emissions_g: emissions,
            energy_fidelity: energy.fidelity,
            intensity_fidelity,
            gaps,
        };
        let warnings = entry
            .gaps
            .iter()
            .filter(|gap| self.warned.insert((id, **gap)))
            .map(|gap| gap.warning(label))
            .collect();
        self.totals.add(&entry);
        Ok(Recorded { entry, warnings })
    }

    /// The energy `source` makes of `measurement`, before intensity: taken
    /// as given when the source's energy is given, or estimated from the
    /// measurement's inputs by the source's estimator. Says what is missing
    /// as a gap, and refuses what the source does not take: energy or
    /// emissions at an estimated source, or inputs of another type than its
    /// estimator's.
    fn energy_of(&self, source: &ExternalSource, measurement: &Measurement) -> Result<EnergyOf, ExternalError> {
        let label = source.label.as_str();
        match &source.energy {
            EnergyFrom::Given { measured } => {
                let fidelity = if *measured { Fidelity::Measured } else { Fidelity::Stated };
                Ok(match (measurement.energy_kwh, measurement.emissions_g) {
                    (Some(kwh), _) => EnergyOf { kwh: Some(kwh), fidelity: Some(fidelity), ..EnergyOf::default() },
                    (None, Some(grams)) => EnergyOf {
                        emissions: Some((grams, fidelity)),
                        gap: Some(Gap::EmissionsWithoutEnergy),
                        ..EnergyOf::default()
                    },
                    // Inputs alone: nothing here estimates them.
                    (None, None) => EnergyOf { gap: Some(Gap::Unestimated), ..EnergyOf::default() },
                })
            }
            EnergyFrom::Estimated(id) => {
                let what = match (measurement.energy_kwh, measurement.emissions_g) {
                    (Some(_), _) => Some("energy"),
                    (None, Some(_)) => Some("emissions"),
                    (None, None) => None,
                };
                if let Some(what) = what {
                    return Err(ExternalError::NotTaken { label: label.to_owned(), what });
                }
                let inputs = measurement.inputs.as_deref().ok_or_else(|| ExternalError::Empty { label: label.to_owned() })?;
                let estimator = self
                    .estimators
                    .get(&id.name, Some(&id.version))
                    .ok_or_else(|| ExternalError::UnknownEstimator(id.to_string()))?;
                if inputs.input_type() != estimator.input_type() {
                    return Err(ExternalError::WrongInputs {
                        label: label.to_owned(),
                        expected: estimator.input_type(),
                        given: inputs.input_type(),
                    });
                }
                match estimator.estimate(label, inputs) {
                    EnergyEstimate::Energy { kwh, range } => {
                        check(&format!("{id}'s estimate"), kwh)?;
                        if let Some((low, high)) = range {
                            check(&format!("{id}'s low bound"), low)?;
                            check(&format!("{id}'s high bound"), high)?;
                        }
                        Ok(EnergyOf { kwh: Some(kwh), range, fidelity: Some(Fidelity::Modelled), ..EnergyOf::default() })
                    }
                    EnergyEstimate::Unknown => Ok(EnergyOf { gap: Some(Gap::Unestimated), ..EnergyOf::default() }),
                }
            }
        }
    }

    /// The session's sums so far.
    pub fn totals(&self) -> &Totals {
        &self.totals
    }
}

/// Refuses a measurement that contradicts itself: nothing given, a figure
/// not finite or below zero, or energy and emissions both.
fn check_measurement(label: &str, measurement: &Measurement) -> Result<(), ExternalError> {
    if let Some(inputs) = &measurement.inputs {
        for (name, value) in inputs.fields() {
            check(&format!("{} {name}", inputs.input_type()), value)?;
        }
    }
    if let Some(value) = measurement.energy_kwh {
        check("energy_kwh", value)?;
    }
    if let Some(value) = measurement.emissions_g {
        check("emissions_g", value)?;
    }
    if measurement.inputs.is_none() && measurement.energy_kwh.is_none() && measurement.emissions_g.is_none() {
        return Err(ExternalError::Empty { label: label.to_owned() });
    }
    if measurement.energy_kwh.is_some() && measurement.emissions_g.is_some() {
        return Err(ExternalError::Both { label: label.to_owned() });
    }
    Ok(())
}

/// The intensity `given` stands for.
fn resolve(given: &IntensityGiven) -> Result<Intensity, ExternalError> {
    match given {
        IntensityGiven::Pinned(g_per_kwh) => {
            check("intensity", *g_per_kwh)?;
            Ok(Intensity { g_per_kwh: *g_per_kwh, fidelity: Fidelity::Stated })
        }
        IntensityGiven::Zone(zone) => {
            let country = zone.split('-').next().unwrap_or_default();
            carbontracker_providers::national_average(country)
                .map(|g_per_kwh| Intensity { g_per_kwh, fidelity: Fidelity::Modelled })
                .ok_or_else(|| ExternalError::UnknownZone(zone.clone()))
        }
    }
}

fn check(what: &str, value: f64) -> Result<(), ExternalError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(ExternalError::Invalid { what: what.to_owned(), value })
    }
}

impl fmt::Display for IntensityGiven {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pinned(g_per_kwh) => write!(formatter, "{g_per_kwh} g/kWh"),
            Self::Zone(zone) => write!(formatter, "{zone}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use carbontracker_providers::Tokens;

    use super::*;

    fn at() -> Timestamp {
        Timestamp::default()
    }

    const STATED: EnergyFrom = EnergyFrom::Given { measured: false };
    const MEASURED: EnergyFrom = EnergyFrom::Given { measured: true };

    fn energy(kwh: f64) -> Measurement {
        Measurement { energy_kwh: Some(kwh), ..Measurement::default() }
    }

    fn tokens(output: u64) -> Measurement {
        Measurement { inputs: Some(Arc::new(Tokens { output, ..Tokens::default() })), ..Measurement::default() }
    }

    /// Wh per output token, for labels it knows; a range of ±50%.
    struct PerToken(EstimatorId, &'static str, f64);

    impl Estimator for PerToken {
        fn id(&self) -> &EstimatorId {
            &self.0
        }
        fn input_type(&self) -> &'static str {
            Tokens::INPUT_TYPE
        }
        fn estimate(&self, label: &str, inputs: &dyn Inputs) -> EnergyEstimate {
            let tokens = inputs.as_any().downcast_ref::<Tokens>().expect("checked");
            if label != self.1 {
                return EnergyEstimate::Unknown;
            }
            #[allow(clippy::cast_precision_loss)]
            let kwh = tokens.output as f64 * self.2 / 1000.0;
            EnergyEstimate::Energy { kwh, range: Some((kwh * 0.5, kwh * 1.5)) }
        }
    }

    fn with_estimator(label: &'static str) -> (Ledger, EnergyFrom) {
        let mut ledger = Ledger::default();
        let id = EstimatorId { name: "per-token".into(), version: "1".into() };
        ledger.add_estimator(Arc::new(PerToken(id, label, 2.0))).unwrap();
        let id = ledger.estimator("per-token", None).unwrap();
        (ledger, EnergyFrom::Estimated(id))
    }

    // AC/EXT-23
    #[test]
    fn energy_at_a_source_with_an_intensity_has_their_product_as_emissions() {
        let mut ledger = Ledger::default();
        let id = ledger.declare("dc", Some(IntensityGiven::Pinned(200.0)), STATED).unwrap().id;
        let entry = ledger.record(id, None, at(), energy(0.5)).unwrap().entry;
        assert_eq!(entry.emissions_g, Some(100.0));
        assert_eq!(entry.intensity_g_per_kwh, Some(200.0));
    }

    // AC/EXT-7, AC/EXT-8, AC/EXT-9, AC/EXT-24
    #[test]
    fn measured_energy_is_labelled_measured_and_taken_as_reported() {
        let mut ledger = Ledger::default();
        let id = ledger.declare("hendrix", Some(IntensityGiven::Pinned(100.0)), MEASURED).unwrap().id;
        let entry = ledger.record(id, Some(SpanId::new(3)), at(), energy(2.0)).unwrap().entry;
        assert_eq!(entry.energy_kwh, Some(2.0));
        assert_eq!(entry.energy_fidelity, Some(Fidelity::Measured));
        assert_eq!(entry.intensity_fidelity, Some(Fidelity::Stated));
        assert_eq!(entry.span, Some(SpanId::new(3)));
    }

    // AC/EXT-7, AC/EXT-10, AC/EXT-24
    #[test]
    fn inputs_at_an_estimated_source_are_modelled_with_the_estimators_range() {
        let (mut ledger, energy_from) = with_estimator("llm");
        let id = ledger.declare("llm", Some(IntensityGiven::Pinned(100.0)), energy_from).unwrap().id;
        let entry = ledger.record(id, None, at(), tokens(500)).unwrap().entry;
        assert_eq!(entry.energy_kwh, Some(1.0));
        assert_eq!(entry.energy_range_kwh, Some((0.5, 1.5)));
        assert_eq!(entry.energy_fidelity, Some(Fidelity::Modelled));
        assert_eq!(entry.emissions_g, Some(100.0));
        let inputs = entry.inputs.unwrap();
        assert_eq!((inputs.input_type.as_str(), inputs.fields["output"]), ("tokens", 500.0));
    }

    // AC/EXT-13, AC/EXT-32
    #[test]
    fn a_label_the_estimator_does_not_cover_is_kept_unestimated_and_warned() {
        let (mut ledger, energy_from) = with_estimator("llm");
        let id = ledger.declare("other", Some(IntensityGiven::Pinned(1.0)), energy_from).unwrap().id;
        let recorded = ledger.record(id, None, at(), tokens(500)).unwrap();
        assert_eq!(recorded.entry.energy_kwh, None);
        assert_eq!(recorded.entry.gaps, [Gap::Unestimated]);
        assert_eq!(recorded.warnings, ["other: inputs not estimated, energy not counted"]);
    }

    // AC/EXT-3
    #[test]
    fn a_zone_is_priced_at_its_countrys_average_as_modelled() {
        let mut ledger = Ledger::default();
        let source = ledger.declare("dc", Some(IntensityGiven::Zone("DK-DK2".into())), STATED).unwrap().new.unwrap();
        let intensity = source.intensity.unwrap();
        assert_eq!(intensity.fidelity, Fidelity::Modelled);
        assert_eq!(Some(intensity.g_per_kwh), carbontracker_providers::national_average("DK"));
    }

    // AC/EXT-4
    #[test]
    fn a_zone_with_no_known_intensity_is_refused() {
        let mut ledger = Ledger::default();
        let refused = ledger.declare("dc", Some(IntensityGiven::Zone("XX".into())), STATED);
        assert_eq!(refused, Err(ExternalError::UnknownZone("XX".into())));
    }

    // AC/EXT-10
    #[test]
    fn an_estimator_no_one_registered_is_refused() {
        let ledger = Ledger::default();
        assert_eq!(ledger.estimator("llm-tokens", None), Err(ExternalError::UnknownEstimator("llm-tokens".into())));
    }

    // AC/EXT-6, AC/EXT-31, AC/EXT-32
    #[test]
    fn energy_without_intensity_counts_with_emissions_absent_and_a_warning() {
        let mut ledger = Ledger::default();
        let id = ledger.declare_for("hendrix", None, STATED).unwrap().id;
        let recorded = ledger.record(id, None, at(), energy(1.0)).unwrap();
        assert_eq!(recorded.entry.energy_kwh, Some(1.0));
        assert_eq!(recorded.entry.emissions_g, None);
        assert_eq!(recorded.entry.gaps, [Gap::EnergyWithoutIntensity]);
        assert_eq!(recorded.warnings, ["hendrix: energy without intensity, emissions not counted"]);
    }

    // AC/EXT-32, AC/EXT-38
    #[test]
    fn inputs_with_no_estimator_are_kept_unestimated_and_warned() {
        let mut ledger = Ledger::default();
        let id = ledger.declare("anthropic/claude", Some(IntensityGiven::Pinned(300.0)), STATED).unwrap().id;
        let recorded = ledger.record(id, None, at(), tokens(420)).unwrap();
        assert_eq!(recorded.entry.inputs.unwrap().fields["output"], 420.0);
        assert_eq!(recorded.entry.energy_kwh, None);
        assert_eq!(recorded.entry.gaps, [Gap::Unestimated]);
        assert_eq!(recorded.warnings, ["anthropic/claude: inputs not estimated, energy not counted"]);
    }

    // AC/EXT-22
    #[test]
    fn inputs_beside_given_energy_are_a_note_with_no_gap() {
        let mut ledger = Ledger::default();
        let id = ledger.declare("hendrix", Some(IntensityGiven::Pinned(50.0)), MEASURED).unwrap().id;
        let mut measurement = tokens(4);
        measurement.energy_kwh = Some(1.2);
        let recorded = ledger.record(id, None, at(), measurement).unwrap();
        assert!(recorded.entry.gaps.is_empty());
        assert!(recorded.warnings.is_empty());
        assert!(recorded.entry.inputs.is_some());
    }

    // AC/EXT-32
    #[test]
    fn emissions_alone_count_with_energy_absent_and_a_warning() {
        let mut ledger = Ledger::default();
        let id = ledger.declare_for("ocr", None, STATED).unwrap().id;
        let measurement = Measurement { emissions_g: Some(12.0), ..Measurement::default() };
        let recorded = ledger.record(id, None, at(), measurement).unwrap();
        assert_eq!(recorded.entry.energy_kwh, None);
        assert_eq!(recorded.entry.emissions_g, Some(12.0));
        assert_eq!(recorded.entry.intensity_fidelity, Some(Fidelity::Stated));
        assert_eq!(recorded.entry.gaps, [Gap::EmissionsWithoutEnergy]);
    }

    // AC/EXT-33
    #[test]
    fn a_gap_is_warned_once_per_source_and_kind_and_counted_every_time() {
        let mut ledger = Ledger::default();
        let a = ledger.declare_for("a", None, STATED).unwrap().id;
        let b = ledger.declare_for("b", None, STATED).unwrap().id;
        let warnings: Vec<usize> = [a, a, b, a]
            .into_iter()
            .map(|id| ledger.record(id, None, at(), energy(1.0)).unwrap().warnings.len())
            .collect();
        assert_eq!(warnings, [1, 0, 1, 0]);
        assert_eq!(ledger.totals().gaps[&Gap::EnergyWithoutIntensity], 4);
    }

    // AC/EXT-34
    #[test]
    fn a_source_declared_without_intensity_is_warned_when_declared_but_not_on_the_spot() {
        let mut ledger = Ledger::default();
        let declared = ledger.declare("hendrix", None, MEASURED).unwrap();
        assert_eq!(declared.warnings, ["hendrix: no intensity, so its emissions will not be counted"]);
        assert!(ledger.declare_for("ocr", None, STATED).unwrap().warnings.is_empty());
    }

    // AC/EXT-16
    #[test]
    fn a_label_names_one_source() {
        let mut ledger = Ledger::default();
        let first = ledger.declare("dc", Some(IntensityGiven::Pinned(1.0)), STATED).unwrap();
        let again = ledger.declare(" dc ", Some(IntensityGiven::Pinned(1.0)), STATED).unwrap();
        assert_eq!((again.id, again.new), (first.id, None));
        let other = ledger.declare("dc", Some(IntensityGiven::Pinned(2.0)), STATED);
        assert_eq!(other, Err(ExternalError::Conflict { label: "dc".into() }));
        let measured = ledger.declare("dc", Some(IntensityGiven::Pinned(1.0)), MEASURED);
        assert_eq!(measured, Err(ExternalError::Conflict { label: "dc".into() }));
    }

    // AC/EXT-20, AC/EXT-21
    #[test]
    fn a_measurement_that_contradicts_itself_or_its_source_is_refused() {
        let (mut ledger, energy_from) = with_estimator("llm");
        let given = ledger.declare("g", None, STATED).unwrap().id;
        let estimated = ledger.declare("llm", None, energy_from).unwrap().id;
        let both = Measurement { energy_kwh: Some(1.0), emissions_g: Some(1.0), ..Measurement::default() };
        assert!(matches!(ledger.record(given, None, at(), Measurement::default()), Err(ExternalError::Empty { .. })));
        assert!(matches!(ledger.record(given, None, at(), energy(-1.0)), Err(ExternalError::Invalid { .. })));
        assert!(matches!(ledger.record(given, None, at(), energy(f64::NAN)), Err(ExternalError::Invalid { .. })));
        assert!(matches!(ledger.record(given, None, at(), both), Err(ExternalError::Both { .. })));
        assert!(matches!(ledger.record(estimated, None, at(), energy(1.0)), Err(ExternalError::NotTaken { what: "energy", .. })));
        assert!(matches!(ledger.record(9, None, at(), energy(1.0)), Err(ExternalError::NoSource(9))));
        assert_eq!(ledger.totals().measurements, 0);
    }

    // AC/EXT-39
    #[test]
    fn the_totals_sum_energy_and_known_emissions_by_fidelity() {
        let mut ledger = Ledger::default();
        let measured = ledger.declare("m", Some(IntensityGiven::Pinned(100.0)), MEASURED).unwrap().id;
        let stated = ledger.declare_for("s", None, STATED).unwrap().id;
        ledger.record(measured, None, at(), energy(1.0)).unwrap();
        ledger.record(stated, None, at(), energy(2.0)).unwrap();
        let totals = ledger.totals();
        assert_eq!((totals.energy_kwh, totals.emissions_g, totals.measurements), (3.0, 100.0, 2));
        assert_eq!(totals.by_fidelity[&Fidelity::Measured], (1.0, 100.0));
        assert_eq!(totals.by_fidelity[&Fidelity::Stated], (2.0, 0.0));
    }
}
