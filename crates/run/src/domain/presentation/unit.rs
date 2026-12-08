//! What an intensity's grams count, in symbols: `gCO2/kWh` and `gCO2`,
//! `gCO2eq/kWh` and `gCO2eq`, or `g/kWh` and `g` for a figure that didn't say.
//! The engine holds only the [IntensityUnit]; its symbols live here.

use std::collections::HashMap;

use carbontracker::{IntensityUnit, SourceDescription, SourceId};

/// An intensity's symbol, e.g. `gCO2eq/kWh`.
pub const fn per_kwh(unit: IntensityUnit) -> &'static str {
    match unit {
        IntensityUnit::GramsCo2 => "gCO2/kWh",
        IntensityUnit::GramsCo2eq => "gCO2eq/kWh",
        IntensityUnit::Unstated => "g/kWh",
    }
}

/// Emissions' symbol, e.g. `gCO2eq`.
pub const fn grams(unit: IntensityUnit) -> &'static str {
    match unit {
        IntensityUnit::GramsCo2 => "gCO2",
        IntensityUnit::GramsCo2eq => "gCO2eq",
        IntensityUnit::Unstated => "g",
    }
}

/// What the grams count, e.g. `CO2eq`: a label for emissions. `None` for a
/// figure that didn't say. Callers that know no unit (a run without an
/// intensity) name its emissions `CO2eq`, as carbontracker 2 did.
pub const fn gas(unit: IntensityUnit) -> Option<&'static str> {
    match unit {
        IntensityUnit::GramsCo2 => Some("CO2"),
        IntensityUnit::GramsCo2eq => Some("CO2eq"),
        IntensityUnit::Unstated => None,
    }
}

/// The label of an emissions figure: [gas], `Emissions` for a figure that
/// didn't say what it counts, and `CO2eq` without a unit.
pub const fn emissions_label(unit: Option<IntensityUnit>) -> &'static str {
    match unit {
        Some(unit) => match gas(unit) {
            Some(gas) => gas,
            None => "Emissions",
        },
        None => "CO2eq",
    }
}

/// [per_kwh], or carbontracker 2's `gCO2eq/kWh` without a unit.
pub const fn intensity_symbol(unit: Option<IntensityUnit>) -> &'static str {
    match unit {
        Some(unit) => per_kwh(unit),
        None => "gCO2eq/kWh",
    }
}

/// [grams], or carbontracker 2's `gCO2eq` without a unit.
pub const fn emissions_symbol(unit: Option<IntensityUnit>) -> &'static str {
    match unit {
        Some(unit) => grams(unit),
        None => "gCO2eq",
    }
}

/// Whether emissions in `unit` have equivalents: the conversion table
/// (`co2eq.csv`) is in CO2eq, so CO2 and an unstated unit don't. Without a
/// unit they are CO2eq, as in carbontracker 2.
pub const fn has_equivalents(unit: Option<IntensityUnit>) -> bool {
    matches!(unit, Some(IntensityUnit::GramsCo2eq) | None)
}

/// The unit the `intensities` share; `None` without one. A live run has one
/// intensity; of several, the first by id.
pub fn unit_of(intensities: &HashMap<SourceId, SourceDescription>) -> Option<IntensityUnit> {
    let mut intensities: Vec<_> = intensities.iter().collect();
    intensities.sort_by_key(|(id, _)| **id);
    intensities.into_iter().find_map(|(_, description)| match description {
        SourceDescription::Intensity { unit, .. } => Some(*unit),
        SourceDescription::Power { .. } => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every unit has its own symbols; a new unit fails to compile until it
    /// is listed here.
    #[test]
    fn each_unit_has_its_own_symbols() {
        let all = [IntensityUnit::GramsCo2, IntensityUnit::GramsCo2eq, IntensityUnit::Unstated];
        for unit in all {
            match unit {
                IntensityUnit::GramsCo2 | IntensityUnit::GramsCo2eq | IntensityUnit::Unstated => {}
            }
        }
        let symbols: Vec<_> = all.iter().map(|unit| (per_kwh(*unit), grams(*unit))).collect();
        assert_eq!(symbols, [("gCO2/kWh", "gCO2"), ("gCO2eq/kWh", "gCO2eq"), ("g/kWh", "g")]);
        assert_eq!(all.map(|unit| emissions_label(Some(unit))), ["CO2", "CO2eq", "Emissions"]);
        assert_eq!(emissions_label(None), "CO2eq");
    }
}
