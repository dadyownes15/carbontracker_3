//! Sources, and what is said about them, in words: a source's [label], the
//! [labels] of several, a report's warnings ([report_warning]) and a probe
//! candidate's [verdict]. The engine and the providers hand over data and
//! name sources by id; this is where they are named for people.

use std::collections::HashMap;

use carbontracker::{Fidelity, GridLocation, PowerDomain, PowerScope, ReportWarning, SourceDescription, SourceId};
use carbontracker_providers::{ProbeProgress, Verdict};

/// Plain words, e.g. `Apple M2 Pro (cpu)` or `modelled grid DK`. Only a
/// fidelity other than measured is named.
pub fn label(description: &SourceDescription) -> String {
    match description {
        SourceDescription::Power { device_name, domain, scope, fidelity, .. } => {
            power_label(device_name, &[*domain], scope, *fidelity)
        }
        SourceDescription::Intensity { location, fidelity, .. } => {
            let grid = match location {
                Some(GridLocation::Global) | None => "world-average grid".to_owned(),
                Some(location) => format!("grid {location}"),
            };
            format!("{}{grid}", qualified(*fidelity))
        }
    }
}

/// The labels of `sources`, one per device, scope and fidelity, sorted. A
/// device's domains are listed in source order.
pub fn labels<'a>(sources: impl IntoIterator<Item = (&'a SourceId, &'a SourceDescription)>) -> Vec<String> {
    let mut sources: Vec<_> = sources.into_iter().collect();
    sources.sort_by_key(|(id, _)| **id);
    let mut devices: Vec<(Device, Vec<PowerDomain>)> = Vec::new();
    let mut labels = Vec::new();
    for (_, description) in sources {
        match description {
            SourceDescription::Power { device_name, domain, scope, fidelity, .. } => {
                let key = (device_name.as_str(), scope, *fidelity);
                match devices.iter_mut().find(|(seen, _)| *seen == key) {
                    Some((_, domains)) => domains.push(*domain),
                    None => devices.push((key, vec![*domain])),
                }
            }
            intensity => labels.push(label(intensity)),
        }
    }
    labels.extend(
        devices.into_iter().map(|((device, scope, fidelity), domains)| power_label(device, &domains, scope, fidelity)),
    );
    labels.sort();
    labels
}

/// A device's name, scope and fidelity: what a label groups domains by.
type Device<'a> = (&'a str, &'a PowerScope, Fidelity);

fn power_label(device: &str, domains: &[PowerDomain], scope: &PowerScope, fidelity: Fidelity) -> String {
    let domains: Vec<String> = domains.iter().map(ToString::to_string).collect();
    let scope = match scope {
        PowerScope::DeviceTotal => String::new(),
        PowerScope::Process { pid } => format!(" for process {pid}"),
        PowerScope::Job { job_id } => format!(" for job {job_id}"),
        PowerScope::Container { container_id } => format!(" for container {container_id}"),
    };
    format!("{}{device} ({}){scope}", qualified(fidelity), domains.join(", "))
}

/// `modelled ` and the like; empty for a measured source.
pub fn qualified(fidelity: Fidelity) -> String {
    match fidelity {
        Fidelity::Measured => String::new(),
        other => format!("{other} "),
    }
}

/// `ids` named by their [labels], from `sources` and then `intensities`; an
/// id neither describes is named by itself.
fn named(
    ids: &[SourceId],
    sources: &HashMap<SourceId, SourceDescription>,
    intensities: &HashMap<SourceId, SourceDescription>,
) -> String {
    let described = |id: &SourceId| sources.get_key_value(id).or_else(|| intensities.get_key_value(id));
    let mut names = labels(ids.iter().filter_map(described));
    names.extend(ids.iter().filter(|id| described(id).is_none()).map(ToString::to_string));
    names.join(", ")
}

/// A report's warning, in words. Its sources are named from the report's
/// `sources` and `intensities`.
pub fn report_warning(
    warning: &ReportWarning,
    sources: &HashMap<SourceId, SourceDescription>,
    intensities: &HashMap<SourceId, SourceDescription>,
) -> String {
    let named = |ids: &[SourceId]| named(ids, sources, intensities);
    match warning {
        ReportWarning::ThinCoverage { samples: 0, sources } => format!(
            "no samples of {} landed inside this span; it was probably \
             shorter than the sampling interval, so lower the interval or \
             lengthen the span",
            named(sources)
        ),
        ReportWarning::ThinCoverage { samples, sources } => format!(
            "only {samples} sample of {} landed inside this span, so its \
             energy is a held level rather than an integrated curve",
            named(sources)
        ),
        ReportWarning::NoIntensity { sources } => format!(
            "no grid intensity covered {} in this span, so its emissions \
             are unknown",
            named(sources)
        ),
        ReportWarning::HeldIntensity { sources } => format!(
            "{} landed nothing inside this span, so its emissions rest on \
             a value read before the span began",
            named(sources)
        ),
        ReportWarning::Estimated { sources } => {
            format!("part of this total is an estimate, not measured on this machine: {}", named(sources))
        }
        ReportWarning::NoSelectedSources => "this span selected sources that nothing on this host \
             resolved, so its totals are zero rather than unmeasured"
            .to_owned(),
        ReportWarning::MixedWork => "this span shared a segment with spans weighing another kind \
             of work, so that segment was shared evenly, not by work"
            .to_owned(),
        ReportWarning::WorkPending { sources } => format!(
            "part of {} is left out so far: it waits for the work the spans \
             sharing it report",
            named(sources)
        ),
        ReportWarning::WorkAtStart => "work was reported at the instant this span started, where \
             none of its time ends, and was ignored"
            .to_owned(),
    }
}

/// What became of a probe candidate, e.g. `serving Apple M2 Pro (cpu)` or
/// `declined: no readable zones`. A serving candidate's sources are named
/// from `described`.
pub fn verdict(verdict: &Verdict, described: &HashMap<SourceId, SourceDescription>) -> String {
    match verdict {
        Verdict::Serving(sources) => {
            let names: Vec<String> =
                sources.iter().map(|id| described.get(id).map_or_else(|| id.to_string(), label)).collect();
            format!("serving {}", names.join(", "))
        }
        Verdict::Located(location) => format!("serving {location}"),
        Verdict::Forecasting { location, fidelity, horizon } => {
            let hours = horizon.as_secs_f64() / 3600.0;
            let grid = location.as_ref().unwrap_or(&GridLocation::Global);
            format!("serving {fidelity} forecast for {grid}, {hours} h")
        }
        Verdict::Declined(reason) => format!("declined: {reason}"),
        Verdict::Covered => "covered by a better candidate".to_owned(),
        Verdict::NotWanted => "not asked for".to_owned(),
    }
}

/// A probe step, e.g. `probing nvml…` or `nvml: serving NVIDIA A100 (gpu)`.
pub fn probe_step(step: &ProbeProgress) -> String {
    match step {
        ProbeProgress::Probing { candidate } => super::probing(candidate),
        ProbeProgress::Decided { candidate, verdict: decided, described } => {
            format!("{candidate}: {}", verdict(decided, described))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use carbontracker::{IntensityUnit, ProviderId, SampleKind};
    use carbontracker_providers::Location;

    use super::*;

    fn on(device: &str, domain: PowerDomain, scope: PowerScope, fidelity: Fidelity) -> SourceDescription {
        SourceDescription::Power { device_name: device.into(), domain, scope, sample_kind: SampleKind::Instant, fidelity }
    }

    fn grid(location: Option<GridLocation>, fidelity: Fidelity) -> SourceDescription {
        SourceDescription::Intensity { location, fidelity, unit: IntensityUnit::GramsCo2eq }
    }

    fn id(provider: usize, slot: u16) -> SourceId {
        SourceId::new(ProviderId(provider), slot)
    }

    #[test]
    fn a_source_reads_as_plain_words() {
        let m2 = "Apple M2 Pro";
        assert_eq!(label(&on(m2, PowerDomain::Cpu, PowerScope::DeviceTotal, Fidelity::Measured)), "Apple M2 Pro (cpu)");
        assert_eq!(
            label(&on(m2, PowerDomain::Gpu, PowerScope::Process { pid: 7 }, Fidelity::Modelled)),
            "modelled Apple M2 Pro (gpu) for process 7"
        );
        let dk = GridLocation::Country { country_code: "dk".into() };
        assert_eq!(label(&grid(Some(dk), Fidelity::Modelled)), "modelled grid DK");
        let zone = GridLocation::Zone { zone_id: "DK-DK2".into() };
        assert_eq!(label(&grid(Some(zone), Fidelity::Measured)), "grid DK-DK2");
        assert_eq!(label(&grid(Some(GridLocation::Global), Fidelity::Assumed)), "assumed world-average grid");
    }

    /// A stated intensity with no location prints as it did when its
    /// description claimed the world average.
    #[test]
    fn an_intensity_with_no_grid_reads_as_before() {
        assert_eq!(label(&grid(None, Fidelity::Stated)), "stated world-average grid");
        let forecast = Verdict::Forecasting { location: None, fidelity: Fidelity::Stated, horizon: Duration::from_secs(86_400) };
        assert_eq!(verdict(&forecast, &HashMap::new()), "serving stated forecast for world average, 24 h");
    }

    #[test]
    fn labels_name_each_device_once_with_its_domains_in_source_order() {
        let m2 = "Apple M2 Pro";
        let sources = HashMap::from([
            (id(0, 2), on(m2, PowerDomain::Ane, PowerScope::DeviceTotal, Fidelity::Measured)),
            (id(0, 0), on(m2, PowerDomain::Cpu, PowerScope::DeviceTotal, Fidelity::Measured)),
            (id(0, 1), on(m2, PowerDomain::Gpu, PowerScope::DeviceTotal, Fidelity::Measured)),
            (id(1, 0), on("A100", PowerDomain::Gpu, PowerScope::DeviceTotal, Fidelity::Measured)),
            (id(2, 0), on(m2, PowerDomain::Ram, PowerScope::DeviceTotal, Fidelity::Modelled)),
        ]);
        assert_eq!(
            labels(sources.iter()),
            vec!["A100 (gpu)", "Apple M2 Pro (cpu, gpu, ane)", "modelled Apple M2 Pro (ram)"]
        );
    }

    /// The engine names a warning's sources by id; they are named here, from
    /// the report, in the words the engine used to write.
    #[test]
    fn a_warning_names_its_sources_from_the_report() {
        let m2 = "Apple M2 Pro";
        let (cpu, gpu, world) = (id(0, 0), id(0, 1), id(1, 0));
        let sources = HashMap::from([
            (cpu, on(m2, PowerDomain::Cpu, PowerScope::DeviceTotal, Fidelity::Measured)),
            (gpu, on(m2, PowerDomain::Gpu, PowerScope::DeviceTotal, Fidelity::Measured)),
        ]);
        let intensities = HashMap::from([(world, grid(Some(GridLocation::Global), Fidelity::Assumed))]);
        let text = |warning| report_warning(&warning, &sources, &intensities);

        assert_eq!(
            text(ReportWarning::ThinCoverage { samples: 1, sources: vec![cpu, gpu] }),
            "only 1 sample of Apple M2 Pro (cpu, gpu) landed inside this span, so its energy is a held level \
             rather than an integrated curve"
        );
        assert!(text(ReportWarning::ThinCoverage { samples: 0, sources: vec![gpu] })
            .starts_with("no samples of Apple M2 Pro (gpu) landed inside this span"));
        assert_eq!(
            text(ReportWarning::NoIntensity { sources: vec![cpu] }),
            "no grid intensity covered Apple M2 Pro (cpu) in this span, so its emissions are unknown"
        );
        assert!(text(ReportWarning::HeldIntensity { sources: vec![world] })
            .starts_with("assumed world-average grid landed nothing inside this span"));
        assert_eq!(
            text(ReportWarning::Estimated { sources: vec![world] }),
            "part of this total is an estimate, not measured on this machine: assumed world-average grid"
        );
        assert!(text(ReportWarning::NoSelectedSources).starts_with("this span selected sources that nothing"));
        assert!(text(ReportWarning::MixedWork).starts_with("this span shared a segment with spans weighing another"));
        assert!(text(ReportWarning::WorkAtStart).starts_with("work was reported at the instant this span started"));
        assert!(text(ReportWarning::WorkPending { sources: vec![gpu] })
            .starts_with("part of Apple M2 Pro (gpu) is left out so far"));
    }

    /// AC/PROV-53
    #[test]
    fn a_decline_shows_its_reason() {
        let declined = Verdict::Declined("NVML: a libloading error occurred".to_owned());
        assert_eq!(verdict(&declined, &HashMap::new()), "declined: NVML: a libloading error occurred");
    }

    /// A verdict holds data; its words are those the providers used to write.
    #[test]
    fn a_serving_verdict_names_what_it_serves() {
        let a100 = on("NVIDIA A100", PowerDomain::Gpu, PowerScope::DeviceTotal, Fidelity::Measured);
        let described = HashMap::from([(id(2, 0), a100)]);
        assert_eq!(verdict(&Verdict::Serving(vec![id(2, 0)]), &described), "serving NVIDIA A100 (gpu)");
        let stated = Location::Stated(GridLocation::Zone { zone_id: "DK-DK2".into() });
        assert_eq!(verdict(&Verdict::Located(stated), &HashMap::new()), "serving zone DK-DK2");
        let dk = GridLocation::Country { country_code: "DK".into() };
        let forecast =
            Verdict::Forecasting { location: Some(dk), fidelity: Fidelity::Modelled, horizon: Duration::from_secs(86_400) };
        assert_eq!(verdict(&forecast, &HashMap::new()), "serving modelled forecast for DK, 24 h");
        let step = ProbeProgress::Decided { candidate: "projection", verdict: forecast, described: HashMap::new() };
        assert_eq!(probe_step(&step), "projection: serving modelled forecast for DK, 24 h");
    }
}
