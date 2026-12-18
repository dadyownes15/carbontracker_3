//! Resolves grid intensity against the live open sources: Energinet, NESO and
//! Energy-Charts. They take no key, but need network, so they are ignored by
//! default:
//!
//!     cargo test -p carbontracker-providers --test live_open_intensity -- --ignored --test-threads=1
//!
//! The nightly workflow (`.github/workflows/live.yml`) runs them one
//! publisher at a time, by name prefix: `energinet_`, `neso_`,
//! `energy_charts_`.
//!
//! Each probe goes through the real registry and the real parsers, so a
//! changed answer shows as the candidate declining, with the reason in the
//! failure. Each test checks shape and that the grid billed is the grid
//! forecast, never a value. One probe per test, so one fetch per endpoint, to
//! stay inside the rate limits: Energi Data Service allows one request per IP
//! per dataset per minute, and Energy-Charts refuses after a handful. A test
//! that was refused for asking too often fails saying so, so a rate limit is
//! never mistaken for a change of shape. When
//! one fails on shape, re-record `src/application/tests/fixtures/`.

use std::time::Duration;

use carbontracker::{GridLocation, SourceDescription, Watts};
use carbontracker_providers::{GridConfig, Pinned, ProbeConfig, ProviderRegistry, Resolution, Verdict};

/// Longer than Energi Data Service's one-minute window.
const ENERGINET_PAUSE: Duration = Duration::from_secs(70);

fn zone(id: &str) -> GridLocation {
    GridLocation::Zone { zone_id: id.to_owned() }
}

/// No key: the open sources are the first that can serve.
async fn probe(location: GridLocation) -> Resolution {
    let config = ProbeConfig {
        grid: GridConfig { location: Some(location), forecast_horizon: Duration::from_secs(6 * 60 * 60), ..GridConfig::default() },
        pinned: Pinned { power: Some(Watts::new(100.0).unwrap()), ..Pinned::default() },
        ..ProbeConfig::default()
    };
    ProviderRegistry::new(config).expect("a valid location").probe().await
}

fn verdict(resolution: &Resolution, name: &str) -> Option<Verdict> {
    resolution.candidates().iter().find(|outcome| outcome.name == name).map(|outcome| outcome.verdict.clone())
}

/// The intensity source's grid.
fn billed(resolution: &Resolution) -> GridLocation {
    resolution
        .sources()
        .find_map(|(_, source)| match source {
            SourceDescription::Intensity { location, .. } => location.clone(),
            SourceDescription::Power { .. } => None,
        })
        .expect("the grid source resolved, with its grid")
}

/// Fails first, and says so, if `name` or its forecast was refused for asking
/// too often: that is the publisher's limit, not a change of shape.
fn assert_not_rate_limited(resolution: &Resolution, name: &str) {
    for candidate in [name.to_owned(), format!("{name}-forecast")] {
        if let Some(Verdict::Declined(reason)) = verdict(resolution, &candidate) {
            assert!(
                !reason.contains("too often"),
                "RATE LIMITED, not a change of shape: {candidate} declined: {reason}"
            );
        }
    }
}

/// `name` serves the intensity for `expected`, and `name-forecast` forecasts
/// the same grid.
fn assert_billed_and_forecast(resolution: &Resolution, name: &str, expected: &GridLocation) {
    assert_not_rate_limited(resolution, name);
    let candidates = resolution.candidates();
    assert!(matches!(verdict(resolution, name), Some(Verdict::Serving(_))), "{name} should serve: {candidates:?}");
    assert_eq!(&billed(resolution), expected, "{candidates:?}");
    let forecast = format!("{name}-forecast");
    match verdict(resolution, &forecast) {
        Some(Verdict::Forecasting { location, horizon, .. }) => {
            assert_eq!(location.as_ref(), Some(expected), "the forecast is for the grid billed");
            assert!(!horizon.is_zero(), "{forecast} reaches ahead");
        }
        other => panic!("{forecast} should forecast: {other:?} in {candidates:?}"),
    }
}

/// Both bidding zones, more than a minute apart: Energi Data Service allows
/// one request per IP per dataset per minute, and each probe asks `CO2Emis`
/// and `CO2EmisProg` once.
/// AC/TST-2 AC/OPEN-8
#[tokio::test]
#[ignore = "needs network"]
async fn energinet_bills_and_forecasts_dk1_and_dk2() {
    let resolution = probe(zone("DK-DK1")).await;
    assert_billed_and_forecast(&resolution, "energinet", &zone("DK-DK1"));
    tokio::time::sleep(ENERGINET_PAUSE).await;
    let resolution = probe(zone("DK-DK2")).await;
    assert_billed_and_forecast(&resolution, "energinet", &zone("DK-DK2"));
}

/// AC/TST-2 AC/OPEN-15
#[tokio::test]
#[ignore = "needs network"]
async fn neso_bills_and_forecasts_gb_national() {
    let resolution = probe(zone("GB")).await;
    assert_billed_and_forecast(&resolution, "neso", &zone("GB"));
}

/// AC/TST-2 AC/OPEN-38
#[tokio::test]
#[ignore = "needs network"]
async fn neso_bills_and_forecasts_a_region() {
    let resolution = probe(zone("GB-NESO-13")).await;
    assert_billed_and_forecast(&resolution, "neso", &zone("GB-NESO-13"));
}

/// The postcode lookup, asked directly: a host's own estimate cannot be
/// chosen here, so this checks the answer's shape where the registry reads
/// it (`data[0].regionid`, 1 to 17), and that NESO still has no region for a
/// Belfast postcode, which is why `neso` declines `BT` before asking.
/// AC/TST-2 AC/OPEN-41 AC/OPEN-12
#[tokio::test]
#[ignore = "needs network"]
async fn neso_answers_a_region_for_an_outward_postcode_and_none_for_belfast() {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
    let ask = |outward: &'static str| {
        let client = client.clone();
        async move {
            let response = client
                .get(format!("https://api.carbonintensity.org.uk/regional/postcode/{outward}"))
                .send()
                .await
                .expect("NESO answers");
            let status = response.status();
            (status, response.text().await.unwrap_or_default())
        }
    };

    let (status, body) = ask("RG10").await;
    assert!(status.is_success(), "{status}: {body}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("JSON");
    let region = answer["data"][0]["regionid"].as_u64();
    assert!(region.is_some_and(|id| (1..=17).contains(&id)), "a region id 1 to 17 at data[0].regionid: {body}");
    assert!(answer["data"][0]["data"][0]["intensity"]["forecast"].is_number(), "{body}");

    let (status, body) = ask("BT1").await;
    let region = serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|answer| answer["data"][0]["regionid"].as_u64());
    assert!(!status.is_success() || region.is_none(), "NESO now has a region for Belfast ({status}): revisit AC/OPEN-12: {body}");
}

/// AC/TST-2 AC/OPEN-9
#[tokio::test]
#[ignore = "needs network"]
async fn energy_charts_bills_and_forecasts_a_country() {
    let resolution = probe(zone("DE")).await;
    // Energy-Charts publishes countries, so the grid is described as one (AC/OPEN-11).
    assert_billed_and_forecast(&resolution, "energy-charts", &GridLocation::Country { country_code: "DE".to_owned() });
}
