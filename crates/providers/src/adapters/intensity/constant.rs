//! Fixed intensities: stated, or the world average.

use carbontracker::{ProviderId, SourceDescription, SourceId};

use crate::adapters::constant::StaticProvider;
use crate::ports::Outcome;

/// `g_per_kwh` at every readout, as source 0 of provider `id`, which
/// `description` describes.
pub(crate) fn constant_intensity(id: ProviderId, g_per_kwh: f64, description: SourceDescription) -> Outcome {
    let sid = SourceId::new(id, 0);
    Outcome::single(sid, description, StaticProvider::new([(sid, g_per_kwh)]))
}

/// The world-average grid intensity, in gCO2eq/kWh.
pub const WORLD_AVERAGE_G_CO2_PER_KWH: f64 = 475.0;
