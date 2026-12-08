//! What is said about sources, in words: a probe candidate's [verdict]. The
//! providers hand over data and name sources by id; this is where they are
//! named for people.

use std::collections::HashMap;

use carbontracker::{GridLocation, SourceDescription, SourceId};
use carbontracker_providers::{ProbeProgress, Verdict};

/// What became of a probe candidate, e.g. `serving Apple M2 Pro (cpu)` or
/// `declined: no readable zones`. A serving candidate's sources are named
/// from `described`.
pub fn verdict(verdict: &Verdict, described: &HashMap<SourceId, SourceDescription>) -> String {
    match verdict {
        Verdict::Serving(sources) => {
            let names: Vec<String> = sources
                .iter()
                .map(|id| described.get(id).map_or_else(|| id.to_string(), ToString::to_string))
                .collect();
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

    use carbontracker::{Fidelity, PowerDomain, PowerScope, ProviderId, SampleKind};
    use carbontracker_providers::Location;

    use super::*;

    fn on(device: &str, domain: PowerDomain, scope: PowerScope, fidelity: Fidelity) -> SourceDescription {
        SourceDescription::Power { device_name: device.into(), domain, scope, sample_kind: SampleKind::Instant, fidelity }
    }

    fn id(provider: usize, slot: u16) -> SourceId {
        SourceId::new(ProviderId(provider), slot)
    }

    /// A stated intensity with no location prints as it did when its
    /// description claimed the world average.
    #[test]
    fn an_intensity_with_no_grid_reads_as_before() {
        let forecast = Verdict::Forecasting { location: None, fidelity: Fidelity::Stated, horizon: Duration::from_secs(86_400) };
        assert_eq!(verdict(&forecast, &HashMap::new()), "serving stated forecast for world average, 24 h");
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
