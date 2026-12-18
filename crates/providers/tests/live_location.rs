//! Estimates this host's location against the live IP geolocation service.
//! Sends this host's IP to ipinfo.io, so it is ignored by default:
//!
//!     cargo test -p carbontracker-providers --test live_location -- --ignored
//!
//! Checks the answer's shape, not where the host is. Runs nightly in
//! `.github/workflows/live.yml`, from a GitHub runner, so the IP sent is the
//! runner's. When it fails on shape,
//! re-record `src/tests/fixtures/ipinfo.json`.

use carbontracker::Watts;
use carbontracker_providers::{Location, Pinned, ProbeConfig, ProviderRegistry, Verdict};

/// AC/TST-2 AC/OPEN-40
#[tokio::test]
#[ignore = "needs network; sends this host's IP to ipinfo.io"]
async fn the_ip_lookup_answers_a_country_and_coordinates() {
    let probe = ProbeConfig {
        pinned: Pinned { power: Some(Watts::new(10.0).unwrap()), ..Pinned::default() },
        ..ProbeConfig::default()
    };
    let resolution = ProviderRegistry::new(probe).unwrap().probe().await;

    let estimated = resolution.candidates().iter().find(|o| o.name == "ip-geolocation").map(|o| o.verdict.clone());
    assert!(matches!(estimated, Some(Verdict::Located(_))), "{:?}", resolution.candidates());
    let Some(Location::Estimated(estimate)) = resolution.location() else { panic!("an estimate: {:?}", resolution.candidates()) };
    assert!(estimate.coordinates.is_some(), "ipinfo answers `loc`: {estimate}");
    // A data centre's IP has a postcode; a host without one is not a failure
    // of ours, but a runner without one means ipinfo stopped giving `postal`.
    assert!(estimate.postcode.is_some(), "ipinfo answers `postal`: {estimate}");
}
