//! External usage: energy and emissions a span caused on hardware this run
//! does not measure, such as a model behind an API or a job another meter
//! read.
//!
//! An [ExternalSource] is a place work runs: a label, the intensity of its
//! grid, and the estimator that says how its energy is known. A [Measurement]
//! is what one span used there. The [Ledger] declares sources, turns each
//! measurement into an [External] entry, says what is missing from it, and
//! keeps the session's sums. It cuts nothing and asks no provider: an entry
//! needs no cut.
//!
//! No factor table is shipped yet: work is kept, and recorded unpriced.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use carbontracker::{Fidelity, SpanId, Timestamp, Work};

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
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Estimator {
    /// Energy as a meter elsewhere read it, times the remote site's `pue`.
    Metered { pue: f64 },
    /// Energy or emissions given with no account of how.
    Stated,
}

impl Estimator {
    fn fidelity(self) -> Fidelity {
        match self {
            Self::Metered { .. } => Fidelity::Measured,
            Self::Stated => Fidelity::Stated,
        }
    }

    fn takes_energy(self) -> bool {
        true
    }

    fn takes_emissions(self) -> bool {
        matches!(self, Self::Stated)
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
    pub estimator: Option<Estimator>,
}

/// What one span used at a source, as the caller gives it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Measurement {
    pub work: Work,
    pub energy_kwh: Option<f64>,
    pub emissions_g: Option<f64>,
}

/// Something missing from an entry. The entry is recorded with that part
/// absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Gap {
    /// Energy at a source with no intensity: emissions not counted.
    EnergyWithoutIntensity,
    /// Work no estimator priced: energy not counted.
    WorkUnpriced,
    /// Emissions given without energy: energy not counted.
    EmissionsWithoutEnergy,
}

impl Gap {
    /// The record's name for it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::EnergyWithoutIntensity => "energy_without_intensity",
            Self::WorkUnpriced => "work_unpriced",
            Self::EmissionsWithoutEnergy => "emissions_without_energy",
        }
    }

    fn warning(self, label: &str) -> String {
        match self {
            Self::EnergyWithoutIntensity => format!("{label}: energy without intensity, emissions not counted"),
            Self::WorkUnpriced => format!("{label}: work without an estimator, not priced"),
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
    pub work: Work,
    pub energy_kwh: Option<f64>,
    pub intensity_g_per_kwh: Option<f64>,
    pub emissions_g: Option<f64>,
    /// The energy's, from the source's estimator.
    pub energy_fidelity: Option<Fidelity>,
    /// The intensity's, from the source.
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
    #[error("a PUE is at least 1, not {0}")]
    Pue(f64),
    #[error("no grid intensity is known for zone {0}")]
    UnknownZone(String),
    #[error("{label} is already an external source with another intensity or estimator")]
    Conflict { label: String },
    #[error("no external source {0}")]
    NoSource(u32),
    #[error("{label}: a measurement needs work, energy or emissions")]
    Empty { label: String },
    #[error("{label}: give energy or emissions, not both")]
    Both { label: String },
    #[error("{label}: its estimator takes no {what}")]
    NotTaken { label: String, what: &'static str },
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

/// A run's external sources and the session's sums. Holds nothing per entry
/// or per span.
#[derive(Debug, Default)]
pub struct Ledger {
    sources: Vec<ExternalSource>,
    by_label: HashMap<String, u32>,
    warned: HashSet<(u32, Gap)>,
    totals: Totals,
}

impl Ledger {
    /// Declares a source, or finds the one `label` already names.
    ///
    /// # Errors
    ///
    /// No label, an invalid figure or PUE, a zone with no known intensity, or
    /// a label already declared with another intensity or estimator.
    pub fn declare(
        &mut self,
        label: &str,
        given: Option<IntensityGiven>,
        estimator: Option<Estimator>,
    ) -> Result<Declared, ExternalError> {
        let label = label.trim();
        if label.is_empty() {
            return Err(ExternalError::NoLabel);
        }
        let intensity = given.as_ref().map(resolve).transpose()?;
        if let Some(Estimator::Metered { pue }) = estimator
            && !(pue.is_finite() && pue >= 1.0)
        {
            return Err(ExternalError::Pue(pue));
        }
        if let Some(&id) = self.by_label.get(label) {
            let known = &self.sources[id as usize];
            if known.given != given || known.estimator != estimator {
                return Err(ExternalError::Conflict { label: label.to_owned() });
            }
            return Ok(Declared { id, new: None, warnings: Vec::new() });
        }
        let id = u32::try_from(self.sources.len()).expect("fewer than 2^32 sources");
        let source = ExternalSource { id, label: label.to_owned(), given, intensity, estimator };
        let mut warnings = Vec::new();
        if estimator.is_some() && intensity.is_none() {
            warnings.push(format!("{label}: no intensity, so its emissions will not be counted"));
        }
        self.by_label.insert(source.label.clone(), id);
        self.sources.push(source.clone());
        Ok(Declared { id, new: Some(source), warnings })
    }

    /// Declares a source for a measurement given with a label in place of a
    /// source. With energy or emissions and no estimator, it takes `Stated`.
    /// Warns nothing: the measurement's gaps are warned with it.
    ///
    /// # Errors
    ///
    /// As [Ledger::declare].
    pub fn declare_for(
        &mut self,
        label: &str,
        given: Option<IntensityGiven>,
        estimator: Option<Estimator>,
        measurement: &Measurement,
    ) -> Result<Declared, ExternalError> {
        let usage_given = measurement.energy_kwh.is_some() || measurement.emissions_g.is_some();
        let estimator = estimator.or(usage_given.then_some(Estimator::Stated));
        // The measurement's own warning says the same, at once.
        let declared = self.declare(label, given, estimator)?;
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
    /// energy and emissions both given; or a figure the source's estimator
    /// does not take.
    pub fn record(
        &mut self,
        id: u32,
        span: Option<SpanId>,
        at: Timestamp,
        measurement: Measurement,
    ) -> Result<Recorded, ExternalError> {
        let source = self.sources.get(id as usize).ok_or(ExternalError::NoSource(id))?.clone();
        let label = source.label.as_str();
        let Measurement { work, energy_kwh, emissions_g } = measurement;
        for entry in work.entries() {
            check(&format!("work {}", entry.kind), entry.amount)?;
        }
        if let Some(value) = energy_kwh {
            check("energy_kwh", value)?;
        }
        if let Some(value) = emissions_g {
            check("emissions_g", value)?;
        }
        if work.is_empty() && energy_kwh.is_none() && emissions_g.is_none() {
            return Err(ExternalError::Empty { label: label.to_owned() });
        }
        if energy_kwh.is_some() && emissions_g.is_some() {
            return Err(ExternalError::Both { label: label.to_owned() });
        }
        let taken = |what: &'static str, takes: fn(Estimator) -> bool| match source.estimator {
            Some(estimator) if takes(estimator) => Ok(estimator),
            _ => Err(ExternalError::NotTaken { label: label.to_owned(), what }),
        };
        let mut gaps = Vec::new();
        let (energy, emissions, intensity, energy_fidelity, intensity_fidelity) = if let Some(kwh) = energy_kwh {
            let estimator = taken("energy", Estimator::takes_energy)?;
            let kwh = match estimator {
                Estimator::Metered { pue } => kwh * pue,
                Estimator::Stated => kwh,
            };
            match source.intensity {
                Some(Intensity { g_per_kwh, fidelity }) => {
                    (Some(kwh), Some(kwh * g_per_kwh), Some(g_per_kwh), Some(estimator.fidelity()), Some(fidelity))
                }
                None => {
                    gaps.push(Gap::EnergyWithoutIntensity);
                    (Some(kwh), None, None, Some(estimator.fidelity()), None)
                }
            }
        } else if let Some(grams) = emissions_g {
            let estimator = taken("emissions", Estimator::takes_emissions)?;
            gaps.push(Gap::EmissionsWithoutEnergy);
            (None, Some(grams), None, None, Some(estimator.fidelity()))
        } else {
            // Work alone: no estimator shipped prices it.
            gaps.push(Gap::WorkUnpriced);
            (None, None, None, None, None)
        };
        let entry = External {
            source: id,
            span,
            at,
            work,
            energy_kwh: energy,
            intensity_g_per_kwh: intensity,
            emissions_g: emissions,
            energy_fidelity,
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

    /// The session's sums so far.
    pub fn totals(&self) -> &Totals {
        &self.totals
    }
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
    use super::*;

    fn at() -> Timestamp {
        Timestamp::default()
    }

    fn energy(kwh: f64) -> Measurement {
        Measurement { energy_kwh: Some(kwh), ..Measurement::default() }
    }

    fn work(kind: &str, amount: f64) -> Measurement {
        Measurement { work: Work::of(kind, amount), ..Measurement::default() }
    }

    // AC/EXT-23
    #[test]
    fn energy_at_a_source_with_an_intensity_has_their_product_as_emissions() {
        let mut ledger = Ledger::default();
        let id = ledger.declare("dc", Some(IntensityGiven::Pinned(200.0)), Some(Estimator::Stated)).unwrap().id;
        let entry = ledger.record(id, None, at(), energy(0.5)).unwrap().entry;
        assert_eq!(entry.emissions_g, Some(100.0));
        assert_eq!(entry.intensity_g_per_kwh, Some(200.0));
    }

    // AC/EXT-7, AC/EXT-9, AC/EXT-24
    #[test]
    fn metered_energy_is_measured_and_takes_the_remote_pue() {
        let mut ledger = Ledger::default();
        let id = ledger
            .declare("hendrix", Some(IntensityGiven::Pinned(100.0)), Some(Estimator::Metered { pue: 1.5 }))
            .unwrap()
            .id;
        let entry = ledger.record(id, Some(SpanId::new(3)), at(), energy(2.0)).unwrap().entry;
        assert_eq!(entry.energy_kwh, Some(3.0));
        assert_eq!(entry.energy_fidelity, Some(Fidelity::Measured));
        assert_eq!(entry.intensity_fidelity, Some(Fidelity::Stated));
        assert_eq!(entry.span, Some(SpanId::new(3)));
    }

    // AC/EXT-3
    #[test]
    fn a_zone_is_priced_at_its_countrys_average_as_modelled() {
        let mut ledger = Ledger::default();
        let source = ledger.declare("dc", Some(IntensityGiven::Zone("DK-DK2".into())), None).unwrap().new.unwrap();
        let intensity = source.intensity.unwrap();
        assert_eq!(intensity.fidelity, Fidelity::Modelled);
        assert_eq!(Some(intensity.g_per_kwh), carbontracker_providers::national_average("DK"));
    }

    // AC/EXT-4
    #[test]
    fn a_zone_with_no_known_intensity_is_refused() {
        let mut ledger = Ledger::default();
        let refused = ledger.declare("dc", Some(IntensityGiven::Zone("XX".into())), None);
        assert_eq!(refused, Err(ExternalError::UnknownZone("XX".into())));
    }

    // AC/EXT-6, AC/EXT-31, AC/EXT-32
    #[test]
    fn energy_without_intensity_counts_with_emissions_absent_and_a_warning() {
        let mut ledger = Ledger::default();
        let id = ledger.declare("hendrix", None, Some(Estimator::Stated)).unwrap().id;
        let recorded = ledger.record(id, None, at(), energy(1.0)).unwrap();
        assert_eq!(recorded.entry.energy_kwh, Some(1.0));
        assert_eq!(recorded.entry.emissions_g, None);
        assert_eq!(recorded.entry.gaps, [Gap::EnergyWithoutIntensity]);
        assert_eq!(recorded.warnings, ["hendrix: energy without intensity, emissions not counted"]);
    }

    // AC/EXT-32, AC/EXT-38
    #[test]
    fn work_with_no_estimator_is_kept_unpriced_and_warned() {
        let mut ledger = Ledger::default();
        let id = ledger.declare("anthropic/claude", Some(IntensityGiven::Pinned(300.0)), None).unwrap().id;
        let recorded = ledger.record(id, None, at(), work("output_tokens", 420.0)).unwrap();
        assert_eq!(recorded.entry.work, Work::of("output_tokens", 420.0));
        assert_eq!(recorded.entry.energy_kwh, None);
        assert_eq!(recorded.entry.gaps, [Gap::WorkUnpriced]);
        assert_eq!(recorded.warnings, ["anthropic/claude: work without an estimator, not priced"]);
    }

    // AC/EXT-22
    #[test]
    fn work_beside_energy_is_a_note_with_no_gap() {
        let mut ledger = Ledger::default();
        let id = ledger.declare("hendrix", Some(IntensityGiven::Pinned(50.0)), Some(Estimator::Metered { pue: 1.0 })).unwrap().id;
        let mut measurement = work("gpu_hours", 4.0);
        measurement.energy_kwh = Some(1.2);
        let recorded = ledger.record(id, None, at(), measurement).unwrap();
        assert!(recorded.entry.gaps.is_empty());
        assert!(recorded.warnings.is_empty());
        assert_eq!(recorded.entry.work, Work::of("gpu_hours", 4.0));
    }

    // AC/EXT-32
    #[test]
    fn emissions_alone_count_with_energy_absent_and_a_warning() {
        let mut ledger = Ledger::default();
        let id = ledger.declare("ocr", None, Some(Estimator::Stated)).unwrap().id;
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
        let a = ledger.declare("a", None, Some(Estimator::Stated)).unwrap().id;
        let b = ledger.declare("b", None, Some(Estimator::Stated)).unwrap().id;
        let warnings: Vec<usize> = [a, a, b, a]
            .into_iter()
            .map(|id| ledger.record(id, None, at(), energy(1.0)).unwrap().warnings.len())
            .collect();
        assert_eq!(warnings, [1, 0, 1, 0]);
        assert_eq!(ledger.totals().gaps[&Gap::EnergyWithoutIntensity], 4);
    }

    // AC/EXT-34
    #[test]
    fn an_estimator_without_intensity_is_warned_when_declared() {
        let mut ledger = Ledger::default();
        let declared = ledger.declare("hendrix", None, Some(Estimator::Metered { pue: 1.1 })).unwrap();
        assert_eq!(declared.warnings, ["hendrix: no intensity, so its emissions will not be counted"]);
    }

    // AC/EXT-16
    #[test]
    fn a_label_names_one_source() {
        let mut ledger = Ledger::default();
        let first = ledger.declare("dc", Some(IntensityGiven::Pinned(1.0)), None).unwrap();
        let again = ledger.declare(" dc ", Some(IntensityGiven::Pinned(1.0)), None).unwrap();
        assert_eq!((again.id, again.new), (first.id, None));
        let other = ledger.declare("dc", Some(IntensityGiven::Pinned(2.0)), None);
        assert_eq!(other, Err(ExternalError::Conflict { label: "dc".into() }));
    }

    // AC/EXT-25, AC/EXT-26
    #[test]
    fn a_label_with_energy_and_no_estimator_takes_stated() {
        let mut ledger = Ledger::default();
        let declared = ledger.declare_for("ocr", None, None, &energy(0.02)).unwrap();
        assert_eq!(declared.new.unwrap().estimator, Some(Estimator::Stated));
        let declared = ledger.declare_for("llm", None, None, &work("input_tokens", 1.0)).unwrap();
        assert_eq!(declared.new.unwrap().estimator, None);
    }

    // AC/EXT-20, AC/EXT-21
    #[test]
    fn a_measurement_that_contradicts_itself_or_its_source_is_refused() {
        let mut ledger = Ledger::default();
        let metered = ledger.declare("m", None, Some(Estimator::Metered { pue: 1.0 })).unwrap().id;
        let bare = ledger.declare("w", None, None).unwrap().id;
        let emissions = Measurement { emissions_g: Some(1.0), ..Measurement::default() };
        let both = Measurement { energy_kwh: Some(1.0), emissions_g: Some(1.0), ..Measurement::default() };
        assert!(matches!(ledger.record(metered, None, at(), Measurement::default()), Err(ExternalError::Empty { .. })));
        assert!(matches!(ledger.record(metered, None, at(), energy(-1.0)), Err(ExternalError::Invalid { .. })));
        assert!(matches!(ledger.record(metered, None, at(), energy(f64::NAN)), Err(ExternalError::Invalid { .. })));
        assert!(matches!(ledger.record(metered, None, at(), emissions), Err(ExternalError::NotTaken { what: "emissions", .. })));
        assert!(matches!(ledger.record(metered, None, at(), both), Err(ExternalError::Both { .. })));
        assert!(matches!(ledger.record(bare, None, at(), energy(1.0)), Err(ExternalError::NotTaken { what: "energy", .. })));
        assert!(matches!(ledger.record(9, None, at(), energy(1.0)), Err(ExternalError::NoSource(9))));
        assert_eq!(ledger.totals().measurements, 0);
    }

    // AC/EXT-39
    #[test]
    fn the_totals_sum_energy_and_known_emissions_by_fidelity() {
        let mut ledger = Ledger::default();
        let metered = ledger.declare("m", Some(IntensityGiven::Pinned(100.0)), Some(Estimator::Metered { pue: 1.0 })).unwrap().id;
        let stated = ledger.declare("s", None, Some(Estimator::Stated)).unwrap().id;
        ledger.record(metered, None, at(), energy(1.0)).unwrap();
        ledger.record(stated, None, at(), energy(2.0)).unwrap();
        let totals = ledger.totals();
        assert_eq!((totals.energy_kwh, totals.emissions_g, totals.measurements), (3.0, 100.0, 2));
        assert_eq!(totals.by_fidelity[&Fidelity::Measured], (1.0, 100.0));
        assert_eq!(totals.by_fidelity[&Fidelity::Stated], (2.0, 0.0));
    }
}
