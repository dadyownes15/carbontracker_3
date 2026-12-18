//! What a [Session](super::Session) reports back to the user: one submodule
//! per report, each holding its `impl Session` and the logic only it needs.

mod session;
mod span;

use std::collections::HashMap;

use crate::domain::accounting::Usage;
use crate::domain::source::SourceId;

pub use session::SessionReport;
pub use span::SpanReport;
pub(crate) use session::session_report;
pub(crate) use span::{ReportInput, span_report};

/// Something a report must say out loud rather than quietly print a number.
/// Its sources are named by id, in id order: the report's `sources` and
/// `intensities` say what each one is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub enum ReportWarning {
    /// Fewer than two samples of `sources` landed inside the span, so their
    /// energy is a held level or interpolated, not an integrated curve.
    /// `samples` is the fewest any of them had.
    ThinCoverage { samples: usize, sources: Vec<SourceId> },
    /// `sources` drew energy with no intensity to bill it against, so the
    /// emissions are absent.
    NoIntensity { sources: Vec<SourceId> },
    /// The intensity `sources` reported nothing inside the span, so their
    /// emissions rest on a value read before it began.
    HeldIntensity { sources: Vec<SourceId> },
    /// Part of the total is an estimate, not a counter on this machine.
    Estimated { sources: Vec<SourceId> },
    /// The span selected sources nothing on this host resolved, so its totals
    /// are zero rather than unmeasured.
    NoSelectedSources,
    /// The span is weighed by a work kind and shared a segment with spans
    /// weighing another, so that segment was shared evenly (AC/PROF-58).
    MixedWork,
    /// Work of the span's kind was reported at the instant it started, where
    /// none of its time ends, and was ignored (AC/PROF-60).
    WorkAtStart,
    /// A usage so far leaves out segments of `sources` still waiting for the
    /// work their claimants report (AC/PROF-61, AC/PROF-62). Never on a final
    /// report.
    WorkPending { sources: Vec<SourceId> },
}

/// The usage of the `counted` sources in `per_source`, added up.
fn sum(per_source: &HashMap<SourceId, Usage>, counted: &[SourceId]) -> Usage {
    counted
        .iter()
        .filter_map(|id| per_source.get(id))
        .fold(Usage::default(), |mut acc, &usage| {
            acc += usage;
            acc
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Grams, Joules, ProviderId};

    fn usage(joules: f64, grams: Option<f64>) -> Usage {
        Usage { energy: Joules::new(joules).unwrap(), emissions: grams.map(|g| Grams::new(g).unwrap()) }
    }

    /// AC/PROF-45
    #[test]
    fn a_total_over_sources_ignores_absent_emissions_of_a_source_with_no_energy() {
        let (cpu, ram) = (SourceId::new(ProviderId(0), 0), SourceId::new(ProviderId(0), 1));
        let idle = HashMap::from([(cpu, usage(5.0, Some(1.0))), (ram, usage(0.0, None))]);
        assert_eq!(sum(&idle, &[cpu, ram]).emissions, usage(0.0, Some(1.0)).emissions);
        let drawing = HashMap::from([(cpu, usage(5.0, Some(1.0))), (ram, usage(1.0, None))]);
        assert_eq!(sum(&drawing, &[cpu, ram]).emissions, None);
    }
}
