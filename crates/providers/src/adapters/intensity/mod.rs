//! Intensity and forecast candidates: stated values, Electricity Maps,
//! Energinet, the country table and the world average.

pub(crate) mod constant;
pub(crate) mod country_average;
pub(crate) mod electricity_maps;
// Not in the chains yet.
#[allow(dead_code)]
pub(crate) mod energinet;
pub(crate) mod neso;
#[allow(dead_code, reason = "not yet in the chains")]
pub(crate) mod energy_charts;

#[cfg(test)]
mod tests {
    /// AC/ENG-67: every intensity read over the network gives up before the
    /// engine's default read timeout would abandon it.
    #[test]
    fn every_network_read_bounds_its_wait_below_the_engine_s_timeout() {
        let engine = carbontracker::FetchPolicy::default().timeout;
        for (provider, timeout) in [
            ("electricity maps", super::electricity_maps::FETCH_TIMEOUT),
            ("energinet", super::energinet::FETCH_TIMEOUT),
            ("energy charts", super::energy_charts::FETCH_TIMEOUT),
            ("neso", super::neso::FETCH_TIMEOUT),
        ] {
            assert!(timeout < engine, "{provider}: {timeout:?} is not under {engine:?}");
        }
    }
}
