//! Converts engine events into [record] lines, in the current format. This is
//! the only module that depends on both the engine types and the record types.
//!
//! Every engine enum is mapped with an exhaustive `match`, never `to_string()`
//! or `Display`, so a new engine variant fails to compile here until the
//! record decides what it writes. A `_ =>` arm would swallow it, so the lints
//! below refuse one (Clippy reports a `_` that stands for a single variant
//! under the second); they also refuse a `#[non_exhaustive]` enum, which
//! can't be matched without one. AC/REC-31
#![deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use carbontracker::{
    CatalogReport, Failure, Fidelity, GridLocation, IntensityUnit, Observation, PowerDomain, PowerScope, ProviderError, ReportWarning,
    SampleKind, SessionReport, Skip, SourceDescription, SourceId, SourceSelection, SpanReport, Timestamp, TrackerEvent,
    Usage, Work,
};
use carbontracker_providers::{Location, Measure, Resolution, Verdict};

use crate::domain::external::{self, EnergyFrom, External, ExternalSource, Gap, IntensityGiven, Totals};
use crate::domain::item::Outcome;
use crate::domain::record::{self, Line};

/// A catalog source no probe candidate serves, so the record can't say whose
/// it is. Probing gives every source one; only a catalog built by hand lacks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoProvider(pub SourceId);

impl fmt::Display for NoProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "source {} has no provider", self.0)
    }
}

impl std::error::Error for NoProvider {}

/// Converts one session's catalog, events and outcome into record lines.
#[derive(Default)]
pub struct Encoder {
    /// Each power source's intensity source, for the session line.
    pairs: HashMap<SourceId, SourceId>,
    /// The external usage so far, for the session line.
    external: Totals,
}

impl Encoder {
    /// Encodes the catalog, each source with the probe candidate that serves
    /// it, from `served_by`.
    ///
    /// # Errors
    ///
    /// [NoProvider] for a source `served_by` doesn't name a candidate for.
    pub fn catalog(&mut self, catalog: &CatalogReport, served_by: &HashMap<SourceId, &str>) -> Result<Line, NoProvider> {
        self.pairs = catalog.pairs.clone();
        let mut sources: Vec<_> = catalog.sources.iter().collect();
        sources.sort_by_key(|(id, _)| **id);
        let sources = sources
            .into_iter()
            .map(|(&id, description)| Ok(source(id, served_by.get(&id).ok_or(NoProvider(id))?, description)))
            .collect::<Result<_, _>>()?;
        Ok(Line::Catalog(record::Catalog {
            sources,
            pairs: catalog.pairs.iter().map(|(power, intensity)| (power.to_string(), intensity.to_string())).collect(),
        }))
    }

    /// Encodes an event, with its timestamp if the event carries one.
    pub fn event(&self, event: &TrackerEvent) -> (Option<Timestamp>, Line) {
        match event {
            TrackerEvent::ReadoutLanded { outcomes, .. } => {
                let mut readout = record::Readout {
                    samples: BTreeMap::new(),
                    unchanged: BTreeSet::new(),
                    skipped: BTreeMap::new(),
                    failed: BTreeMap::new(),
                };
                for (id, outcome) in outcomes.iter() {
                    match outcome {
                        Observation::Samples(samples) => {
                            let points = samples
                                .iter()
                                .map(|sample| (*sample.observed_at(), sample.value()))
                                .collect();
                            readout.samples.insert(id.to_string(), points);
                        }
                        Observation::Unchanged => {
                            readout.unchanged.insert(id.to_string());
                        }
                        Observation::Skipped(skip) => {
                            readout.skipped.insert(id.to_string(), skipped(*skip));
                        }
                        Observation::Failed(failure) => {
                            readout.failed.insert(id.to_string(), failed(failure));
                        }
                    }
                }
                (None, Line::Readout(readout))
            }
            TrackerEvent::SpanStarted {
                span,
                name,
                parent,
                selection,
                at,
            } => (
                Some(*at),
                Line::SpanStarted(record::SpanStarted {
                    span: span.get() as u64,
                    name: name.clone(),
                    parent: parent.map(|parent| parent.get() as u64),
                    billed: billed(selection),
                }),
            ),
            TrackerEvent::SpanStopped { span, work, at } => (
                Some(*at),
                Line::SpanStopped(record::SpanStopped {
                    span: span.get() as u64,
                    work: entries(work),
                }),
            ),
            TrackerEvent::Marked { span, work, at } => (
                Some(*at),
                Line::Marked(record::Marked {
                    span: span.get() as u64,
                    work: entries(work),
                }),
            ),
            TrackerEvent::CommandRefused { span, error } => (
                None,
                Line::Refused(record::Refused {
                    span: span.get() as u64,
                    error: error.to_string(),
                }),
            ),
            TrackerEvent::SpanSettled { report } => (None, Line::SpanSettled(settled(report))),
            TrackerEvent::SessionEnded { report } => (None, Line::Session(self.session(report))),
        }
    }

    /// Encodes how the run ended.
    pub fn outcome(&self, outcome: &Outcome) -> Line {
        let (ended, epochs_done, code, signal) = match *outcome {
            Outcome::Completed { epochs_done } => {
                (record::Ended::Completed, epochs_done, None, None)
            }
            Outcome::Monitored { epochs_done } => {
                (record::Ended::Monitored, Some(epochs_done), None, None)
            }
            Outcome::Interrupted { epochs_done } => {
                (record::Ended::Interrupted, epochs_done, None, None)
            }
            Outcome::Failed { epochs_done } => (record::Ended::Failed, epochs_done, None, None),
            Outcome::Exited { code } => (record::Ended::Exited, None, Some(code), None),
            Outcome::Signalled { signal } => (record::Ended::Signalled, None, None, Some(signal)),
        };
        Line::Outcome(record::Outcome {
            ended,
            epochs_done,
            code,
            signal,
        })
    }

    /// Encodes an external source's declaration.
    pub fn external_source(&self, source: &ExternalSource) -> Line {
        let intensity = source.given.as_ref().zip(source.intensity).map(|(given, intensity)| match given {
            IntensityGiven::Pinned(g_per_kwh) => record::ExternalIntensity::Pinned { g_per_kwh: *g_per_kwh },
            IntensityGiven::Zone(zone) => record::ExternalIntensity::Zone { zone: zone.clone(), g_per_kwh: intensity.g_per_kwh },
        });
        let energy = match &source.energy {
            EnergyFrom::Given { measured } => record::ExternalEnergy::Given { measured: *measured },
            EnergyFrom::Estimated(id) => {
                record::ExternalEnergy::Estimated { name: id.name.clone(), version: id.version.clone() }
            }
        };
        Line::ExternalSource(record::ExternalSource { id: source.id, label: source.label.clone(), intensity, energy })
    }

    /// Encodes an external measurement, with its timestamp, and adds it to
    /// the session's external usage.
    pub fn external(&mut self, entry: &External) -> (Option<Timestamp>, Line) {
        self.external.add(entry);
        let line = record::External {
            source: entry.source,
            span: entry.span.map(|span| span.get() as u64),
            inputs: entry.inputs.as_ref().map(|inputs| record::ExternalInputs {
                input_type: inputs.input_type.clone(),
                fields: inputs.fields.clone(),
            }),
            energy_kwh: entry.energy_kwh,
            energy_low_kwh: entry.energy_range_kwh.map(|(low, _)| low),
            energy_high_kwh: entry.energy_range_kwh.map(|(_, high)| high),
            intensity_g_per_kwh: entry.intensity_g_per_kwh,
            emissions_g: entry.emissions_g,
            energy_fidelity: entry.energy_fidelity.map(fidelity),
            intensity_fidelity: entry.intensity_fidelity.map(fidelity),
            gaps: entry.gaps.iter().copied().map(gap).collect(),
        };
        (Some(entry.at), Line::External(line))
    }

    fn session(&self, report: &SessionReport) -> record::Session {
        let (energy_kwh, emissions_g) = kwh_and_grams(report.total);
        record::Session {
            duration_s: report.duration.as_secs_f64(),
            energy_kwh,
            emissions_g,
            claimed: usage(report.claimed),
            unclaimed: usage(report.unclaimed),
            per_source: per_source(&report.per_source),
            samples: samples(&report.samples),
            intensities: self.intensities(report),
            warnings: warnings(&report.warnings),
            external: external_totals(&self.external),
        }
    }
}

/// The session's external usage; `None` when nothing was measured.
pub fn external_totals(totals: &Totals) -> Option<record::ExternalTotals> {
    (totals.measurements > 0).then(|| record::ExternalTotals {
        energy_kwh: totals.energy_kwh,
        emissions_g: totals.emissions_g,
        measurements: totals.measurements,
        by_fidelity: totals
            .by_fidelity
            .iter()
            .map(|(&kind, &(energy_kwh, emissions_g))| {
                (fidelity(kind), record::Usage { energy_kwh, emissions_g: Some(emissions_g) })
            })
            .collect(),
        gaps: totals.gaps.iter().map(|(&kind, &count)| (gap(kind), count)).collect(),
    })
}

fn gap(gap: Gap) -> record::ExternalGap {
    match gap {
        external::Gap::EnergyWithoutIntensity => record::ExternalGap::EnergyWithoutIntensity,
        external::Gap::Unestimated => record::ExternalGap::Unestimated,
        external::Gap::EmissionsWithoutEnergy => record::ExternalGap::EmissionsWithoutEnergy,
    }
}

impl Encoder {
    /// Each intensity in `report`, ordered by id, with the mean over the power
    /// sources paired with it.
    fn intensities(&self, report: &SessionReport) -> Vec<record::Intensity> {
        let mut intensities: Vec<_> = report.intensities.iter().collect();
        intensities.sort_by_key(|(id, _)| **id);
        intensities
            .into_iter()
            .map(|(&id, _)| {
                let (mut kwh, mut grams) = (0.0, 0.0);
                for (power, usage) in &report.per_source {
                    if self.pairs.get(power) == Some(&id)
                        && let (k, Some(g)) = kwh_and_grams(*usage)
                    {
                        kwh += k;
                        grams += g;
                    }
                }
                record::Intensity { source: id.to_string(), mean_g_per_kwh: (kwh > 0.0).then(|| grams / kwh) }
            })
            .collect()
    }
}

fn settled(report: &SpanReport) -> record::SpanSettled {
    let (energy_kwh, emissions_g) = kwh_and_grams(report.total);
    let (exclusive_energy_kwh, exclusive_emissions_g) = kwh_and_grams(report.exclusive);
    record::SpanSettled {
        span: report.span_id.get() as u64,
        name: report.span_name.clone(),
        duration_s: report.duration.as_secs_f64(),
        energy_kwh,
        emissions_g,
        exclusive_energy_kwh,
        exclusive_emissions_g,
        per_source: per_source(&report.per_source),
        samples: samples(&report.samples),
        warnings: warnings(&report.warnings),
    }
}

fn source(id: SourceId, provider: &str, description: &SourceDescription) -> record::Source {
    let id = id.to_string();
    let provider = provider.to_owned();
    match description {
        SourceDescription::Power { device_name, domain: power_domain, scope, sample_kind, fidelity: how } => {
            record::Source::Power {
                id,
                provider,
                device: device_name.clone(),
                domain: domain(*power_domain),
                scope: match scope {
                    PowerScope::DeviceTotal => record::Scope::DeviceTotal,
                    PowerScope::Process { .. } => record::Scope::Process,
                    PowerScope::Job { .. } => record::Scope::Job,
                    PowerScope::Container { .. } => record::Scope::Container,
                },
                unit: match sample_kind {
                    SampleKind::Instant | SampleKind::Held => record::PowerUnit::Watts,
                    SampleKind::Total => record::PowerUnit::Joules,
                },
                fidelity: fidelity(*how),
            }
        }
        SourceDescription::Intensity { location, fidelity: how, unit: counts } => record::Source::Intensity {
            id,
            provider,
            location: location.as_ref().map(grid),
            unit: intensity_unit(*counts),
            fidelity: fidelity(*how),
        },
    }
}

fn intensity_unit(unit: IntensityUnit) -> record::IntensityUnit {
    match unit {
        IntensityUnit::GramsCo2 => record::IntensityUnit::GramsCo2,
        IntensityUnit::GramsCo2eq => record::IntensityUnit::GramsCo2eq,
    }
}

fn fidelity(fidelity: Fidelity) -> record::Fidelity {
    match fidelity {
        Fidelity::Measured => record::Fidelity::Measured,
        Fidelity::Stated => record::Fidelity::Stated,
        Fidelity::Modelled => record::Fidelity::Modelled,
        Fidelity::Assumed => record::Fidelity::Assumed,
    }
}

/// A report's warnings as data: their kind and the ids of the sources they
/// concern.
fn warnings(warnings: &[ReportWarning]) -> Vec<record::Warning> {
    warnings.iter().map(warning).collect()
}

fn warning(warning: &ReportWarning) -> record::Warning {
    let (kind, samples, sources) = match warning {
        ReportWarning::ThinCoverage { samples, sources } => {
            (record::WarningKind::ThinCoverage, Some(*samples as u64), sources.as_slice())
        }
        ReportWarning::NoIntensity { sources } => (record::WarningKind::NoIntensity, None, sources.as_slice()),
        ReportWarning::HeldIntensity { sources } => (record::WarningKind::HeldIntensity, None, sources.as_slice()),
        ReportWarning::Estimated { sources } => (record::WarningKind::Estimated, None, sources.as_slice()),
        ReportWarning::NoSelectedSources => (record::WarningKind::NoSelectedSources, None, [].as_slice()),
    };
    record::Warning { kind, samples, sources: sources.iter().map(ToString::to_string).collect() }
}

fn skipped(skip: Skip) -> record::Skip {
    match skip {
        Skip::Cooldown => record::Skip::Cooldown,
        Skip::Busy => record::Skip::Busy,
    }
}

fn failed(failure: &Failure) -> record::Failed {
    let (failure, error, detail) = match failure {
        Failure::Provider(error) => {
            let (kind, detail) = match error {
                ProviderError::Unavailable(detail) => (record::ProviderError::Unavailable, detail),
                ProviderError::Denied(detail) => (record::ProviderError::Denied, detail),
                ProviderError::RateLimited(detail) => (record::ProviderError::RateLimited, detail),
                ProviderError::Invalid(detail) => (record::ProviderError::Invalid, detail),
            };
            (record::Failure::Provider, Some(kind), Some(detail.clone()))
        }
        Failure::Unanswered => (record::Failure::Unanswered, None, None),
        Failure::TimedOut => (record::Failure::TimedOut, None, None),
        Failure::Stalled => (record::Failure::Stalled, None, None),
        Failure::Panicked(message) => (record::Failure::Panicked, None, Some(message.clone())),
        Failure::Retired => (record::Failure::Retired, None, None),
    };
    record::Failed { failure, error, detail }
}

/// Converts a grid location to its record form.
pub fn grid(location: &GridLocation) -> record::Grid {
    match location {
        GridLocation::Zone { zone_id } => record::Grid::Zone(zone_id.clone()),
        GridLocation::Country { country_code } => {
            record::Grid::Country(country_code.to_uppercase())
        }
        GridLocation::Coordinates {
            latitude,
            longitude,
        } => record::Grid::Coordinates([*latitude, *longitude]),
        GridLocation::DataCenter {
            cloud_provider,
            region,
        } => record::Grid::DataCenter {
            provider: cloud_provider.clone(),
            region: region.clone(),
        },
        GridLocation::Global => record::Grid::Global,
    }
}

/// The record form of a power domain.
pub fn domain(domain: PowerDomain) -> record::Domain {
    match domain {
        PowerDomain::Cpu => record::Domain::Cpu,
        PowerDomain::Gpu => record::Domain::Gpu,
        PowerDomain::Ram => record::Domain::Ram,
        PowerDomain::Ane => record::Domain::Ane,
        PowerDomain::System => record::Domain::System,
    }
}

fn entries(work: &Work) -> Vec<record::WorkEntry> {
    work.entries()
        .iter()
        .map(|entry| record::WorkEntry { kind: entry.kind.clone(), amount: entry.amount })
        .collect()
}

fn billed(selection: &SourceSelection) -> record::Billed {
    match selection {
        SourceSelection::All => record::Billed::All,
        SourceSelection::Domains(domains) => {
            record::Billed::Domains(domains.iter().copied().map(domain).collect())
        }
        SourceSelection::Sources(ids) => {
            record::Billed::Sources(ids.iter().map(ToString::to_string).collect())
        }
    }
}

fn per_source(usages: &HashMap<SourceId, Usage>) -> BTreeMap<String, record::Usage> {
    usages
        .iter()
        .map(|(id, used)| (id.to_string(), usage(*used)))
        .collect()
}

fn usage(usage: Usage) -> record::Usage {
    let (energy_kwh, emissions_g) = kwh_and_grams(usage);
    record::Usage {
        energy_kwh,
        emissions_g,
    }
}

fn kwh_and_grams(usage: Usage) -> (f64, Option<f64>) {
    (usage.energy.to_kilowatt_hours().get(), usage.emissions.map(|grams| grams.get()))
}

fn samples(samples: &HashMap<SourceId, usize>) -> BTreeMap<String, u64> {
    samples.iter().map(|(id, &n)| (id.to_string(), n as u64)).collect()
}

/// What probing found, for the record's `probe` line.
pub fn probe(resolution: &Resolution) -> record::Probe {
    let candidates = resolution
        .candidates()
        .iter()
        .map(|candidate| {
            let mut recorded = record::Candidate {
                name: candidate.name.to_owned(),
                verdict: record::Verdict::Serving,
                sources: Vec::new(),
                location: None,
                forecast: None,
            };
            match &candidate.verdict {
                Verdict::Serving(sources) => recorded.sources = sources.iter().map(ToString::to_string).collect(),
                Verdict::Located(found) => recorded.location = location(Some(found)),
                Verdict::Forecasting { location, fidelity: how, horizon } => {
                    recorded.forecast = Some(record::Forecast {
                        location: location.as_ref().map(grid),
                        fidelity: fidelity(*how),
                        horizon_s: horizon.as_secs_f64(),
                    });
                }
                Verdict::Declined(_) => recorded.verdict = record::Verdict::Declined,
                Verdict::Covered => recorded.verdict = record::Verdict::Covered,
                Verdict::NotWanted => recorded.verdict = record::Verdict::NotWanted,
            }
            recorded
        })
        .collect();
    record::Probe { candidates }
}

/// Where probing knew the host to be, for the record's `run` line.
pub fn location(location: Option<&Location>) -> Option<record::Location> {
    Some(match location? {
        Location::Stated(location) => record::Location::Stated(grid(location)),
        Location::Estimated(estimate) => record::Location::Estimated {
            country: estimate.country.as_str().to_owned(),
            coordinates: estimate
                .coordinates
                .map(|at| [at.latitude(), at.longitude()]),
            by: estimate.by.to_owned(),
        },
    })
}

/// The power domains measured, for the record's `run` line; `None` for all.
pub fn components(measure: &Measure) -> Option<Vec<record::Domain>> {
    match measure {
        Measure::All => None,
        Measure::Only(domains) => Some(domains.iter().copied().map(domain).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed_as(failure: Failure) -> (record::Failure, Option<record::ProviderError>, Option<String>) {
        let record::Failed { failure, error, detail } = failed(&failure);
        (failure, error, detail)
    }

    /// AC/REC-17
    #[test]
    fn every_observation_is_recorded_by_its_name() {
        assert_eq!((skipped(Skip::Cooldown), skipped(Skip::Busy)), (record::Skip::Cooldown, record::Skip::Busy));
        for (error, kind, detail) in [
            (ProviderError::Unavailable("down".into()), record::ProviderError::Unavailable, "down"),
            (ProviderError::Denied("bad key".into()), record::ProviderError::Denied, "bad key"),
            (ProviderError::RateLimited("429".into()), record::ProviderError::RateLimited, "429"),
            (ProviderError::Invalid("NaN".into()), record::ProviderError::Invalid, "NaN"),
        ] {
            assert_eq!(failed_as(Failure::Provider(error)), (record::Failure::Provider, Some(kind), Some(detail.to_owned())));
        }
        for (failure, recorded) in [
            (Failure::Unanswered, record::Failure::Unanswered),
            (Failure::TimedOut, record::Failure::TimedOut),
            (Failure::Stalled, record::Failure::Stalled),
            (Failure::Retired, record::Failure::Retired),
        ] {
            assert_eq!(failed_as(failure), (recorded, None, None));
        }
        assert_eq!(
            failed_as(Failure::Panicked("boom".into())),
            (record::Failure::Panicked, None, Some("boom".to_owned()))
        );
    }

    /// A warning names its sources by id, never by label.
    /// AC/REC-31
    #[test]
    fn every_warning_is_recorded_as_data() {
        let ram = SourceId::new(carbontracker::ProviderId(3), 1);
        let sources = || vec![ram];
        let recorded = |kind, samples| record::Warning { kind, samples, sources: vec!["3.1".to_owned()] };
        for (given, expected) in [
            (ReportWarning::ThinCoverage { samples: 1, sources: sources() }, recorded(record::WarningKind::ThinCoverage, Some(1))),
            (ReportWarning::NoIntensity { sources: sources() }, recorded(record::WarningKind::NoIntensity, None)),
            (ReportWarning::HeldIntensity { sources: sources() }, recorded(record::WarningKind::HeldIntensity, None)),
            (ReportWarning::Estimated { sources: sources() }, recorded(record::WarningKind::Estimated, None)),
        ] {
            assert_eq!(warning(&given), expected);
        }
        assert_eq!(
            warning(&ReportWarning::NoSelectedSources),
            record::Warning { kind: record::WarningKind::NoSelectedSources, samples: None, sources: Vec::new() }
        );
    }
}
