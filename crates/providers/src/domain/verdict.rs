//! How each candidate fared, and the slots the chain fills. Probing's own
//! vocabulary: the engine only ever sees the winners' sources. A verdict is
//! data; the run crate puts it in words.

use std::time::Duration;

use carbontracker::{Fidelity, GridLocation, PowerDomain, PowerScope, SourceDescription, SourceId};

use crate::domain::location::Location;

/// What became of one probe candidate.
#[derive(Debug, Clone)]
pub struct CandidateOutcome {
    pub name: &'static str,
    pub verdict: Verdict,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Chosen, and serving these sources, in the order it offered them.
    Serving(Vec<SourceId>),
    /// A location candidate, chosen: the host is here.
    Located(Location),
    /// A forecast candidate, chosen: it forecasts this grid, `None` when the
    /// grid isn't known, this far ahead.
    Forecasting { location: Option<GridLocation>, fidelity: Fidelity, horizon: Duration },
    /// Probed, and had nothing to offer: no counter, no credential, no driver.
    /// Holds the reason the probe gave.
    Declined(String),
    /// Not probed; every slot it could fill was already taken.
    Covered,
    /// Not probed. Nothing it offers was asked for.
    NotWanted,
}

/// One question a source answers; the chain keeps one source per coverage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Coverage {
    Power { device_name: String, domain: PowerDomain, scope: PowerScope },
    Intensity { location: Option<GridLocation> },
}

impl Coverage {
    /// What `description` covers, independent of how it is obtained. Excludes
    /// the sample kind and `fidelity`; includes `device_name` so two GPUs are two
    /// slots.
    pub(crate) fn of(description: &SourceDescription) -> Self {
        match description {
            SourceDescription::Power { device_name, domain, scope, .. } => {
                Self::Power { device_name: device_name.clone(), domain: *domain, scope: scope.clone() }
            }
            SourceDescription::Intensity { location, .. } => Self::Intensity { location: location.clone() },
        }
    }
}
