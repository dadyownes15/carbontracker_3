//! What the whole session measured, and how much of it the spans claimed.

use std::collections::HashMap;
use std::time::Duration;

use super::{ReportWarning, SpanReport, sum};
use crate::domain::accounting::Usage;
use crate::domain::source::{SourceDescription, independent_sources};
use crate::domain::SourceId;

/// Covers only the sources the session measured, never the whole machine.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct SessionReport {
    /// Measured usage per source, claimed or not.
    pub per_source: HashMap<SourceId, Usage>,
    pub sources: HashMap<SourceId, SourceDescription>,
    /// Everything measured, over the sources nothing else subsumes.
    pub total: Usage,
    /// The part of `total` billed to spans.
    pub claimed: Usage,
    /// The part of `total` no span claimed: time with no span running, and
    /// sources no running span selected.
    pub unclaimed: Usage,
    /// The intensity sources the power sources are billed against.
    pub intensities: HashMap<SourceId, SourceDescription>,
    pub duration: Duration,
    /// Per power source, the samples it has had.
    pub samples: HashMap<SourceId, usize>,
    pub warnings: Vec<ReportWarning>,
}

/// The session's report, from the root's report and what was billed under
/// the root, per source.
pub(crate) fn session_report(root: SpanReport, claimed_per_source: &HashMap<SourceId, Usage>) -> SessionReport {
    let claimed = sum(claimed_per_source, &independent_sources(&root.sources));
    SessionReport {
        per_source: root.per_source,
        sources: root.sources,
        total: root.total,
        claimed,
        unclaimed: root.exclusive,
        intensities: root.intensities,
        duration: root.duration,
        samples: root.samples,
        warnings: root.warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::report::{ReportInput, span_report};
    use crate::domain::{
        Fidelity, Joules, PowerDomain, PowerScope, ProviderId, SampleKind, SourceCatalog, SourceSelection, SpanId,
    };

    fn cpu() -> SourceId {
        SourceId::new(ProviderId(1), 0)
    }

    fn gpu() -> SourceId {
        SourceId::new(ProviderId(1), 1)
    }

    fn joules(joules: f64) -> Usage {
        Usage { energy: Joules::new(joules).unwrap(), emissions: None }
    }

    /// AC/ENG-21, AC/PROF-52
    #[test]
    fn what_was_measured_splits_into_claimed_and_unclaimed() {
        let power = |domain| SourceDescription::Power {
            device_name: format!("{domain:?}"),
            domain,
            scope: PowerScope::DeviceTotal,
            sample_kind: SampleKind::Instant,
            fidelity: Fidelity::Stated,
        };
        let catalog = SourceCatalog {
            descriptions: HashMap::from([(cpu(), power(PowerDomain::Cpu)), (gpu(), power(PowerDomain::Gpu))]),
            ..SourceCatalog::default()
        };
        // 0–5 s nothing runs; 5–10 s a CPU-only span claims 20 J of CPU.
        let root = span_report(&ReportInput {
            span: SpanId::ROOT,
            name: "",
            selection: &SourceSelection::All,
            duration: Duration::from_secs(10),
            own: &HashMap::from([(cpu(), joules(20.0)), (gpu(), joules(100.0))]),
            subtree: HashMap::from([(cpu(), joules(40.0)), (gpu(), joules(100.0))]),
            samples: &HashMap::new(),
            catalog: &catalog,
            work: Vec::new(),
        });
        let report = session_report(root, &HashMap::from([(cpu(), joules(20.0))]));
        assert_eq!(report.total.energy.get(), 140.0);
        assert_eq!(report.claimed.energy.get(), 20.0);
        assert_eq!(report.unclaimed.energy.get(), 120.0);
        assert_eq!(report.duration, Duration::from_secs(10));
        assert_eq!(report.sources.len(), 2, "the report names what it covers");
    }
}
