//! Fixed intensities: stated, or the world average.

use carbontracker::{IntensityUnit, ProviderId, SourceDescription, SourceId};

use crate::adapters::constant::StaticProvider;
use crate::ports::Outcome;

/// `g_per_kwh` at every readout, as source 0 of provider `id`, which
/// `description` describes.
pub(crate) fn constant_intensity(id: ProviderId, g_per_kwh: f64, description: SourceDescription) -> Outcome {
    let sid = SourceId::new(id, 0);
    Outcome::single(sid, description, StaticProvider::new([(sid, g_per_kwh)]))
}

/// The world-average grid intensity, in [`WORLD_AVERAGE_UNIT`]: Our World in
/// Data's World figure for 2024 (lifecycle, from Ember), from the same export
/// as the country table, so the two bottom rungs count the same thing.
pub const WORLD_AVERAGE_G_PER_KWH: f64 = 471.0;

/// What [`WORLD_AVERAGE_G_PER_KWH`] counts.
pub const WORLD_AVERAGE_UNIT: IntensityUnit = IntensityUnit::GramsCo2eq;

/// What a stated figure (`--intensity`, Python `intensity=`) is taken to
/// count: CO2eq, as carbontracker 2 assumed.
pub(crate) const STATED_UNIT: IntensityUnit = IntensityUnit::GramsCo2eq;
