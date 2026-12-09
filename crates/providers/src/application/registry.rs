//! [ProviderRegistry]: the four chains, power, location, intensity and
//! forecast, run in that order.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use carbontracker::{Fidelity, GridLocation, PowerDomain, ProviderId, Sample, SourceDescription, SourceKind};
use chrono::Utc;

use crate::adapters::intensity::constant::{
    constant_intensity, STATED_UNIT, WORLD_AVERAGE_G_PER_KWH, WORLD_AVERAGE_UNIT,
};
use crate::adapters::intensity::country_average::probe_country_average;
use crate::adapters::intensity::electricity_maps::{
    probe_electricity_maps, probe_electricity_maps_forecast, Api, base_url, ForecastProbe,
};
use crate::adapters::intensity::energinet::{probe_energinet, probe_energinet_forecast, ENERGINET, ENERGINET_URL};
use crate::adapters::intensity::energy_charts::{
    probe_energy_charts, probe_energy_charts_forecast, EnergyChartsForecast, ENERGY_CHARTS, ENERGY_CHARTS_URL,
};
use crate::adapters::intensity::neso::{self, probe_neso, probe_neso_forecast, NESO, NESO_URL};
use crate::adapters::power::constant::{constant_device, constant_power};
use crate::adapters::power::generic_cpu::probe_generic_cpu;
#[cfg(target_os = "macos")]
use crate::adapters::power::ioreport::{probe_ioreport, IOREPORT_DOMAINS};
#[cfg(target_os = "macos")]
use crate::adapters::power::macmon::{probe_macmon, MACMON_DOMAINS};
use crate::adapters::power::nvml::probe_nvml;
#[cfg(target_os = "macos")]
use crate::adapters::power::powermetrics::{probe_powermetrics, POWERMETRICS_DOMAINS};
#[cfg(target_os = "linux")]
use crate::adapters::power::rapl::probe_rapl;
use crate::adapters::system::ip_geolocation::{estimate_by_ip, IP_GEOLOCATION, IP_GEOLOCATION_URL};
use crate::application::chain::Chain;
use crate::application::forecaster::{Fetch, Forecaster};
use crate::application::resolution::{ProbeProgress, Resolution};
use crate::domain::config::{KeyedService, ProbeConfig, ProbeConfigError};
use crate::domain::location::Location;
use crate::domain::verdict::Verdict;
use crate::ports::{Outcome, Probed};

// Fixed per candidate so ids are stable across runs and a probe can mint
// `SourceId`s before knowing whether it wins.
pub(crate) const STATIC_POWER: ProviderId = ProviderId(0);
#[cfg(target_os = "linux")]
pub(crate) const RAPL: ProviderId = ProviderId(1);
pub(crate) const NVML: ProviderId = ProviderId(2);
#[cfg(target_os = "macos")]
pub(crate) const MACMON: ProviderId = ProviderId(3);
#[cfg(target_os = "macos")]
pub(crate) const POWERMETRICS: ProviderId = ProviderId(4);
pub(crate) const GENERIC_CPU: ProviderId = ProviderId(5);
pub(crate) const STATIC_INTENSITY: ProviderId = ProviderId(6);
pub(crate) const ELECTRICITY_MAPS: ProviderId = ProviderId(7);
pub(crate) const GLOBAL_AVERAGE: ProviderId = ProviderId(8);
pub(crate) const COUNTRY_AVERAGE: ProviderId = ProviderId(10);
pub(crate) const STATIC_CPU: ProviderId = ProviderId(13);
pub(crate) const STATIC_GPU: ProviderId = ProviderId(14);
/// NVML GPUs without an energy counter, read by their power instead.
pub(crate) const NVML_POWER: ProviderId = ProviderId(15);
#[cfg(target_os = "macos")]
pub(crate) const IOREPORT: ProviderId = ProviderId(16);
pub(crate) const ENERGINET_ID: ProviderId = ProviderId(17);
pub(crate) const NESO_ID: ProviderId = ProviderId(18);
pub(crate) const ENERGY_CHARTS_ID: ProviderId = ProviderId(19);

const ELECTRICITY_MAPS_FORECAST: &str = "electricity-maps-forecast";

/// The default provider registry: the ranked candidates above, probed
/// against what [ProbeConfig] asks for.
pub struct ProviderRegistry {
    config: ProbeConfig,
    endpoints: Endpoints,
}

/// Where the network candidates ask, and how long a request may take.
/// Swapped for a fake server in tests.
#[derive(Debug, Clone)]
pub(crate) struct Endpoints {
    pub(crate) ip_geolocation: String,
    /// Base URLs; the candidates append the endpoint's path.
    pub(crate) electricity_maps: String,
    pub(crate) energinet: String,
    pub(crate) neso: String,
    pub(crate) energy_charts: String,
    /// Bounds every request, while probing and on later readouts, so a slow
    /// service never hangs probing or the tracker thread.
    pub(crate) timeout: Duration,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            ip_geolocation: IP_GEOLOCATION_URL.to_owned(),
            electricity_maps: base_url(),
            energinet: ENERGINET_URL.to_owned(),
            neso: NESO_URL.to_owned(),
            energy_charts: ENERGY_CHARTS_URL.to_owned(),
            timeout: Duration::from_secs(2),
        }
    }
}

impl ProviderRegistry {
    /// # Errors
    ///
    /// [ProbeConfigError] if `config` is invalid; nothing is probed.
    pub fn new(config: ProbeConfig) -> Result<Self, ProbeConfigError> {
        config.validate()?;
        Ok(Self { config, endpoints: Endpoints::default() })
    }

    #[cfg(test)]
    pub(crate) fn with_endpoints(mut self, endpoints: Endpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// Probe this host. Never fails: a candidate that can't serve is declined
    /// and recorded in the [Resolution].
    pub async fn probe(&self) -> Resolution {
        self.probe_with(|_| {}).await
    }

    /// [Self::probe], reporting progress to `on_progress` as it goes.
    pub async fn probe_with(&self, mut on_progress: impl FnMut(ProbeProgress)) -> Resolution {
        let config = &self.config;
        let net = Net::new(&self.endpoints, config);
        let mut chain = Chain::new(&config.measure, &mut on_progress);
        probe_power(&mut chain, config).await;
        let location = probe_location(&mut chain, config, &net).await;
        // The forecast must be for the grid the run is billed against.
        let grid = probe_intensity(&mut chain, config, location.as_ref(), &net).await;
        let forecaster = probe_forecast(&mut chain, config, location.as_ref(), &grid, &net).await;
        chain.result.forecaster = Some(forecaster);
        chain.result.location = location;
        chain.result
    }
}

/// What the network candidates share: one client, bounded by the timeout.
pub(crate) struct Net {
    client: reqwest::Client,
    endpoints: Endpoints,
    electricity_maps: Option<Api>,
    neso: neso::Api,
}

impl Net {
    fn new(endpoints: &Endpoints, config: &ProbeConfig) -> Self {
        // No idle connections: probing may run on a runtime that is dropped
        // right after (the Python bindings do), and a pooled connection would
        // stay tied to it. Requests are rare, so pooling buys nothing.
        let client = reqwest::Client::builder()
            .timeout(endpoints.timeout)
            .pool_max_idle_per_host(0)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let electricity_maps = config
            .grid
            .api_keys
            .get(&KeyedService::ElectricityMaps)
            .map(|key| Api::new(&client, &endpoints.electricity_maps, key));
        let neso = neso::Api::new(&client, &endpoints.neso);
        Self { client, endpoints: endpoints.clone(), electricity_maps, neso }
    }
}

/// The intensity the chain resolved: its value now, the grid it measures,
/// and who published it.
struct Grid {
    g_per_kwh: f64,
    /// `None` when the intensity's provider doesn't know it: a stated figure
    /// with no stated location.
    location: Option<GridLocation>,
    publisher: Publisher,
}

/// Who billed the run: the forecast is asked only of the same publisher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Publisher {
    ElectricityMaps,
    Energinet,
    Neso,
    EnergyCharts,
    /// A table, a constant or a stated figure: nobody publishes a forecast.
    Nobody,
}

/// The grid an outcome's first grid source describes; `None` when it has
/// none, or its provider doesn't know the grid.
fn grid_of(outcome: &Outcome) -> Option<&GridLocation> {
    outcome.descriptions.iter().find_map(|(_, description)| match description {
        SourceDescription::Intensity { location, .. } => location.as_ref(),
        SourceDescription::Power { .. } => None,
    })
}

/// A stated location is used as given; otherwise the estimators run, best
/// first. Fills no coverage slot: it is an input to the grid chains.
async fn probe_location(chain: &mut Chain<'_>, config: &ProbeConfig, net: &Net) -> Option<Location> {
    if let Some(stated) = &config.grid.location {
        let location = Location::Stated(stated.clone());
        chain.record("stated-location", Verdict::Located(location.clone()));
        chain.record(IP_GEOLOCATION, Verdict::NotWanted);
        return Some(location);
    }

    // A pinned run touches no network.
    if config.pinned.intensity.is_some() {
        chain.record(IP_GEOLOCATION, Verdict::NotWanted);
        return None;
    }

    chain.probing(IP_GEOLOCATION);
    let estimate = match estimate_by_ip(&net.client, &net.endpoints.ip_geolocation).await {
        Ok(estimate) => estimate,
        Err(reason) => {
            chain.record(IP_GEOLOCATION, Verdict::Declined(reason));
            return None;
        }
    };
    let location = Location::Estimated(estimate);
    chain.record(IP_GEOLOCATION, Verdict::Located(location.clone()));
    Some(location)
}

async fn probe_power(chain: &mut Chain<'_>, config: &ProbeConfig) {
    // Static power replaces all probing.
    if let Some(watts) = config.pinned.power {
        chain.probing("static");
        chain.take(STATIC_POWER, "static", Ok(constant_power(STATIC_POWER, watts.get())));
        return;
    }

    // Before every probe of their domain, which they then replace.
    let pinned = [
        (STATIC_CPU, "static-cpu", PowerDomain::Cpu, config.pinned.cpu_power),
        (STATIC_GPU, "static-gpu", PowerDomain::Gpu, config.pinned.gpu_power),
    ];
    for (id, name, domain, watts) in pinned {
        let Some(watts) = watts else { continue };
        if chain.worth_probing(name, &[domain]) {
            chain.take(id, name, Ok(constant_device(id, "static", domain, watts.get(), Fidelity::Stated)));
            chain.pinned.push(domain);
        }
    }

    #[cfg(target_os = "linux")]
    if chain.worth_probing("rapl", &[PowerDomain::Cpu, PowerDomain::Ram]) {
        chain.take(RAPL, "rapl", probe_rapl(RAPL));
    }

    // Before SoC probes: otherwise an integrated `Gpu` slot would hide discrete cards.
    // One look at the driver finds both: the GPUs with an energy counter, and the rest.
    if chain.worth_probing("nvml-energy", &[PowerDomain::Gpu]) {
        let found = probe_nvml(NVML, NVML_POWER, config.processes.as_deref());
        chain.take(NVML, "nvml-energy", found.energy);
        chain.probing("nvml-power");
        chain.take(NVML_POWER, "nvml-power", found.power);
    } else {
        chain.record("nvml-power", Verdict::NotWanted);
    }

    // IOReport's running totals, read when asked: a counter, so a cut is
    // billed exactly. macmon then serves only the system rail.
    #[cfg(target_os = "macos")]
    if chain.worth_probing("ioreport", &IOREPORT_DOMAINS) {
        chain.take(IOREPORT, "ioreport", probe_ioreport(IOREPORT));
    }

    // macmon needs no root and is fast; powermetrics (~2.3s/sample) is the
    // Intel-Mac fallback where IOReport has no power channel.
    #[cfg(target_os = "macos")]
    if chain.worth_probing("macmon", &MACMON_DOMAINS) {
        chain.take(MACMON, "macmon", probe_macmon(MACMON).await);
    }

    #[cfg(target_os = "macos")]
    if chain.worth_probing("powermetrics", &POWERMETRICS_DOMAINS) {
        chain.take(POWERMETRICS, "powermetrics", probe_powermetrics(POWERMETRICS).await);
    }

    if chain.worth_probing("generic-cpu", &[PowerDomain::Cpu]) {
        chain.take(GENERIC_CPU, "generic-cpu", Ok(probe_generic_cpu(GENERIC_CPU)));
    }
}

/// Returns the resolved intensity, for the forecast chain to match.
async fn probe_intensity(
    chain: &mut Chain<'_>,
    config: &ProbeConfig,
    location: Option<&Location>,
    net: &Net,
) -> Grid {
    // A stated figure knows the grid only if it was stated too.
    if let Some(fixed) = config.pinned.intensity.map(|intensity| intensity.get()) {
        let stated = config.grid.location.clone();
        chain.probing("static");
        let description = SourceDescription::Intensity { location: stated.clone(), fidelity: Fidelity::Stated, unit: STATED_UNIT };
        chain.take(STATIC_INTENSITY, "static", Ok(constant_intensity(STATIC_INTENSITY, fixed, description)));
        return Grid { g_per_kwh: fixed, location: stated, publisher: Publisher::Nobody };
    }

    let mut resolved = None;
    let em = net.electricity_maps.clone();
    let candidates = [
        (ELECTRICITY_MAPS, "electricity-maps", Publisher::ElectricityMaps),
        // The grid's own operator before an aggregator.
        (ENERGINET_ID, ENERGINET, Publisher::Energinet),
        (NESO_ID, NESO, Publisher::Neso),
        (ENERGY_CHARTS_ID, ENERGY_CHARTS, Publisher::EnergyCharts),
        (COUNTRY_AVERAGE, "country-average", Publisher::Nobody),
    ];
    for (id, name, publisher) in candidates {
        let probed = match publisher {
            Publisher::ElectricityMaps => next(chain, name, probe_electricity_maps(id, em.clone(), location)).await,
            Publisher::Energinet => {
                next(chain, name, probe_energinet(id, &net.client, &net.endpoints.energinet, location)).await
            }
            Publisher::Neso => next(chain, name, probe_neso(id, net.neso.clone(), location)).await,
            Publisher::EnergyCharts => {
                next(chain, name, probe_energy_charts(id, &net.client, &net.endpoints.energy_charts, location)).await
            }
            Publisher::Nobody => next(chain, name, async { probe_country_average(id, location) }).await,
        };
        let Some(probed) = probed else { continue };
        resolved = resolved_grid(probed.as_ref().ok(), publisher);
        chain.take(id, name, probed.map(|(outcome, _)| outcome));
    }

    if chain.already_has(SourceKind::Intensity) {
        chain.record("global-average", Verdict::Covered);
    } else {
        chain.probing("global-average");
        let world = SourceDescription::Intensity {
            location: Some(GridLocation::Global),
            fidelity: Fidelity::Assumed,
            unit: WORLD_AVERAGE_UNIT,
        };
        let floor = constant_intensity(GLOBAL_AVERAGE, WORLD_AVERAGE_G_PER_KWH, world);
        chain.take(GLOBAL_AVERAGE, "global-average", Ok(floor));
    }

    resolved.unwrap_or(Grid {
        g_per_kwh: WORLD_AVERAGE_G_PER_KWH,
        location: Some(GridLocation::Global),
        publisher: Publisher::Nobody,
    })
}

/// Probes the next intensity candidate, or records it as covered when an
/// earlier one already serves; `probe` sends nothing until awaited. An
/// explicit check, since a country's or `Global` coverage never collides
/// with a zone's.
async fn next(
    chain: &mut Chain<'_>,
    name: &'static str,
    probe: impl Future<Output = Probed<(Outcome, f64)>>,
) -> Option<Probed<(Outcome, f64)>> {
    if chain.already_has(SourceKind::Intensity) {
        chain.record(name, Verdict::Covered);
        return None;
    }
    chain.probing(name);
    Some(probe.await)
}

fn resolved_grid(probed: Option<&(Outcome, f64)>, publisher: Publisher) -> Option<Grid> {
    let (outcome, g_per_kwh) = probed?;
    Some(Grid { g_per_kwh: *g_per_kwh, location: Some(grid_of(outcome)?.clone()), publisher })
}

/// A published forecast, whoever published it: the grid it is for, the curve
/// fetched while probing, how far it reaches, and how to fetch it again.
struct Published {
    location: GridLocation,
    curve: Vec<Sample>,
    horizon: Duration,
    fetch: Fetch,
}

impl From<ForecastProbe> for Published {
    fn from(probed: ForecastProbe) -> Self {
        let location = GridLocation::Zone { zone_id: probed.zone };
        Self { location, curve: probed.curve, horizon: probed.horizon, fetch: probed.fetch }
    }
}

impl From<EnergyChartsForecast> for Published {
    fn from(probed: EnergyChartsForecast) -> Self {
        let location = GridLocation::Country { country_code: probed.country.to_string() };
        Self { location, curve: probed.curve, horizon: probed.horizon, fetch: probed.fetch }
    }
}

/// The forecast for the grid the run is billed against: pinned, published,
/// or the resolved intensity held flat. Never fails.
async fn probe_forecast(
    chain: &mut Chain<'_>,
    config: &ProbeConfig,
    location: Option<&Location>,
    grid: &Grid,
    net: &Net,
) -> Forecaster {
    let horizon = config.grid.forecast_horizon;

    if let Some(fixed) = config.pinned.intensity.map(|intensity| intensity.get()) {
        chain.probing("static");
        return serve(chain, flat(fixed, grid.location.clone(), horizon, Fidelity::Stated, "static"));
    }

    // The publisher that billed the run, or Electricity Maps; never another
    // publisher, and never Electricity Maps about a grid an open source serves.
    let name = match grid.publisher {
        Publisher::Energinet => "energinet-forecast",
        Publisher::Neso => "neso-forecast",
        Publisher::EnergyCharts => "energy-charts-forecast",
        Publisher::ElectricityMaps | Publisher::Nobody => ELECTRICITY_MAPS_FORECAST,
    };
    if name != ELECTRICITY_MAPS_FORECAST {
        chain.record(ELECTRICITY_MAPS_FORECAST, Verdict::NotWanted);
    }
    chain.probing(name);
    let published: Probed<Published> = match grid.publisher {
        Publisher::Energinet => {
            probe_energinet_forecast(&net.client, &net.endpoints.energinet, location, horizon).await.map(Into::into)
        }
        Publisher::Neso => probe_neso_forecast(net.neso.clone(), location, horizon).await.map(Into::into),
        Publisher::EnergyCharts => {
            probe_energy_charts_forecast(&net.client, &net.endpoints.energy_charts, location, horizon)
                .await
                .map(Into::into)
        }
        Publisher::ElectricityMaps | Publisher::Nobody => {
            probe_electricity_maps_forecast(net.electricity_maps.clone(), location, horizon).await.map(Into::into)
        }
    };
    // Never told about one grid and billed against another.
    let published = published.and_then(|published| match &grid.location {
        Some(billed) if *billed == published.location => Ok(published),
        Some(billed) => Err(format!("the forecast is for {}, but the run is billed against {billed}", published.location)),
        None => Err(format!("the forecast is for {}, but the run's grid is not known", published.location)),
    });
    match published {
        Ok(published) => {
            let forecaster =
                Forecaster::new(Some(published.location), Fidelity::Measured, published.horizon, name, published.fetch)
                    .primed(published.curve);
            let forecaster = serve(chain, forecaster);
            chain.record("projection", Verdict::Covered);
            return forecaster;
        }
        Err(reason) => chain.record(name, Verdict::Declined(reason)),
    }

    chain.probing("projection");
    // The global average held flat is a guess, not a projection of anything measured.
    let fidelity = if grid.location == Some(GridLocation::Global) && grid.g_per_kwh == WORLD_AVERAGE_G_PER_KWH {
        Fidelity::Assumed
    } else {
        Fidelity::Modelled
    };
    serve(chain, flat(grid.g_per_kwh, grid.location.clone(), horizon, fidelity, "projection"))
}

/// Record `forecaster` as serving under its candidate's name.
fn serve(chain: &mut Chain<'_>, forecaster: Forecaster) -> Forecaster {
    let verdict = Verdict::Forecasting {
        location: forecaster.location().cloned(),
        fidelity: forecaster.fidelity(),
        horizon: forecaster.horizon(),
    };
    chain.record(forecaster.served_by(), verdict);
    forecaster
}

/// A forecast that is one value all the way out: two points, from now to
/// `horizon` ahead, so the curve covers the interval.
pub(crate) fn flat(
    g_per_kwh: f64,
    location: Option<GridLocation>,
    horizon: Duration,
    fidelity: Fidelity,
    served_by: &'static str,
) -> Forecaster {
    let fetch: Fetch = Arc::new(move || {
        let now = Utc::now();
        let end = now + chrono::Duration::from_std(horizon).unwrap_or(chrono::Duration::zero());
        Some(vec![Sample::new(now, g_per_kwh), Sample::new(end, g_per_kwh)])
    });
    Forecaster::new(location, fidelity, horizon, served_by, fetch)
}
