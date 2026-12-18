//! What a span and its descendants used.

use std::collections::HashMap;
use std::time::Duration;

use super::{ReportWarning, sum};
use crate::domain::accounting::Usage;
use crate::domain::source::{SourceDescription, SourceSelection, independent_sources};
use crate::domain::{Fidelity, SourceCatalog, SourceId, SpanId};

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct SpanReport {
    pub span_id: SpanId,
    /// A label; it may repeat across spans.
    pub span_name: String,
    /// Per source, descendants included.
    pub per_source: HashMap<SourceId, Usage>,
    pub sources: HashMap<SourceId, SourceDescription>,
    /// Over the sources nothing else subsumes, descendants included. Not the
    /// sum of `per_source`: on an Apple SoC the `System` rail already contains
    /// CPU, GPU, ANE and RAM.
    pub total: Usage,
    /// What the span used itself, descendants excluded.
    pub exclusive: Usage,
    /// The intensity sources the selected power sources are billed against.
    pub intensities: HashMap<SourceId, SourceDescription>,
    pub duration: Duration,
    /// Per selected power source, the samples it had inside the span.
    pub samples: HashMap<SourceId, usize>,
    pub warnings: Vec<ReportWarning>,
    /// The sources the span asked to be billed against.
    pub selection: SourceSelection,
}

/// Everything a span's report is built from.
pub(crate) struct ReportInput<'a> {
    pub span: SpanId,
    pub name: &'a str,
    pub selection: &'a SourceSelection,
    pub duration: Duration,
    /// What the span was billed itself, per source.
    pub own: &'a HashMap<SourceId, Usage>,
    /// What it and its descendants were billed, per source.
    pub subtree: HashMap<SourceId, Usage>,
    /// Per source, the samples it had in the segments it was active in.
    pub samples: &'a HashMap<SourceId, usize>,
    pub catalog: &'a SourceCatalog,
    /// What its work raised: `MixedWork`, `WorkAtStart`.
    pub work: Vec<ReportWarning>,
}

/// A span's report: a function of what it was billed and the catalog.
pub(crate) fn span_report(input: &ReportInput) -> SpanReport {
    let catalog = input.catalog;
    let mut per_source = input.subtree.clone();

    // Selected at query time, so spans over the same interval can bill
    // different sources.
    let selection = input.selection.clone();
    let sources = catalog.selected(per_source.keys().copied(), &selection);
    per_source.retain(|id, _| sources.contains_key(id));

    let counted = independent_sources(&sources);
    let total = sum(&per_source, &counted);
    let exclusive = sum(input.own, &counted);

    let selected = catalog.selected(catalog.descriptions.keys().copied(), &selection);
    let intensities = catalog.intensities_of(selected.into_keys());
    let count = |id: &SourceId| input.samples.get(id).copied().unwrap_or(0);
    let samples: HashMap<SourceId, usize> = sources.keys().map(|id| (*id, count(id))).collect();
    let intensity_samples: HashMap<SourceId, usize> = intensities.keys().map(|id| (*id, count(id))).collect();

    let mut estimated: Vec<SourceId> = counted
        .iter()
        .filter_map(|id| sources.get_key_value(id))
        .chain(intensities.iter())
        .filter(|(_, description)| description.fidelity().needs_caveat())
        .map(|(id, _)| *id)
        .collect();
    estimated.sort();
    let coverage = Coverage {
        sources: &sources,
        per_source: &per_source,
        samples: &samples,
        intensities: &intensities,
        intensity_samples: &intensity_samples,
    };
    let mut warnings = span_warnings(&selection, &coverage, estimated);
    warnings.extend(input.work.iter().cloned());

    SpanReport {
        span_id: input.span,
        span_name: input.name.to_owned(),
        per_source,
        sources,
        total,
        exclusive,
        intensities,
        duration: input.duration,
        samples,
        warnings,
        selection,
    }
}

/// What a span's warnings are read from.
struct Coverage<'a> {
    sources: &'a HashMap<SourceId, SourceDescription>,
    per_source: &'a HashMap<SourceId, Usage>,
    samples: &'a HashMap<SourceId, usize>,
    intensities: &'a HashMap<SourceId, SourceDescription>,
    intensity_samples: &'a HashMap<SourceId, usize>,
}

/// The sources in `descriptions` that `keep` keeps, in id order.
fn kept(descriptions: &HashMap<SourceId, SourceDescription>, keep: impl Fn(&SourceId) -> bool) -> Vec<SourceId> {
    let mut kept: Vec<SourceId> = descriptions.keys().copied().filter(|id| keep(id)).collect();
    kept.sort();
    kept
}

fn span_warnings(selection: &SourceSelection, coverage: &Coverage, estimated: Vec<SourceId>) -> Vec<ReportWarning> {
    let mut warnings = Vec::new();
    if coverage.sources.is_empty() && !matches!(selection, SourceSelection::All) {
        warnings.push(ReportWarning::NoSelectedSources);
    }
    let count = |id: &SourceId| coverage.samples.get(id).copied().unwrap_or(0);
    // A fixed figure holds one level by nature: only a measured source can be thin.
    let measured = |id: &SourceId| coverage.sources[id].fidelity() == Fidelity::Measured;
    let thin = kept(coverage.sources, |id| measured(id) && count(id) < 2);
    if !thin.is_empty() {
        let samples = coverage.sources.keys().filter(|id| measured(id)).map(count).min().unwrap_or(0);
        warnings.push(ReportWarning::ThinCoverage { samples, sources: thin });
    }
    let absent = kept(coverage.sources, |id| {
        coverage.per_source.get(id).is_some_and(|usage| usage.energy.get() > 0.0 && usage.emissions.is_none())
    });
    if !absent.is_empty() {
        warnings.push(ReportWarning::NoIntensity { sources: absent });
    }
    // Likewise, only a measured intensity can be held.
    let held = kept(coverage.intensities, |id| {
        coverage.intensities[id].fidelity() == Fidelity::Measured
            && coverage.intensity_samples.get(id).copied().unwrap_or(0) == 0
    });
    if !held.is_empty() {
        warnings.push(ReportWarning::HeldIntensity { sources: held });
    }
    if !estimated.is_empty() {
        warnings.push(ReportWarning::Estimated { sources: estimated });
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IntensityUnit;
    use crate::domain::{
        Fidelity, Grams, Joules, PowerDomain, PowerScope, ProviderId, SampleKind, SourceCatalog,
    };

    fn cpu() -> SourceId {
        SourceId::new(ProviderId(1), 0)
    }

    fn gpu() -> SourceId {
        SourceId::new(ProviderId(1), 1)
    }

    /// [cpu] and [gpu], read linearly, with no intensity series.
    fn catalog() -> SourceCatalog {
        let power = |domain| SourceDescription::Power {
            device_name: format!("{domain:?}"),
            domain,
            scope: PowerScope::DeviceTotal,
            sample_kind: SampleKind::Instant,
            fidelity: Fidelity::Measured,
        };
        SourceCatalog {
            descriptions: HashMap::from([
                (cpu(), power(PowerDomain::Cpu)),
                (gpu(), power(PowerDomain::Gpu)),
            ]),
            ..SourceCatalog::default()
        }
    }

    /// The report of span 1 ("s"), selecting `selection` in `catalog`, billed
    /// `subtree` with its descendants and `own` itself, open for `secs`.
    fn report(
        catalog: &SourceCatalog,
        selection: SourceSelection,
        own: &[(SourceId, Usage)],
        subtree: &[(SourceId, Usage)],
        samples: &[(SourceId, usize)],
        secs: u64,
    ) -> SpanReport {
        span_report(&ReportInput {
            span: SpanId::new(1),
            name: "s",
            selection: &selection,
            duration: Duration::from_secs(secs),
            own: &own.iter().copied().collect(),
            subtree: subtree.iter().copied().collect(),
            samples: &samples.iter().copied().collect(),
            catalog,
            work: Vec::new(),
        })
    }

    /// AC/PROF-21, AC/PROF-36, AC/PROF-37, AC/PROF-39
    #[test]
    fn a_report_counts_its_descendants_in_its_total_but_not_in_its_exclusive_figure() {
        let catalog = catalog();
        let own = [(cpu(), used(40.0, None)), (gpu(), used(200.0, None))];
        let subtree = [(cpu(), used(80.0, None)), (gpu(), used(200.0, None))];
        let report = report(&catalog, SourceSelection::All, &own, &subtree, &[], 20);
        assert_eq!(report.total.energy.get(), 280.0);
        assert_eq!(report.per_source[&cpu()].energy.get(), 80.0);
        assert_eq!(report.exclusive.energy.get(), 240.0);
    }

    /// AC/PROF-5: a span reports only the sources it selected.
    #[test]
    fn a_report_leaves_out_the_sources_its_span_did_not_select() {
        let catalog = catalog();
        let cpu_only = SourceSelection::Domains(vec![PowerDomain::Cpu]);
        let subtree = [(cpu(), used(40.0, None)), (gpu(), used(100.0, None))];
        let report = report(&catalog, cpu_only, &[], &subtree, &[], 10);
        assert_eq!(report.total.energy.get(), 40.0);
        assert!(!report.per_source.contains_key(&gpu()));
    }

    fn dk1() -> SourceId {
        SourceId::new(ProviderId(2), 0)
    }

    fn se3() -> SourceId {
        SourceId::new(ProviderId(3), 0)
    }

    /// [catalog] with the CPU on `dk1` and the GPU on `se3`, both measured.
    fn catalog_with_grids() -> SourceCatalog {
        let mut catalog = catalog();
        for id in [dk1(), se3()] {
            catalog.descriptions.insert(
                id,
                SourceDescription::Intensity { location: Some(crate::domain::GridLocation::Global), fidelity: Fidelity::Measured, unit: IntensityUnit::GramsCo2eq },
            );
        }
        catalog.pairs = HashMap::from([(cpu(), dk1()), (gpu(), se3())]);
        catalog
    }

    fn used(joules: f64, grams: Option<f64>) -> Usage {
        Usage { energy: Joules::new(joules).unwrap(), emissions: grams.map(|g| Grams::new(g).unwrap()) }
    }

    /// The warnings for a span over CPU and GPU with these counts and usage.
    fn warn(
        samples: &[(SourceId, usize)],
        per_source: &[(SourceId, Usage)],
        intensity_samples: &[(SourceId, usize)],
    ) -> Vec<ReportWarning> {
        let catalog = catalog_with_grids();
        let sources: HashMap<_, _> = [cpu(), gpu()].map(|id| (id, catalog.descriptions[&id].clone())).into();
        let intensities = catalog.intensities_of([cpu(), gpu()]);
        let coverage = Coverage {
            sources: &sources,
            per_source: &per_source.iter().copied().collect(),
            samples: &samples.iter().copied().collect(),
            intensities: &intensities,
            intensity_samples: &intensity_samples.iter().copied().collect(),
        };
        span_warnings(&SourceSelection::All, &coverage, Vec::new())
    }

    /// AC/PROF-43, AC/PROF-47
    #[test]
    fn thin_coverage_names_each_source_with_fewer_than_two_samples() {
        let warnings = warn(&[(cpu(), 4), (gpu(), 1)], &[], &[(dk1(), 3), (se3(), 3)]);
        assert_eq!(warnings, vec![ReportWarning::ThinCoverage { samples: 1, sources: vec![gpu()] }]);
    }

    /// AC/PROF-47
    #[test]
    fn a_fixed_figure_is_never_thin() {
        let catalog = catalog_with_grids();
        let mut sources: HashMap<_, _> = [cpu(), gpu()].map(|id| (id, catalog.descriptions[&id].clone())).into();
        for fidelity in [Fidelity::Stated, Fidelity::Modelled, Fidelity::Assumed] {
            if let Some(SourceDescription::Power { fidelity: held, .. }) = sources.get_mut(&gpu()) {
                *held = fidelity;
            }
            let coverage = Coverage {
                sources: &sources,
                per_source: &HashMap::new(),
                samples: &HashMap::from([(cpu(), 4), (gpu(), 1)]),
                intensities: &catalog.intensities_of([cpu(), gpu()]),
                intensity_samples: &HashMap::from([(dk1(), 3), (se3(), 3)]),
            };
            assert_eq!(span_warnings(&SourceSelection::All, &coverage, Vec::new()), vec![], "{fidelity:?}");
        }
    }

    /// AC/PROF-43, AC/PROF-48
    #[test]
    fn no_intensity_names_each_source_with_absent_emissions() {
        let per_source = [(cpu(), used(5.0, Some(1.0))), (gpu(), used(5.0, None))];
        let warnings = warn(&[(cpu(), 4), (gpu(), 4)], &per_source, &[(dk1(), 3), (se3(), 3)]);
        assert_eq!(warnings, vec![ReportWarning::NoIntensity { sources: vec![gpu()] }]);
    }

    /// AC/PROF-48
    #[test]
    fn a_source_with_no_energy_and_no_intensity_does_not_warn() {
        let per_source = [(cpu(), used(5.0, Some(1.0))), (gpu(), used(0.0, None))];
        assert_eq!(warn(&[(cpu(), 4), (gpu(), 4)], &per_source, &[(dk1(), 3), (se3(), 3)]), vec![]);
    }

    /// AC/PROF-49
    #[test]
    fn held_intensity_names_each_intensity_source_with_no_sample_in_the_span() {
        let per_source = [(cpu(), used(5.0, Some(1.0))), (gpu(), used(5.0, Some(1.0)))];
        let warnings = warn(&[(cpu(), 4), (gpu(), 4)], &per_source, &[(se3(), 1)]);
        assert_eq!(warnings, vec![ReportWarning::HeldIntensity { sources: vec![dk1()] }]);
    }

    /// AC/PROF-49
    #[test]
    fn a_fixed_intensity_is_never_held() {
        let catalog = catalog_with_grids();
        let sources: HashMap<_, _> = [cpu(), gpu()].map(|id| (id, catalog.descriptions[&id].clone())).into();
        let mut intensities = catalog.intensities_of([cpu(), gpu()]);
        for fidelity in [Fidelity::Stated, Fidelity::Modelled, Fidelity::Assumed] {
            if let Some(SourceDescription::Intensity { fidelity: held, .. }) = intensities.get_mut(&dk1()) {
                *held = fidelity;
            }
            let coverage = Coverage {
                sources: &sources,
                per_source: &HashMap::new(),
                samples: &HashMap::from([(cpu(), 4), (gpu(), 4)]),
                intensities: &intensities,
                intensity_samples: &HashMap::from([(se3(), 1)]),
            };
            assert_eq!(span_warnings(&SourceSelection::All, &coverage, Vec::new()), vec![], "{fidelity:?}");
        }
    }

    /// AC/PROF-5, AC/PROF-51
    #[test]
    fn a_span_that_selects_nothing_here_reports_zero_and_warns() {
        let gpu_only = SourceSelection::Domains(vec![PowerDomain::Ane]);
        let empty = HashMap::new();
        let coverage = Coverage {
            sources: &HashMap::new(),
            per_source: &HashMap::new(),
            samples: &empty,
            intensities: &HashMap::new(),
            intensity_samples: &empty,
        };
        assert_eq!(span_warnings(&gpu_only, &coverage, Vec::new()), vec![ReportWarning::NoSelectedSources]);
    }

    /// AC/PROF-41
    #[test]
    fn a_span_counts_samples_per_selected_source() {
        let catalog = catalog();
        let subtree = [(cpu(), used(4.0, None)), (gpu(), used(1.0, None))];
        let report = report(&catalog, SourceSelection::All, &[], &subtree, &[(cpu(), 4), (gpu(), 1)], 4);
        assert_eq!(report.samples, HashMap::from([(cpu(), 4), (gpu(), 1)]));
    }

    /// AC/PROF-42
    #[test]
    fn a_span_reports_the_intensities_of_the_sources_it_selected() {
        let dk1 = SourceId::new(ProviderId(2), 0);
        let se3 = SourceId::new(ProviderId(3), 0);
        let mut catalog = catalog();
        for id in [dk1, se3] {
            catalog.descriptions.insert(
                id,
                SourceDescription::Intensity { location: Some(crate::domain::GridLocation::Global), fidelity: Fidelity::Stated, unit: IntensityUnit::GramsCo2eq },
            );
        }
        catalog.pairs = HashMap::from([(cpu(), dk1), (gpu(), se3)]);
        let cpu_only = SourceSelection::Domains(vec![PowerDomain::Cpu]);
        let report = report(&catalog, cpu_only, &[], &[], &[], 5);
        assert_eq!(report.intensities.into_keys().collect::<Vec<_>>(), vec![dk1]);
    }

    /// AC/PROF-42
    #[test]
    fn a_power_only_span_reports_no_intensity() {
        assert!(report(&catalog(), SourceSelection::All, &[], &[], &[], 5).intensities.is_empty());
    }

    /// Span "s" over every source for 10 s, each power source billed 100 J
    /// (10 W) with two samples, and each grid two samples.
    fn ten_seconds_over(catalog: SourceCatalog) -> SpanReport {
        let mut subtree = Vec::new();
        let mut samples = Vec::new();
        for (&id, description) in &catalog.descriptions {
            samples.push((id, 2));
            if matches!(description, SourceDescription::Power { .. }) {
                let grams = catalog.pairs.contains_key(&id).then_some(1.0);
                subtree.push((id, used(100.0, grams)));
            }
        }
        report(&catalog, SourceSelection::All, &subtree, &subtree, &samples, 10)
    }

    fn power(domain: PowerDomain, fidelity: Fidelity) -> SourceDescription {
        SourceDescription::Power {
            device_name: "soc".to_owned(),
            domain,
            scope: PowerScope::DeviceTotal,
            sample_kind: SampleKind::Instant,
            fidelity,
        }
    }

    /// AC/PROF-38, AC/PROF-46
    #[test]
    fn the_total_leaves_out_a_source_another_selected_source_subsumes() {
        let catalog = SourceCatalog {
            descriptions: HashMap::from([
                (cpu(), power(PowerDomain::Cpu, Fidelity::Stated)),
                (gpu(), power(PowerDomain::System, Fidelity::Stated)),
            ]),
            ..SourceCatalog::default()
        };
        let report = ten_seconds_over(catalog);
        assert_eq!(report.per_source[&cpu()].energy.get(), 100.0);
        assert_eq!(report.per_source[&gpu()].energy.get(), 100.0);
        assert_eq!(report.total.energy.get(), 100.0, "the System rail already holds the CPU");
    }

    /// AC/PROF-50
    #[test]
    fn a_counted_source_or_its_intensity_that_is_estimated_warns() {
        let estimated = |report: &SpanReport| {
            report.warnings.iter().find_map(|warning| match warning {
                ReportWarning::Estimated { sources } => Some(sources.clone()),
                _ => None,
            })
        };
        let with = |cpu_fidelity, grid_fidelity| SourceCatalog {
            descriptions: HashMap::from([
                (cpu(), power(PowerDomain::Cpu, cpu_fidelity)),
                (dk1(), SourceDescription::Intensity { location: Some(crate::domain::GridLocation::Global), fidelity: grid_fidelity, unit: IntensityUnit::GramsCo2eq }),
            ]),
            pairs: HashMap::from([(cpu(), dk1())]),
        };

        let modelled = with(Fidelity::Modelled, Fidelity::Measured);
        assert_eq!(estimated(&ten_seconds_over(modelled.clone())), Some(vec![cpu()]));
        let assumed = with(Fidelity::Measured, Fidelity::Assumed);
        assert_eq!(estimated(&ten_seconds_over(assumed.clone())), Some(vec![dk1()]));
        assert_eq!(estimated(&ten_seconds_over(with(Fidelity::Stated, Fidelity::Measured))), None);
    }
}
