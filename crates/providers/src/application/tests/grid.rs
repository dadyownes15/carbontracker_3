//! The location, intensity and forecast chains end to end, against one fake
//! server standing in for ipinfo, Electricity Maps and the open sources:
//! offline, and the fake's request log shows exactly what was sent.

use std::time::{Duration, Instant};

use chrono::{DurationRound, TimeDelta, Utc};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use carbontracker::{
    Fidelity, GramsPerKwh, GridLocation, SourceDescription, SourceKind, Watts,
};

use carbontracker::{Cooldown, Reading, SourceId};

use crate::adapters::intensity::country_average::country_intensity;
use crate::adapters::intensity::energinet::ENERGINET;
use crate::adapters::intensity::energy_charts::ENERGY_CHARTS;
use crate::adapters::intensity::neso::NESO;
use crate::application::registry::{ELECTRICITY_MAPS, ENERGINET_ID, GLOBAL_AVERAGE};
use crate::application::Endpoints;
use crate::*;
use carbontracker::IntensityUnit;

const KEY: &str = "test-key";
const IPINFO: &str = include_str!("fixtures/ipinfo.json");
const LATEST: &str = include_str!("fixtures/latest.json");
const FORECAST: &str = include_str!("fixtures/forecast.json");
const LATEST_PATH: &str = "/v3/carbon-intensity/latest";
const FORECAST_PATH: &str = "/v3/carbon-intensity/forecast";
const TIMEOUT: Duration = Duration::from_millis(200);

fn config(location: Option<GridLocation>, key: bool) -> ProbeConfig {
    ProbeConfig {
        grid: GridConfig {
            location,
            api_keys: key.then(|| (KeyedService::ElectricityMaps, ApiKey::new(KEY))).into_iter().collect(),
            ..GridConfig::default()
        },
        // Only the grid varies.
        pinned: Pinned { power: Some(Watts::new(10.0).unwrap()), ..Pinned::default() },
        ..ProbeConfig::default()
    }
}

/// Every service at `server`: their paths do not overlap.
fn endpoints(server: &MockServer) -> Endpoints {
    Endpoints {
        ip_geolocation: format!("{}/json", server.uri()),
        electricity_maps: format!("{}/v3", server.uri()),
        energinet: server.uri(),
        neso: server.uri(),
        energy_charts: server.uri(),
        timeout: TIMEOUT,
    }
}

async fn probe(server: &MockServer, config: ProbeConfig) -> Resolution {
    ProviderRegistry::new(config).unwrap().with_endpoints(endpoints(server)).probe().await
}

fn verdict(resolution: &Resolution, name: &str) -> Verdict {
    resolution
        .candidates()
        .iter()
        .find(|outcome| outcome.name == name)
        .map(|outcome| outcome.verdict.clone())
        .unwrap_or_else(|| panic!("{name} is recorded: {:?}", resolution.candidates()))
}

/// The reason `name` declined; panics if it did not.
fn declined(resolution: &Resolution, name: &str) -> String {
    match verdict(resolution, name) {
        Verdict::Declined(reason) => reason,
        other => panic!("{name} did not decline: {other:?}"),
    }
}

fn serving(resolution: &Resolution, name: &str) -> bool {
    matches!(verdict(resolution, name), Verdict::Serving(_) | Verdict::Located(_) | Verdict::Forecasting { .. })
}

/// The single intensity, and the forecast; panics on two intensities.
fn grid_sources(resolution: &Resolution) -> (SourceDescription, Forecaster) {
    let found: Vec<_> =
        resolution.sources().filter(|(_, s)| s.kind() == SourceKind::Intensity).map(|(_, s)| s.clone()).collect();
    assert_eq!(found.len(), 1, "one intensity per run: {found:?}");
    let forecaster = resolution.forecaster.clone().expect("the forecast chain ran");
    (found.into_iter().next().unwrap(), forecaster)
}

fn zone(id: &str) -> GridLocation {
    GridLocation::Zone { zone_id: id.to_owned() }
}

fn country(code: &str) -> GridLocation {
    GridLocation::Country { country_code: code.to_owned() }
}

fn location_of(description: &SourceDescription) -> Option<&GridLocation> {
    match description {
        SourceDescription::Intensity { location, .. } => location.as_ref(),
        SourceDescription::Power { .. } => panic!("not a grid source"),
    }
}

/// The forecast fixture with its points moved to start this hour, as the
/// live API answers; `zone` replaces the fixture's.
fn forecast_answer(zone: &str) -> String {
    let mut answer: serde_json::Value = serde_json::from_str(FORECAST).unwrap();
    let hour = Utc::now().duration_trunc(TimeDelta::hours(1)).unwrap();
    for (index, point) in answer["forecast"].as_array_mut().unwrap().iter_mut().enumerate() {
        point["datetime"] = (hour + TimeDelta::hours(index as i64)).to_rfc3339().into();
    }
    answer["zone"] = zone.into();
    answer.to_string()
}

fn latest_answer(zone: &str) -> String {
    let mut answer: serde_json::Value = serde_json::from_str(LATEST).unwrap();
    answer["zone"] = zone.into();
    answer.to_string()
}

fn ok(body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string(body.into())
}

async fn serve_ipinfo(server: &MockServer) {
    Mock::given(method("GET")).and(path("/json")).respond_with(ok(IPINFO)).mount(server).await;
}

/// Electricity Maps answering only a query for the fixture's coordinates,
/// with the key, caller lookup off and lifecycle factors.
async fn serve_by_coordinates(server: &MockServer, endpoint: &str, answer: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(endpoint))
        .and(header("auth-token", KEY))
        .and(query_param("lat", "55.6759"))
        .and(query_param("lon", "12.5655"))
        .and(query_param("disableCallerLookup", "true"))
        .and(query_param("emissionFactorType", "lifecycle"))
        .respond_with(answer)
        .mount(server)
        .await;
}

async fn requests_to(server: &MockServer, endpoint: &str) -> usize {
    server.received_requests().await.unwrap().iter().filter(|request| request.url.path() == endpoint).count()
}

/// The forecast, as it stands now.
async fn forecast(forecaster: &Forecaster) -> Option<ForecastReport> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    forecaster.ask(move |report| {
        let _ = reply.send(report);
    });
    answer.await.expect("every ask is answered")
}

/// AC/PROV-6 AC/PROV-7 AC/PROV-8 AC/PROV-17 AC/PROV-18 AC/PROV-19
#[tokio::test]
async fn no_config_with_a_key_bills_and_forecasts_the_estimated_zone() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ok(LATEST)).await;
    serve_by_coordinates(&server, FORECAST_PATH, ok(forecast_answer("DK-DK2"))).await;

    let resolution = probe(&server, config(None, true)).await;

    assert!(matches!(resolution.location(), Some(Location::Estimated(estimate)) if estimate.country.as_str() == "DK"));
    assert!(serving(&resolution, "ip-geolocation"));
    assert!(serving(&resolution, "electricity-maps"));
    assert_eq!(verdict(&resolution, "country-average"), Verdict::Covered);
    assert_eq!(verdict(&resolution, "global-average"), Verdict::Covered);
    assert!(serving(&resolution, "electricity-maps-forecast"));
    assert_eq!(verdict(&resolution, "projection"), Verdict::Covered);

    let (intensity, forecast) = grid_sources(&resolution);
    // AC/PROV-56
    assert_eq!(intensity, SourceDescription::Intensity { location: Some(zone("DK-DK2")), fidelity: Fidelity::Measured, unit: IntensityUnit::GramsCo2eq });
    assert_eq!((forecast.location(), forecast.fidelity()), (Some(&zone("DK-DK2")), Fidelity::Measured));
    // The answer reaches less far than the configured day.
    assert!(forecast.horizon() < GridConfig::default().forecast_horizon, "{:?}", forecast.horizon());

    let asked = server.received_requests().await.unwrap();
    let forecast_query = asked.iter().find(|request| request.url.path() == FORECAST_PATH).unwrap();
    assert!(forecast_query.url.query_pairs().any(|(key, value)| key == "horizonHours" && value == "24"));
}

/// AC/PROV-7 AC/PROV-8 AC/PROV-17 AC/PROV-46 AC/PROV-53
#[tokio::test]
async fn no_config_and_no_key_bills_the_estimated_country_average() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;

    let resolution = probe(&server, config(None, false)).await;

    assert_eq!(declined(&resolution, "electricity-maps"), "no Electricity Maps key");
    assert!(serving(&resolution, "country-average"));
    assert_eq!(declined(&resolution, "electricity-maps-forecast"), "no Electricity Maps key");
    let day = Duration::from_secs(24 * 3600);
    let projecting = Verdict::Forecasting { location: Some(country("DK")), fidelity: Fidelity::Modelled, horizon: day };
    assert_eq!(verdict(&resolution, "projection"), projecting);

    let (intensity, forecast) = grid_sources(&resolution);
    // AC/PROV-56
    assert_eq!(intensity, SourceDescription::Intensity { location: Some(country("DK")), fidelity: Fidelity::Modelled, unit: IntensityUnit::GramsCo2eq });
    assert_eq!(forecast.location(), Some(&country("DK")), "the projection is on the intensity's grid");
    assert_eq!(requests_to(&server, LATEST_PATH).await + requests_to(&server, FORECAST_PATH).await, 0);
}

/// AC/PROV-4
#[tokio::test]
async fn a_stated_location_is_never_estimated() {
    let server = MockServer::start().await;

    let resolution = probe(&server, config(Some(zone("DK-DK2")), false)).await;

    assert!(matches!(resolution.location(), Some(Location::Stated(_))));
    assert!(serving(&resolution, "stated-location"));
    assert_eq!(verdict(&resolution, "ip-geolocation"), Verdict::NotWanted);
    assert!(serving(&resolution, "country-average"), "DK-DK2 is in Denmark");
    assert_eq!(requests_to(&server, "/json").await, 0, "the IP service was not asked");
}

/// AC/PROV-4 AC/PROV-15 AC/PROV-16 AC/PROV-17 AC/PROV-18 AC/OPEN-35
#[tokio::test]
async fn a_stated_global_or_pinned_intensity_touches_no_network() {
    let mut pinned = config(None, true);
    pinned.pinned.intensity = Some(GramsPerKwh::new(100.0).unwrap());
    let mut pinned_and_stated = pinned.clone();
    pinned_and_stated.grid.location = Some(zone("DK-DK2"));

    // The global average held flat is assumed; a pinned figure is stated.
    let cases = [
        (config(Some(GridLocation::Global), true), Fidelity::Assumed),
        (pinned, Fidelity::Stated),
        (pinned_and_stated, Fidelity::Stated),
    ];
    for (config, fidelity) in cases {
        let server = MockServer::start().await;
        let resolution = probe(&server, config).await;

        assert_eq!(verdict(&resolution, "ip-geolocation"), Verdict::NotWanted);
        assert!(server.received_requests().await.unwrap().is_empty(), "{:?}", resolution.candidates());
        let (intensity, forecast) = grid_sources(&resolution);
        assert_eq!(forecast.location(), location_of(&intensity), "the forecast is for the billed grid");
        assert_eq!(forecast.fidelity(), fidelity);
    }
}

/// A stated figure knows the grid only if it was stated too: with no
/// location, neither the intensity nor its forecast has one.
/// AC/PROV-54
#[tokio::test]
async fn a_stated_intensity_describes_only_the_grid_it_was_given() {
    // AC/PROV-57: and says nothing of what its grams count.
    for (location, expected) in [(None, None), (Some(country("DK")), Some(country("DK")))] {
        let mut stated = config(location, false);
        stated.pinned.intensity = Some(GramsPerKwh::new(120.0).unwrap());
        let server = MockServer::start().await;
        let resolution = probe(&server, stated).await;

        let (intensity, forecaster) = grid_sources(&resolution);
        let described = SourceDescription::Intensity { location: expected.clone(), fidelity: Fidelity::Stated, unit: IntensityUnit::GramsCo2eq };
        assert_eq!(intensity, described);
        assert_eq!(forecaster.location(), expected.as_ref());
        let report = forecast(&forecaster).await.expect("a flat curve");
        assert_eq!(report.location, expected);
    }
}

/// The world average's own figure, stated with no location, is still a
/// stated figure and never the assumed world average.
/// AC/PROV-18 AC/PROV-54
#[tokio::test]
async fn a_stated_intensity_s_forecast_is_never_assumed() {
    for figure in [120.0, WORLD_AVERAGE_G_PER_KWH] {
        let mut stated = config(None, false);
        stated.pinned.intensity = Some(GramsPerKwh::new(figure).unwrap());
        let server = MockServer::start().await;
        let (intensity, forecast) = grid_sources(&probe(&server, stated).await);
        assert_eq!(intensity.fidelity(), Fidelity::Stated);
        assert_eq!((forecast.location(), forecast.fidelity()), (None, Fidelity::Stated));
    }
}

/// A serving candidate's verdict is what it serves: a source candidate's
/// source ids, a location candidate's location, a forecaster's grid,
/// fidelity and horizon.
/// AC/PROV-55
#[tokio::test]
async fn a_serving_verdict_holds_what_it_serves() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    let resolution = probe(&server, config(None, false)).await;

    let (intensity, _) = grid_sources(&resolution);
    let id = resolution.sources().find(|(_, source)| **source == intensity).map(|(id, _)| id).unwrap();
    assert_eq!(verdict(&resolution, "country-average"), Verdict::Serving(vec![id]));
    let Verdict::Located(Location::Estimated(estimate)) = verdict(&resolution, "ip-geolocation") else {
        panic!("ip-geolocation located the host: {:?}", resolution.candidates());
    };
    assert_eq!(estimate.country.as_str(), "DK");
    assert!(matches!(
        verdict(&resolution, "projection"),
        Verdict::Forecasting { location: Some(ref location), fidelity: Fidelity::Modelled, .. } if *location == country("DK")
    ));

    let stated = probe(&server, config(Some(zone("DK-DK2")), false)).await;
    assert_eq!(verdict(&stated, "stated-location"), Verdict::Located(Location::Stated(zone("DK-DK2"))));
}

/// AC/PROV-6 AC/PROV-7 AC/PROV-9 AC/PROV-46 AC/PROV-53
#[tokio::test]
async fn an_ip_service_that_is_slow_failing_or_countryless_falls_to_the_global_average() {
    for (answer, why) in [
        (ok(IPINFO).set_delay(Duration::from_secs(5)), "ipinfo.io did not answer in time"),
        (ResponseTemplate::new(500), "500"),
        (ok(r#"{"ip":"127.0.0.1","bogon":true}"#), "no country"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/json")).respond_with(answer).mount(&server).await;

        let started = Instant::now();
        let mut resolution = probe(&server, config(None, true)).await;

        assert!(started.elapsed() < Duration::from_secs(2), "the timeout bounds probing");
        assert_eq!(resolution.location(), None);
        let reason = declined(&resolution, "ip-geolocation");
        assert!(reason.contains(why), "{reason:?} says {why:?}");
        assert!(serving(&resolution, "global-average"));
        assert!(serving(&resolution, "projection"));

        let (intensity, _) = grid_sources(&resolution);
        // AC/PROV-56
        assert_eq!(intensity, SourceDescription::Intensity { location: Some(GridLocation::Global), fidelity: Fidelity::Assumed, unit: IntensityUnit::GramsCo2eq });
        let mut global = resolution.providers.remove(&GLOBAL_AVERAGE).expect("the global average serves");
        let read = global.read().unwrap();
        assert!(
            matches!(read.get(SourceId::new(GLOBAL_AVERAGE, 0)), Some(Reading::Samples(samples)) if samples[0].value() == 471.0),
            "{read:?}"
        );
    }
}

/// AC/OPEN-10 AC/OPEN-24
#[tokio::test]
async fn coordinates_no_source_covers_fall_to_the_global_average_without_a_request() {
    let server = MockServer::start().await;
    let open_sea = GridLocation::Coordinates { latitude: 0.0, longitude: -150.0 };

    let resolution = probe(&server, config(Some(open_sea), false)).await;

    for candidate in ["electricity-maps", "energinet", "neso", "energy-charts", "country-average"] {
        declined(&resolution, candidate);
    }
    assert!(serving(&resolution, "global-average"));
    assert!(server.received_requests().await.unwrap().is_empty(), "{:?}", resolution.candidates());
    let (intensity, _) = grid_sources(&resolution);
    // AC/PROV-56
    assert_eq!(intensity, SourceDescription::Intensity { location: Some(GridLocation::Global), fidelity: Fidelity::Assumed, unit: IntensityUnit::GramsCo2eq });
}

/// AC/PROV-7 AC/PROV-8 AC/PROV-53
#[tokio::test]
async fn a_refused_key_falls_to_the_country_average() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ResponseTemplate::new(401)).await;
    serve_by_coordinates(&server, FORECAST_PATH, ResponseTemplate::new(401)).await;

    let resolution = probe(&server, config(None, true)).await;

    for candidate in ["electricity-maps", "electricity-maps-forecast"] {
        let reason = declined(&resolution, candidate);
        assert!(reason.contains("refused the key (401 Unauthorized)"), "{candidate}: {reason:?}");
    }
    assert!(serving(&resolution, "country-average"));
    assert!(serving(&resolution, "projection"));
}

/// A free key reaches one country's zone but not its sub-zones.
/// AC/PROV-10
#[tokio::test]
async fn a_key_refused_the_precise_zone_falls_back_to_the_country_zone() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ResponseTemplate::new(401)).await;
    serve_by_coordinates(&server, FORECAST_PATH, ResponseTemplate::new(401)).await;
    Mock::given(path(LATEST_PATH))
        .and(query_param("zone", "DK"))
        .and(query_param("disableCallerLookup", "true"))
        .respond_with(ok(latest_answer("DK")))
        .mount(&server)
        .await;
    Mock::given(path(FORECAST_PATH)).and(query_param("zone", "DK")).respond_with(ok(forecast_answer("DK"))).mount(&server).await;

    let resolution = probe(&server, config(None, true)).await;

    assert!(serving(&resolution, "electricity-maps"), "{:?}", resolution.candidates());
    assert!(serving(&resolution, "electricity-maps-forecast"), "{:?}", resolution.candidates());
    let (intensity, forecast) = grid_sources(&resolution);
    // AC/PROV-56
    assert_eq!(intensity, SourceDescription::Intensity { location: Some(zone("DK")), fidelity: Fidelity::Measured, unit: IntensityUnit::GramsCo2eq });
    assert_eq!(forecast.location(), Some(&zone("DK")));
}

/// AC/PROV-8
#[tokio::test]
async fn a_key_without_forecast_access_gets_the_projection() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ok(LATEST)).await;
    serve_by_coordinates(&server, FORECAST_PATH, ResponseTemplate::new(403)).await;

    let resolution = probe(&server, config(None, true)).await;

    assert!(serving(&resolution, "electricity-maps"));
    assert!(declined(&resolution, "electricity-maps-forecast").contains("403"));
    assert!(serving(&resolution, "projection"));
    let (_, forecast) = grid_sources(&resolution);
    assert_eq!(forecast.location(), Some(&zone("DK-DK2")));
}

/// AC/PROV-10
#[tokio::test]
async fn a_country_without_its_own_zone_falls_to_the_country_average() {
    let server = MockServer::start().await;
    Mock::given(path(LATEST_PATH)).and(query_param("zone", "CL")).respond_with(ResponseTemplate::new(404)).mount(&server).await;

    let resolution = probe(&server, config(Some(country("CL")), true)).await;

    assert!(declined(&resolution, "electricity-maps").contains("404"));
    let (intensity, _) = grid_sources(&resolution);
    assert_eq!(location_of(&intensity), Some(&country("CL")));
    assert_eq!(requests_to(&server, LATEST_PATH).await, 1);
}

/// AC/PROV-10 AC/PROV-17 AC/PROV-53
#[tokio::test]
async fn a_forecast_for_another_zone_is_declined() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ok(LATEST)).await;
    serve_by_coordinates(&server, FORECAST_PATH, ok(forecast_answer("DK-DK1"))).await;

    let resolution = probe(&server, config(None, true)).await;

    let reason = declined(&resolution, "electricity-maps-forecast");
    assert!(reason.contains("DK-DK1") && reason.contains("DK-DK2"), "{reason:?}");
    assert!(serving(&resolution, "projection"));
    let (_, forecast) = grid_sources(&resolution);
    assert_eq!(forecast.location(), Some(&zone("DK-DK2")));
}

/// AC/PROV-10
#[tokio::test]
async fn a_lowercase_country_reaches_electricity_maps_uppercased() {
    let server = MockServer::start().await;
    Mock::given(path(LATEST_PATH)).and(query_param("zone", "DK")).respond_with(ok(latest_answer("DK"))).mount(&server).await;

    let resolution = probe(&server, config(Some(country("dk")), true)).await;

    assert!(serving(&resolution, "electricity-maps"), "{:?}", resolution.candidates());
    let (intensity, _) = grid_sources(&resolution);
    assert_eq!(location_of(&intensity), Some(&zone("DK")));
}

/// AC/PROV-13 AC/PROV-24
#[tokio::test]
async fn the_forecast_is_served_from_its_cache() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ok(LATEST)).await;
    serve_by_coordinates(&server, FORECAST_PATH, ok(forecast_answer("DK-DK2"))).await;

    let resolution = probe(&server, config(None, true)).await;
    let (_, forecaster) = resolution.resolve();

    for _ in 0..2 {
        let report = forecast(&forecaster).await.expect("a forecast resolved");
        assert_eq!(report.location, Some(zone("DK-DK2")));
        assert_eq!(report.curve.first().map(|sample| sample.value()), Some(301.0), "the fixture's curve");
    }
    assert_eq!(requests_to(&server, FORECAST_PATH).await, 1, "only the confirming fetch");
}

/// AC/PROV-8 AC/PROV-18
#[tokio::test]
async fn the_projection_holds_the_country_figure() {
    let server = MockServer::start().await;

    let resolution = probe(&server, config(Some(country("DK")), false)).await;
    let (_, forecaster) = resolution.resolve();
    assert_eq!(forecaster.fidelity(), Fidelity::Modelled);

    let report = forecast(&forecaster).await.expect("the projection resolves");
    let expected = country_intensity(CountryCode::new("DK").unwrap()).unwrap();
    assert!(report.curve.iter().all(|sample| sample.value() == expected));
}

#[test]
fn a_stated_data_centre_is_refused_before_probing() {
    let location = GridLocation::DataCenter { cloud_provider: "aws".into(), region: "eu-north-1".into() };
    let refused = ProviderRegistry::new(config(Some(location), true)).err();
    assert_eq!(refused, Some(ProbeConfigError::DataCenterUnsupported));
}

/// Electricity Maps' provider, from probing the fixture's zone, and its source.
async fn live_intensity(server: &MockServer) -> (Box<dyn carbontracker::Provider>, carbontracker::SourceId) {
    serve_ipinfo(server).await;
    serve_by_coordinates(server, LATEST_PATH, ok(LATEST)).await;
    let mut resolution = probe(server, config(None, true)).await;
    let provider = resolution.providers.remove(&ELECTRICITY_MAPS).expect("electricity maps serves");
    (provider, carbontracker::SourceId::new(ELECTRICITY_MAPS, 0))
}

/// Two reads of `provider`, off the async runtime, as the engine makes them.
async fn read_twice(
    mut provider: Box<dyn carbontracker::Provider>,
) -> [Result<carbontracker::ProviderResponse, carbontracker::ProviderError>; 2] {
    tokio::task::spawn_blocking(move || [provider.read(), provider.read()]).await.unwrap()
}

/// AC/PROV-13 AC/PROV-44 AC/ENG-54 AC/ENG-58 AC/MEAS-37
#[tokio::test]
async fn the_live_intensity_reports_each_measurement_once() {
    use carbontracker::Reading;
    let server = MockServer::start().await;
    Mock::given(path(LATEST_PATH)).and(query_param("zone", "DK-DK2")).respond_with(ok(LATEST)).mount(&server).await;
    let (provider, source) = live_intensity(&server).await;

    let [first, second] = read_twice(provider).await;
    let measured: chrono::DateTime<Utc> = "2026-10-24T12:00:00Z".parse().unwrap();
    let first = first.unwrap();
    assert!(
        matches!(first.get(source), Some(Reading::Samples(samples)) if *samples[0].observed_at() == measured),
        "the probe's fetch answers the first read, stamped when it was measured"
    );
    assert_eq!(second.unwrap().get(source), Some(&Reading::Unchanged), "the same measurement is nothing new");
    assert_eq!(requests_to(&server, LATEST_PATH).await, 2, "the probe's, and one read");
}

/// AC/PROV-45 AC/ENG-59 AC/ENG-60 AC/ENG-61
#[tokio::test]
async fn a_refusal_says_what_a_user_would_do_about_it() {
    for (status, refused) in [
        (401, carbontracker::ProviderError::Denied(String::new())),
        (429, carbontracker::ProviderError::RateLimited(String::new())),
        (503, carbontracker::ProviderError::Unavailable(String::new())),
    ] {
        let server = MockServer::start().await;
        Mock::given(path(LATEST_PATH))
            .and(query_param("zone", "DK-DK2"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let (provider, _) = live_intensity(&server).await;

        let [_, second] = read_twice(provider).await;
        let error = second.expect_err("refused");
        assert_eq!(std::mem::discriminant(&error), std::mem::discriminant(&refused), "{status}: {error}");
    }
}

/// AC/PROV-20
#[tokio::test]
async fn the_forecaster_names_the_candidate_behind_it() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ok(LATEST)).await;
    serve_by_coordinates(&server, FORECAST_PATH, ok(forecast_answer("DK-DK2"))).await;
    let mut pinned = config(None, false);
    pinned.pinned.intensity = Some(GramsPerKwh::new(100.0).unwrap());

    for (config, candidate) in
        [(config(None, true), "electricity-maps-forecast"), (config(None, false), "projection"), (pinned, "static")]
    {
        let (_, forecaster) = grid_sources(&probe(&server, config).await);
        assert_eq!(forecaster.served_by(), candidate);
    }
}

/// AC/PROV-31 AC/PROV-45
#[tokio::test]
async fn the_live_intensity_is_held_and_read_at_most_once_a_minute() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ok(LATEST)).await;
    let resolution = probe(&server, config(None, true)).await;

    let (intensity, _) = grid_sources(&resolution);
    assert!(matches!(intensity, SourceDescription::Intensity { fidelity: Fidelity::Measured, .. }), "one zone, measured");
    assert_eq!(resolution.providers[&ELECTRICITY_MAPS].cooldown(), Cooldown::After(Duration::from_secs(60)));
}

/// AC/ENG-38
#[tokio::test]
async fn a_service_that_never_answers_a_read_is_given_up_on_its_own_timeout() {
    let server = MockServer::start().await;
    Mock::given(path(LATEST_PATH))
        .and(query_param("zone", "DK-DK2"))
        .respond_with(ok(LATEST).set_delay(Duration::from_secs(60)))
        .mount(&server)
        .await;
    let (provider, _) = live_intensity(&server).await;

    let started = Instant::now();
    let [_, hung] = read_twice(provider).await;
    assert!(matches!(hung, Err(carbontracker::ProviderError::Unavailable(_))), "{hung:?}");
    assert!(started.elapsed() < Duration::from_secs(10), "a few seconds: {:?}", started.elapsed());
}

/// Set in the copy of this test binary that probes, so the original can
/// watch what it writes.
const PROBING_CHILD: &str = "CARBONTRACKER_PROBING_CHILD";
const BEGIN: &str = "<<probing>>";
const END: &str = "<<probed>>";

/// AC/PROV-11
#[tokio::test]
async fn the_registry_never_prints() {
    use std::io::Write;

    if std::env::var_os(PROBING_CHILD).is_some() {
        // Every chain unpinned, against a fake ipinfo and Electricity Maps.
        let server = MockServer::start().await;
        serve_ipinfo(&server).await;
        serve_by_coordinates(&server, LATEST_PATH, ok(LATEST)).await;
        serve_by_coordinates(&server, FORECAST_PATH, ok(forecast_answer("DK-DK2"))).await;
        let mut config = config(None, true);
        config.pinned = Pinned::default();
        let registry = ProviderRegistry::new(config).unwrap().with_endpoints(endpoints(&server));

        let mark = |text: &str| {
            for mut stream in [Box::new(std::io::stdout()) as Box<dyn Write>, Box::new(std::io::stderr())] {
                writeln!(stream, "{text}").unwrap();
                stream.flush().unwrap();
            }
        };
        mark(BEGIN);
        let mut steps = 0;
        let resolution = registry.probe_with(|_| steps += 1).await;
        let _ = resolution.resolve();
        mark(END);
        assert!(steps > 0, "progress went to the callback");
        return;
    }

    let name = format!("{}::the_registry_never_prints", module_path!().split_once("::").unwrap().1);
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
        .env(PROBING_CHILD, "1")
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    for (stream, written) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        let written = String::from_utf8_lossy(written);
        let between = written.split_once(BEGIN).and_then(|(_, rest)| rest.split_once(END)).map(|(between, _)| between);
        assert_eq!(between, Some("\n"), "{stream} while probing: {written}");
    }
}

// The open sources in the chains, between Electricity Maps and the country table.

/// Energinet answering for `area`, `DK1` or `DK2`: its latest figure, 90, and
/// its forecast, unless `forecast` is another answer.
async fn serve_energinet(server: &MockServer, area: &str, forecast: Option<ResponseTemplate>) {
    super::energinet::serve(server, super::energinet::CO2EMIS_PATH, area, ok(super::energinet::latest_answer(area).to_string()))
        .await;
    let forecast = forecast.unwrap_or_else(|| ok(super::energinet::forecast_answer(area).to_string()));
    super::energinet::serve(server, super::energinet::CO2EMISPROG_PATH, area, forecast).await;
}

/// Energy-Charts answering for `country`, in its own lowercase code.
async fn serve_energy_charts(server: &MockServer, country: &str) {
    let answer = super::energy_charts::answer_with_current(super::energy_charts::LAST_MEASURED);
    super::energy_charts::serve(server, country, ok(answer)).await;
}

/// AC/OPEN-1 AC/OPEN-18 AC/OPEN-24 AC/OPEN-25 AC/OPEN-26 AC/OPEN-27 AC/OPEN-28 AC/OPEN-29 AC/OPEN-34
#[tokio::test]
async fn with_no_key_energinet_bills_and_forecasts_the_estimated_danish_grid() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_energinet(&server, "DK2", None).await;
    serve_energy_charts(&server, "dk").await;

    let mut resolution = probe(&server, config(None, false)).await;

    assert_eq!(declined(&resolution, "electricity-maps"), "no Electricity Maps key");
    assert!(serving(&resolution, ENERGINET));
    for later in [NESO, ENERGY_CHARTS, "country-average", "global-average"] {
        assert_eq!(verdict(&resolution, later), Verdict::Covered, "{later}");
    }
    assert_eq!(requests_to(&server, super::energy_charts::CO2EQ_PATH).await, 0, "the operator comes before the aggregator");

    let (intensity, forecast) = grid_sources(&resolution);
    // AC/PROV-56: Energinet counts CO2 alone.
    assert_eq!(intensity, SourceDescription::Intensity { location: Some(zone("DK-DK2")), fidelity: Fidelity::Measured, unit: IntensityUnit::GramsCo2 });
    assert_eq!(
        (forecast.location(), forecast.fidelity(), forecast.served_by()),
        (Some(&zone("DK-DK2")), Fidelity::Measured, "energinet-forecast")
    );
    assert!(serving(&resolution, "energinet-forecast"));
    assert_eq!(verdict(&resolution, "projection"), Verdict::Covered);

    // The publisher's figure, unconverted.
    let mut energinet = resolution.providers.remove(&ENERGINET_ID).expect("energinet serves");
    let read = energinet.read().unwrap();
    assert!(
        matches!(read.get(SourceId::new(ENERGINET_ID, 0)), Some(Reading::Samples(samples)) if samples[0].value() == 90.0),
        "{read:?}"
    );
}

/// AC/OPEN-25
#[tokio::test]
async fn a_key_keeps_electricity_maps_first_and_no_open_source_is_asked() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ok(LATEST)).await;
    serve_by_coordinates(&server, FORECAST_PATH, ok(forecast_answer("DK-DK2"))).await;
    serve_energinet(&server, "DK2", None).await;

    let resolution = probe(&server, config(None, true)).await;

    assert!(serving(&resolution, "electricity-maps"));
    assert!(serving(&resolution, "electricity-maps-forecast"));
    for open in [ENERGINET, NESO, ENERGY_CHARTS] {
        assert_eq!(verdict(&resolution, open), Verdict::Covered, "{open}");
    }
    let asked = server.received_requests().await.unwrap();
    assert!(asked.iter().all(|request| request.url.path() == "/json" || request.url.path().starts_with("/v3/")), "{asked:?}");
}

/// AC/OPEN-32
#[tokio::test]
async fn a_grid_an_open_source_serves_is_never_asked_of_electricity_maps_again() {
    let server = MockServer::start().await;
    serve_ipinfo(&server).await;
    serve_by_coordinates(&server, LATEST_PATH, ResponseTemplate::new(401)).await;
    serve_by_coordinates(&server, FORECAST_PATH, ok(forecast_answer("DK-DK2"))).await;
    serve_energinet(&server, "DK2", None).await;

    let resolution = probe(&server, config(None, true)).await;

    assert!(serving(&resolution, ENERGINET));
    assert_eq!(verdict(&resolution, "electricity-maps-forecast"), Verdict::NotWanted);
    assert_eq!(requests_to(&server, FORECAST_PATH).await, 0);
    assert_eq!(grid_sources(&resolution).1.served_by(), "energinet-forecast");
}

/// AC/OPEN-24 AC/OPEN-27 AC/OPEN-29
#[tokio::test]
async fn great_britain_is_billed_and_forecast_from_neso() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/intensity")).respond_with(ok(super::neso::INTENSITY)).mount(&server).await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/intensity/[^/]+/fw48h$"))
        .respond_with(ok(super::neso::from_this_half_hour(super::neso::INTENSITY_FW48H)))
        .mount(&server)
        .await;

    let resolution = probe(&server, config(Some(zone("GB")), false)).await;

    assert!(serving(&resolution, NESO), "{:?}", resolution.candidates());
    assert_eq!(verdict(&resolution, ENERGY_CHARTS), Verdict::Covered);
    let (intensity, forecast) = grid_sources(&resolution);
    assert_eq!(location_of(&intensity), Some(&zone("GB")));
    assert_eq!((forecast.location(), forecast.served_by()), (Some(&zone("GB")), "neso-forecast"));
}

/// ipinfo's answer for a host in Great Britain: `postal` is the outward
/// code alone, as ipinfo gives it there.
const IPINFO_GB: &str = include_str!("fixtures/ipinfo_gb.json");

/// AC/OPEN-39 AC/OPEN-40 AC/OPEN-41 AC/OPEN-27
#[tokio::test]
async fn an_estimated_british_host_is_billed_and_forecast_from_its_postcodes_region() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/json")).respond_with(ok(IPINFO_GB)).mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/regional/postcode/RG10"))
        .respond_with(ok(super::neso::REGIONAL_POSTCODE))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET")).and(path("/regional/regionid/12")).respond_with(ok(super::neso::REGIONAL)).mount(&server).await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/regional/intensity/[^/]+/fw48h/regionid/12$"))
        .respond_with(ok(super::neso::from_this_half_hour(super::neso::REGIONAL_FW48H)))
        .mount(&server)
        .await;

    let resolution = probe(&server, config(None, false)).await;

    assert!(serving(&resolution, NESO), "{:?}", resolution.candidates());
    let (intensity, forecast) = grid_sources(&resolution);
    assert_eq!(location_of(&intensity), Some(&zone("GB-NESO-12")));
    assert_eq!((forecast.location(), forecast.served_by()), (Some(&zone("GB-NESO-12")), "neso-forecast"));
    server.verify().await;
}

/// AC/OPEN-12 AC/OPEN-24
#[tokio::test]
async fn an_estimated_host_with_a_belfast_postcode_is_not_billed_from_neso() {
    let server = MockServer::start().await;
    let mut belfast: serde_json::Value = serde_json::from_str(IPINFO_GB).unwrap();
    belfast["postal"] = "BT7".into();
    belfast.as_object_mut().unwrap().remove("loc");
    Mock::given(method("GET")).and(path("/json")).respond_with(ok(belfast.to_string())).mount(&server).await;

    let resolution = probe(&server, config(None, false)).await;

    assert!(declined(&resolution, NESO).contains("Northern Ireland"), "{:?}", resolution.candidates());
    let asked = server.received_requests().await.unwrap();
    assert!(
        asked.iter().all(|request| !request.url.path().starts_with("/regional") && request.url.path() != "/intensity"),
        "nothing asked of NESO: {asked:?}"
    );
}

/// AC/OPEN-24 AC/OPEN-27 AC/OPEN-29
#[tokio::test]
async fn a_country_only_energy_charts_publishes_is_billed_and_forecast_from_it() {
    let server = MockServer::start().await;
    serve_energy_charts(&server, "de").await;

    let resolution = probe(&server, config(Some(zone("DE")), false)).await;

    assert!(serving(&resolution, ENERGY_CHARTS), "{:?}", resolution.candidates());
    assert_eq!(verdict(&resolution, "country-average"), Verdict::Covered);
    let (intensity, forecast) = grid_sources(&resolution);
    // AC/PROV-56
    assert_eq!(intensity, SourceDescription::Intensity { location: Some(country("DE")), fidelity: Fidelity::Measured, unit: IntensityUnit::GramsCo2eq });
    assert_eq!(
        (forecast.location(), forecast.fidelity(), forecast.served_by()),
        (Some(&country("DE")), Fidelity::Measured, "energy-charts-forecast")
    );
}

/// AC/OPEN-24 AC/OPEN-11
#[tokio::test]
async fn an_open_source_that_fails_falls_to_the_next() {
    let server = MockServer::start().await;
    super::energinet::serve(&server, super::energinet::CO2EMIS_PATH, "DK1", ResponseTemplate::new(500)).await;
    serve_energy_charts(&server, "dk").await;

    let resolution = probe(&server, config(Some(zone("DK-DK1")), false)).await;

    assert!(declined(&resolution, ENERGINET).contains("500"));
    assert!(serving(&resolution, ENERGY_CHARTS), "{:?}", resolution.candidates());
    let (intensity, forecast) = grid_sources(&resolution);
    assert_eq!(location_of(&intensity), Some(&country("DK")), "Energy-Charts publishes Denmark as one country");
    assert_eq!(forecast.served_by(), "energy-charts-forecast");
}

/// AC/OPEN-27 AC/OPEN-33
#[tokio::test]
async fn a_failed_open_forecast_holds_the_billed_figure_and_asks_no_other_publisher() {
    let server = MockServer::start().await;
    serve_energinet(&server, "DK2", Some(ResponseTemplate::new(500))).await;
    serve_energy_charts(&server, "dk").await;

    let resolution = probe(&server, config(Some(zone("DK-DK2")), false)).await;

    assert!(serving(&resolution, ENERGINET));
    assert!(declined(&resolution, "energinet-forecast").contains("500"));
    assert!(serving(&resolution, "projection"));
    let (_, forecast) = grid_sources(&resolution);
    assert_eq!((forecast.location(), forecast.fidelity()), (Some(&zone("DK-DK2")), Fidelity::Modelled));
    assert_eq!(requests_to(&server, super::energy_charts::CO2EQ_PATH).await, 0);
}
