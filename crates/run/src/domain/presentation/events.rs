//! Formats engine events as lines, for the console at everything
//! verbosity (the CLI's `-v`).

use carbontracker::{SampleKind, Sample, SourceDescription, SpanReport};

use super::unit::{emissions_label, emissions_symbol, per_kwh, unit_of};
use super::{clock, significant};

/// Said when events were lost.
pub const GAP: &str = "events were lost here: the record is incomplete";

pub fn started(name: &str, parent: Option<&str>) -> String {
    match parent {
        Some(parent) => format!("{name} started in {parent}"),
        None => format!("{name} started"),
    }
}

pub fn stopped(name: &str) -> String {
    format!("{name} stopped")
}

pub fn marked(name: &str, kind: &str, amount: f64) -> String {
    format!("{name}: {kind} +{amount}")
}

/// A readout line listing each source's latest value.
pub fn readout(figures: &[String]) -> String {
    format!("readout: {}", figures.join(", "))
}

/// The latest sample with its unit; `None` without samples.
pub fn figure(description: Option<&SourceDescription>, samples: &[Sample]) -> Option<String> {
    let latest = significant(samples.last()?.value());
    Some(match description {
        Some(SourceDescription::Power {
            sample_kind: SampleKind::Total,
            ..
        }) => format!("{latest} J"),
        Some(SourceDescription::Power { .. }) => format!("{latest} W"),
        Some(SourceDescription::Intensity { unit, .. }) => format!("{latest} {}", per_kwh(*unit)),
        None => latest,
    })
}

/// A settled span's line, its emissions in its intensity's unit.
pub fn settled(report: &SpanReport) -> String {
    let usage = report.total;
    let unit = unit_of(&report.intensities);
    format!(
        "{} settled: {}, {} kWh, {}",
        report.span_name,
        clock(report.duration),
        significant(usage.energy.to_kilowatt_hours().get()),
        usage.emissions.map_or_else(
            || format!("{} unknown", emissions_label(unit)),
            |grams| format!("{} {}", significant(grams.get()), emissions_symbol(unit))
        ),
    )
}
