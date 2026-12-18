//! NESO's Carbon Intensity API: live intensity and its forecast for Great
//! Britain, nationally or for one of NESO's regions.
//!
//! National figures are read from the latest half-hour with an `actual`;
//! a region has only a `forecast`, so it is read from the current
//! half-hour's. The API takes no key and is sent nothing but the grid asked
//! for, or, for an estimated location, the outward part of its postcode.

// Not yet placed in the chains.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};

use crate::adapters::intensity::electricity_maps::{cut_to_horizon, ForecastProbe};
use crate::application::forecaster::Fetch;
use crate::domain::location::{Coordinates, Estimate, Location};
use crate::ports::{Outcome, Probed};
use carbontracker::{Cooldown, Provider, ProviderError, ProviderId, ProviderResponse, Reading, Sample, SourceId};
use carbontracker::{Fidelity, GridLocation, IntensityUnit, SourceDescription, Timestamp};

pub(crate) const NESO_URL: &str = "https://api.carbonintensity.org.uk";
/// The candidate's name. NESO's factors count the CO2 emitted at generation,
/// not lifecycle emissions.
pub(crate) const NESO: &str = "neso";
/// NESO's figures count CO2 alone.
pub(crate) const UNIT: IntensityUnit = IntensityUnit::GramsCo2;
/// NESO publishes every half-hour.
const NESO_COOLDOWN: Duration = Duration::from_secs(5 * 60);
/// How long a request made from a read may wait on the service.
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// The forecast endpoints reach 48 hours.
const FORECAST_REACH: Duration = Duration::from_secs(48 * 60 * 60);
/// NESO's region ids: 1 to 14 the distribution regions, 15 to 17 England,
/// Scotland and Wales.
const REGION_IDS: std::ops::RangeInclusive<u8> = 1..=17;
/// The form NESO takes and gives times in: `2026-11-20T00:30Z`.
const TIME_FORMAT: &str = "%Y-%m-%dT%H:%MZ";

/// Which of NESO's grids is read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Target {
    National,
    Region(u8),
}

impl Target {
    /// The zone the readout is described as.
    fn zone(self) -> String {
        match self {
            Self::National => "GB".to_owned(),
            Self::Region(id) => format!("GB-NESO-{id}"),
        }
    }

    fn latest_path(self) -> String {
        match self {
            Self::National => "/intensity".to_owned(),
            Self::Region(id) => format!("/regional/regionid/{id}"),
        }
    }

    fn forecast_path(self, from: DateTime<Utc>) -> String {
        let from = from.format(TIME_FORMAT);
        match self {
            Self::National => format!("/intensity/{from}/fw48h"),
            Self::Region(id) => format!("/regional/intensity/{from}/fw48h/regionid/{id}"),
        }
    }
}

/// What a location asks of NESO, decided without a request: a grid known
/// already, or the region of an outward postcode, which NESO is asked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Want {
    Known(Target),
    /// An outward postcode in Great Britain, uppercased: `RG10`.
    Postcode(String),
}

/// What `location` asks of NESO, or why NESO cannot read it. Nothing is
/// sent for a location NESO declines.
pub(crate) fn want(location: Option<&Location>) -> Result<Want, String> {
    let Some(location) = location else {
        return Err("no location, and NESO publishes only Great Britain's grid".to_owned());
    };
    match location {
        Location::Stated(GridLocation::Zone { zone_id }) => stated_zone(zone_id, location).map(Want::Known),
        Location::Stated(GridLocation::Country { country_code }) if country_code.trim().eq_ignore_ascii_case("GB") => {
            Ok(Want::Known(Target::National))
        }
        Location::Stated(GridLocation::Coordinates { latitude, longitude }) => {
            match Coordinates::new(*latitude, *longitude).map(place) {
                Some(Place::Britain) => Ok(Want::Known(Target::National)),
                Some(Place::NorthernIreland) => Err(in_northern_ireland(location)),
                _ => Err(outside_great_britain(location)),
            }
        }
        Location::Stated(_) => Err(outside_great_britain(location)),
        Location::Estimated(estimate) => estimated(estimate, location),
    }
}

/// A stated zone: `GB`, or a region `GB-NESO-<id>` (AC/OPEN-8, AC/OPEN-37).
fn stated_zone(zone_id: &str, location: &Location) -> Result<Target, String> {
    let zone = zone_id.trim().to_ascii_uppercase();
    if zone == "GB" {
        return Ok(Target::National);
    }
    if zone == "GB-NIR" {
        return Err(in_northern_ireland(location));
    }
    let Some(id) = zone.strip_prefix("GB-NESO-") else {
        return Err(outside_great_britain(location));
    };
    id.parse()
        .ok()
        .filter(|id| REGION_IDS.contains(id))
        .map(Target::Region)
        .ok_or_else(|| format!("{} is not a NESO region: region ids are 1 to 17", zone_id.trim()))
}

/// An estimated location in Great Britain asks for its postcode's region,
/// and with no usable postcode reads national (AC/OPEN-39, AC/OPEN-41).
/// Coordinates or a postcode in Northern Ireland decline it (AC/OPEN-12).
fn estimated(estimate: &Estimate, location: &Location) -> Result<Want, String> {
    if estimate.country.as_str() != "GB" {
        return Err(outside_great_britain(location));
    }
    if estimate.coordinates.map(place) == Some(Place::NorthernIreland) {
        return Err(in_northern_ireland(location));
    }
    match estimate.postcode.as_deref().and_then(outward) {
        Some(code) if is_northern_irish(&code) => Err(format!(
            "{location} has a Northern Ireland postcode, and Northern Ireland is not on the Great Britain grid"
        )),
        Some(code) => Ok(Want::Postcode(code)),
        None => Ok(Want::Known(Target::National)),
    }
}

fn outside_great_britain(location: &Location) -> String {
    format!("{location} is outside Great Britain, the only grid NESO publishes")
}

fn in_northern_ireland(location: &Location) -> String {
    format!("{location} is in Northern Ireland, which is not on the Great Britain grid")
}

/// The outward code of a UK postcode, uppercased: the part before the space,
/// so `"rg10 9ab"` is `RG10`. ipinfo gives this part alone. `None` unless it
/// is shaped like one, so nothing but an outward code is ever sent.
pub(crate) fn outward(postcode: &str) -> Option<String> {
    let code = postcode.split_whitespace().next()?.to_ascii_uppercase();
    is_outward_code(&code).then_some(code)
}

/// An area of one or two letters, then a district: a digit and at most one
/// more letter or digit. `M1`, `RG10` and `EC1A` are; `1050` and `RG` are not.
fn is_outward_code(code: &str) -> bool {
    let area_length = code.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(code.len());
    let (area, district) = code.split_at(area_length);
    (1..=2).contains(&area.len())
        && (1..=2).contains(&district.len())
        && district.starts_with(|c: char| c.is_ascii_digit())
        && district.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Whether an outward code is in Northern Ireland, whose only area is `BT`.
fn is_northern_irish(code: &str) -> bool {
    code.starts_with("BT")
}

#[derive(Debug, PartialEq)]
enum Place {
    Britain,
    NorthernIreland,
    Elsewhere,
}

/// Where a point lies, by coarse boxes: good to a few kilometres at the
/// coasts and the Irish border.
fn place(at: Coordinates) -> Place {
    let (latitude, longitude) = (at.latitude(), at.longitude());
    let ireland = longitude < -5.4
        && (51.3..=55.45).contains(&latitude)
        // The Mull of Kintyre lies west of Belfast.
        && !(longitude > -6.0 && latitude > 55.25);
    if ireland {
        return if latitude >= 54.0 && longitude > -8.2 { Place::NorthernIreland } else { Place::Elsewhere };
    }
    let britain = (49.85..=60.9).contains(&latitude)
        && (-8.7..=1.8).contains(&longitude)
        // The French coast from Calais south.
        && !(latitude < 51.05 && longitude > 1.45);
    if britain { Place::Britain } else { Place::Elsewhere }
}

/// The grid NESO is read for, and how it was chosen. Every reason the
/// candidates give starts with it, so a lookup that fell back to national is
/// said in any decline that follows: `GB (national: postcode RG10: NESO
/// answered 400 Bad Request: No postcode match can be found.)`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Choice {
    pub(crate) target: Target,
    /// How a postcode lookup chose it; `None` for a grid known without one.
    pub(crate) how: Option<String>,
}

impl Choice {
    fn known(target: Target) -> Self {
        Self { target, how: None }
    }

    fn found(id: u8, code: &str) -> Self {
        Self { target: Target::Region(id), how: Some(format!("region {id}, from postcode {code}")) }
    }

    fn national_because(code: &str, why: &str) -> Self {
        Self { target: Target::National, how: Some(format!("national: postcode {code}: {why}")) }
    }
}

impl std::fmt::Display for Choice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.how {
            Some(how) => write!(formatter, "{} ({how})", self.target.zone()),
            None => formatter.write_str(&self.target.zone()),
        }
    }
}

/// Where both candidates ask. Clones share what each postcode lookup chose,
/// so the intensity and its forecast ask NESO once and read one grid
/// (AC/OPEN-27).
#[derive(Clone)]
pub(crate) struct Api {
    pub(crate) client: reqwest::Client,
    pub(crate) base_url: String,
    /// What each outward code looked up chose, by code.
    chosen: Arc<Mutex<HashMap<String, Choice>>>,
    lookup_timeout: Duration,
}

impl Api {
    pub(crate) fn new(client: &reqwest::Client, base_url: &str) -> Self {
        Self { client: client.clone(), base_url: base_url.to_owned(), chosen: Arc::default(), lookup_timeout: FETCH_TIMEOUT }
    }

    /// A shorter wait on the postcode lookup, for tests of a lookup that
    /// does not answer.
    #[cfg(test)]
    pub(crate) fn with_lookup_timeout(mut self, timeout: Duration) -> Self {
        self.lookup_timeout = timeout;
        self
    }

    /// The grid `want` reads. A postcode's region is asked of NESO once; when
    /// NESO gives none, the choice is national, saying why (AC/OPEN-41).
    pub(crate) async fn choose(&self, want: Want) -> Choice {
        let code = match want {
            Want::Known(target) => return Choice::known(target),
            Want::Postcode(code) => code,
        };
        if let Some(choice) = self.chosen.lock().unwrap().get(&code) {
            return choice.clone();
        }
        let choice = match self.region_of(&code).await {
            Ok(id) => Choice::found(id, &code),
            Err(why) => Choice::national_because(&code, &why),
        };
        self.chosen.lock().unwrap().entry(code).or_insert(choice).clone()
    }

    /// The region NESO gives an outward postcode, or why it gives none.
    /// Sends the outward code alone, never coordinates.
    async fn region_of(&self, code: &str) -> Result<u8, String> {
        let url = format!("{}/regional/postcode/{code}", self.base_url);
        let response = self.client.get(url).timeout(self.lookup_timeout).send().await.map_err(lookup_failed)?;
        let status = response.status();
        let body = response.text().await.map_err(lookup_failed)?;
        let answer: Option<serde_json::Value> = serde_json::from_str(&body).ok();
        if !status.is_success() {
            return Err(refused_lookup(status, answer.as_ref()));
        }
        region_in(&answer.ok_or("NESO's answer is not JSON")?)
    }

    async fn get(&self, path: &str) -> Result<serde_json::Value, ProviderError> {
        let response = self.client.get(format!("{}{path}", self.base_url)).send().await.map_err(unreachable)?;
        if let Some(error) = refusal(response.status()) {
            return Err(error);
        }
        let body = response.text().await.map_err(unreachable)?;
        serde_json::from_str(&body).map_err(|_| not_json())
    }

    async fn latest(&self, target: Target) -> Result<Sample, ProviderError> {
        match latest_or(target, &self.get(&target.latest_path()).await?)? {
            Latest::Found(sample) => Ok(sample),
            Latest::Ask(path) => last_actual(&self.get(&path).await?),
        }
    }
}

/// Blocking GET of `path`, for reads and the forecaster. Builds its own
/// client, so it never runs on, or outlives, an async runtime.
fn blocking_get(base_url: &str, path: &str) -> Result<serde_json::Value, ProviderError> {
    let client = reqwest::blocking::Client::builder().timeout(FETCH_TIMEOUT).build().map_err(unreachable)?;
    let response = client.get(format!("{base_url}{path}")).send().map_err(unreachable)?;
    if let Some(error) = refusal(response.status()) {
        return Err(error);
    }
    let body = response.text().map_err(unreachable)?;
    serde_json::from_str(&body).map_err(|_| not_json())
}

fn blocking_latest(base_url: &str, target: Target) -> Result<Sample, ProviderError> {
    match latest_or(target, &blocking_get(base_url, &target.latest_path())?)? {
        Latest::Found(sample) => Ok(sample),
        Latest::Ask(path) => last_actual(&blocking_get(base_url, &path)?),
    }
}

fn unreachable(error: reqwest::Error) -> ProviderError {
    ProviderError::Unavailable(crate::adapters::http::failure("NESO", &error))
}

fn not_json() -> ProviderError {
    ProviderError::Invalid("an answer that is not JSON".to_owned())
}

/// The error for a status that refuses the request, if it does.
fn refusal(status: reqwest::StatusCode) -> Option<ProviderError> {
    let error = match status.as_u16() {
        200..=299 => return None,
        429 => ProviderError::RateLimited(format!("NESO was asked too often ({status})")),
        _ => ProviderError::Unavailable(format!("NESO answered {status}")),
    };
    Some(error)
}

/// One half-hour: when it starts, and its figures.
struct Point {
    from: DateTime<Utc>,
    forecast: Option<f64>,
    actual: Option<f64>,
}

/// The half-hours of an answer, national (`{"data": [point, …]}`) or
/// regional (`{"data": [{"data": [point, …]}]}`, or `{"data": {"data": […]}}`
/// for a regional forecast). A point that doesn't parse fails the answer.
fn points(answer: &serde_json::Value) -> Option<Vec<Point>> {
    let data = answer.get("data")?;
    let list = match data {
        serde_json::Value::Object(region) => region.get("data")?,
        serde_json::Value::Array(items) => match items.first().and_then(|first| first.get("data")) {
            Some(regional) => regional,
            None => data,
        },
        _ => return None,
    };
    list.as_array()?
        .iter()
        .map(|point| {
            let from = NaiveDateTime::parse_from_str(point.get("from")?.as_str()?, TIME_FORMAT).ok()?.and_utc();
            let intensity = point.get("intensity")?;
            let figure = |name: &str| intensity.get(name).and_then(|value| value.as_f64());
            Some(Point { from, forecast: figure("forecast"), actual: figure("actual") })
        })
        .collect()
}

/// Why a lookup got no answer: no connection, or no answer in time.
fn lookup_failed(error: reqwest::Error) -> String {
    crate::adapters::http::failure("NESO", &error)
}

/// A lookup NESO refused, with the message it gave, if it gave one:
/// `NESO answered 400 Bad Request: No postcode match can be found.`
fn refused_lookup(status: reqwest::StatusCode, answer: Option<&serde_json::Value>) -> String {
    let message = answer.and_then(|answer| answer.pointer("/error/message")).and_then(|message| message.as_str());
    match message {
        Some(message) => format!("NESO answered {status}: {message}"),
        None => format!("NESO answered {status}"),
    }
}

/// The region id in a postcode answer, `{"data": [{"regionid": 12, …}]}`,
/// or why there is none NESO publishes.
fn region_in(answer: &serde_json::Value) -> Result<u8, String> {
    let id = answer
        .pointer("/data/0/regionid")
        .and_then(|id| id.as_u64())
        .ok_or("NESO's answer names no region")?;
    u8::try_from(id)
        .ok()
        .filter(|id| REGION_IDS.contains(id))
        .ok_or_else(|| format!("NESO's answer names region {id}, which is not one it publishes"))
}

fn unparsed() -> ProviderError {
    ProviderError::Invalid("an intensity that does not parse".to_owned())
}

enum Latest {
    Found(Sample),
    /// No actual in the answer: the past day's half-hours, from this path, have one.
    Ask(String),
}

/// The figure for `target` in an answer from its latest path: national,
/// the latest begun half-hour's actual; a region, its forecast.
fn latest_or(target: Target, answer: &serde_json::Value) -> Result<Latest, ProviderError> {
    let now = Utc::now();
    let begun = points(answer).ok_or_else(unparsed)?.into_iter().filter(|point| point.from <= now);
    let found = match target {
        Target::National => begun.filter_map(|point| Some(Sample::new(point.from, point.actual?))).next_back(),
        Target::Region(_) => begun.filter_map(|point| Some(Sample::new(point.from, point.forecast?))).next_back(),
    };
    match (found, target) {
        (Some(sample), _) => Ok(Latest::Found(sample)),
        (None, Target::National) => Ok(Latest::Ask(format!("/intensity/{}/pt24h", now.format(TIME_FORMAT)))),
        (None, Target::Region(_)) => Err(ProviderError::Invalid("a region's answer without a forecast".to_owned())),
    }
}

/// The latest begun half-hour with an actual.
fn last_actual(answer: &serde_json::Value) -> Result<Sample, ProviderError> {
    let now = Utc::now();
    points(answer)
        .ok_or_else(unparsed)?
        .into_iter()
        .filter(|point| point.from <= now)
        .filter_map(|point| Some(Sample::new(point.from, point.actual?)))
        .next_back()
        .ok_or_else(|| ProviderError::Invalid("no half-hour in the past day with an actual".to_owned()))
}

/// The forecast curve, each point stamped at its half-hour's start.
fn parse_forecast(answer: &serde_json::Value) -> Result<Vec<Sample>, ProviderError> {
    let curve = points(answer)
        .ok_or_else(|| ProviderError::Invalid("a forecast that does not parse".to_owned()))?
        .into_iter()
        .filter_map(|point| Some(Sample::new(point.from, point.forecast?)))
        .collect();
    Ok(curve)
}

/// Returns the outcome and the intensity from the confirming fetch.
pub(crate) async fn probe_neso(id: ProviderId, api: Api, location: Option<&Location>) -> Probed<(Outcome, f64)> {
    let choice = api.choose(want(location)?).await;
    let target = choice.target;
    let current = api.latest(target).await.map_err(|error| format!("{choice}: {error}"))?;
    let g_per_kwh = current.value();

    let sid = SourceId::new(id, 0);
    let provider = Neso {
        base_url: api.base_url,
        target,
        source: sid,
        // The confirming fetch above answers the first read.
        primed: Some(current),
        last: None,
    };
    let description = SourceDescription::Intensity {
        location: Some(GridLocation::Zone { zone_id: target.zone() }),
        fidelity: Fidelity::Measured,
        unit: UNIT,
    };
    Ok((Outcome::single(sid, description, provider), g_per_kwh))
}

/// The latest intensity of one of NESO's grids.
struct Neso {
    base_url: String,
    target: Target,
    source: SourceId,
    /// The probe's confirming fetch, answered once instead of refetching.
    primed: Option<Sample>,
    /// When the last figure reported was for.
    last: Option<Timestamp>,
}

impl Provider for Neso {
    fn read(&mut self) -> Result<ProviderResponse, ProviderError> {
        let sample = match self.primed.take() {
            Some(sample) => sample,
            None => blocking_latest(&self.base_url, self.target)?,
        };
        let mut response = ProviderResponse::new();
        // The same half-hour as last time is no new observation.
        if self.last.replace(*sample.observed_at()) == Some(*sample.observed_at()) {
            response.insert(self.source, Reading::Unchanged);
        } else {
            response.samples(self.source, vec![sample]);
        }
        Ok(response)
    }

    fn cooldown(&self) -> Cooldown {
        Cooldown::After(NESO_COOLDOWN)
    }
}

/// NESO's forecast for the grid `location` reads, as far as NESO publishes
/// it. Declines what [probe_neso] declines, or an answer with no point ahead.
pub(crate) async fn probe_neso_forecast(api: Api, location: Option<&Location>, horizon: Duration) -> Probed<ForecastProbe> {
    let choice = api.choose(want(location)?).await;
    let target = choice.target;
    let zone = target.zone();
    let horizon = horizon.min(FORECAST_REACH);
    let now = Utc::now();

    let answer = api.get(&target.forecast_path(now)).await.map_err(|error| format!("{choice}: {error}"))?;
    let curve = parse_forecast(&answer).map_err(|error| format!("{choice}: {error}"))?;
    let reach = curve
        .last()
        .and_then(|last| (*last.observed_at() - now).to_std().ok())
        .filter(|reach| !reach.is_zero())
        .ok_or_else(|| format!("the forecast for {choice} has no point ahead"))?;

    let base_url = api.base_url.clone();
    let fetch: Fetch = Arc::new(move || {
        let now = Utc::now();
        let curve = parse_forecast(&blocking_get(&base_url, &target.forecast_path(now)).ok()?).ok()?;
        Some(cut_to_horizon(&curve, now, horizon))
    });
    Ok(ForecastProbe { zone, curve: cut_to_horizon(&curve, now, horizon), horizon: horizon.min(reach), fetch })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AC/OPEN-41
    #[test]
    fn the_outward_code_is_the_part_before_the_space_uppercased() {
        for (postcode, expected) in [
            ("RG10", "RG10"),
            ("RG10 9AB", "RG10"),
            ("rg10 9ab", "RG10"),
            ("  EC1A  1BB ", "EC1A"),
            ("M1", "M1"),
            ("W1A", "W1A"),
            ("B1", "B1"),
            ("BT7 1NN", "BT7"),
        ] {
            assert_eq!(outward(postcode).as_deref(), Some(expected), "{postcode:?}");
        }
    }

    /// AC/OPEN-41: nothing but an outward code is ever sent.
    #[test]
    fn what_does_not_start_with_an_outward_code_has_none() {
        for postcode in ["", "   ", "1050", "75001", "RG", "RG100", "SW1A1AA", "R G10", "RG10/9AB", "ÅR1", "R-1"] {
            assert_eq!(outward(postcode), None, "{postcode:?}");
        }
    }

    /// AC/OPEN-41
    #[test]
    fn an_outward_code_is_an_area_of_one_or_two_letters_then_a_district() {
        for code in ["M1", "M10", "M1A", "RG1", "RG10", "EC1A"] {
            assert!(is_outward_code(code), "{code}");
        }
        for code in ["", "M", "RGB1", "1M", "M-1", "MA", "RG1AB", "EC1A2"] {
            assert!(!is_outward_code(code), "{code}");
        }
    }

    /// AC/OPEN-12
    #[test]
    fn only_area_bt_is_northern_irish() {
        for code in ["BT1", "BT7", "BT48"] {
            assert!(is_northern_irish(code), "{code}");
        }
        for code in ["B1", "B12", "BS1", "BA1", "TB1"] {
            assert!(!is_northern_irish(code), "{code}");
        }
    }

    /// AC/OPEN-41 AC/OPEN-37
    #[test]
    fn a_postcode_answer_gives_its_region_or_says_why_not() {
        let region = |body: &str| region_in(&serde_json::from_str(body).unwrap());
        assert_eq!(region(r#"{"data":[{"regionid":12,"postcode":"RG10"}]}"#), Ok(12));
        for (body, said) in [
            (r#"{"data":[{"regionid":0}]}"#, "region 0, which is not one it publishes"),
            (r#"{"data":[{"regionid":18}]}"#, "region 18, which is not one it publishes"),
            (r#"{"data":[{"regionid":300}]}"#, "region 300, which is not one it publishes"),
            (r#"{"data":[{"regionid":-1}]}"#, "names no region"),
            (r#"{"data":[{"regionid":"12"}]}"#, "names no region"),
            (r#"{"data":[{"postcode":"RG10"}]}"#, "names no region"),
            (r#"{"data":[]}"#, "names no region"),
            (r#"{"data":{}}"#, "names no region"),
        ] {
            let reason = region(body).expect_err(body);
            assert!(reason.contains(said), "{body}: {reason:?}");
        }
    }

    /// AC/OPEN-41: a refusal keeps NESO's own message.
    #[test]
    fn a_refused_lookup_says_the_status_and_neso_s_message() {
        let answer = serde_json::json!({"error": {"code": "400 Bad Request", "message": "No postcode match can be found."}});
        assert_eq!(
            refused_lookup(reqwest::StatusCode::BAD_REQUEST, Some(&answer)),
            "NESO answered 400 Bad Request: No postcode match can be found."
        );
        assert_eq!(refused_lookup(reqwest::StatusCode::BAD_GATEWAY, None), "NESO answered 502 Bad Gateway");
    }

    /// AC/OPEN-41: a choice names its grid, and how a lookup made it.
    #[test]
    fn a_choice_reads_as_its_zone_and_how_it_was_chosen() {
        assert_eq!(Choice::known(Target::National).to_string(), "GB");
        assert_eq!(Choice::known(Target::Region(13)).to_string(), "GB-NESO-13");
        assert_eq!(Choice::found(12, "RG10").to_string(), "GB-NESO-12 (region 12, from postcode RG10)");
        assert_eq!(
            Choice::national_because("RG10", "NESO answered 503 Service Unavailable").to_string(),
            "GB (national: postcode RG10: NESO answered 503 Service Unavailable)"
        );
    }

    fn at(latitude: f64, longitude: f64) -> Place {
        place(Coordinates::new(latitude, longitude).unwrap())
    }

    /// AC/OPEN-10 AC/OPEN-12
    #[test]
    fn places_near_the_edges_of_the_gb_grid_fall_on_the_right_side() {
        for (name, latitude, longitude) in [
            ("Land's End", 50.07, -5.71),
            ("Dover", 51.13, 1.31),
            ("Mull of Kintyre", 55.29, -5.80),
            ("Stranraer", 54.90, -5.02),
            ("Lerwick", 60.15, -1.15),
            ("Stornoway", 58.21, -6.39),
        ] {
            assert_eq!(at(latitude, longitude), Place::Britain, "{name}");
        }
        for (name, latitude, longitude) in [("Belfast", 54.60, -5.93), ("Derry", 55.00, -7.32), ("Enniskillen", 54.34, -7.64)] {
            assert_eq!(at(latitude, longitude), Place::NorthernIreland, "{name}");
        }
        for (name, latitude, longitude) in [("Dublin", 53.35, -6.26), ("Calais", 50.95, 1.86), ("Cork", 51.90, -8.47)] {
            assert_eq!(at(latitude, longitude), Place::Elsewhere, "{name}");
        }
    }
}
