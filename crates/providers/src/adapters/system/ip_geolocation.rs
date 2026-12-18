//! IP geolocation: estimates where the host is from its public IP, through
//! ipinfo.io (no token needed at low volume).

use crate::domain::location::{Coordinates, CountryCode, Estimate};

pub(crate) const IP_GEOLOCATION: &str = "ip-geolocation";

pub(crate) const IP_GEOLOCATION_URL: &str = "https://ipinfo.io/json";

/// One request, no retry; the client's timeout bounds it. Any failure is no
/// estimate, and its reason.
pub(crate) async fn estimate_by_ip(client: &reqwest::Client, url: &str) -> Result<Estimate, String> {
    let failed = |error: reqwest::Error| crate::adapters::http::failure("ipinfo.io", &error);
    let response = client.get(url).send().await.map_err(failed)?.error_for_status().map_err(failed)?;
    let body = response.text().await.map_err(failed)?;
    parse_ipinfo(&body).ok_or_else(|| "ipinfo.io gave no country".to_owned())
}

/// `{"country": "DK", "loc": "55.6759,12.5655", "postal": "1050", …}`. An
/// answer without a valid country is no answer; bad or missing coordinates
/// are dropped, and so is a postcode that is not a non-blank string.
pub(crate) fn parse_ipinfo(body: &str) -> Option<Estimate> {
    let answer = serde_json::from_str::<serde_json::Value>(body).ok()?;
    let country = CountryCode::new(answer.get("country")?.as_str()?)?;
    let coordinates = answer.get("loc").and_then(|loc| loc.as_str()).and_then(|loc| {
        let (latitude, longitude) = loc.split_once(',')?;
        Coordinates::new(latitude.trim().parse().ok()?, longitude.trim().parse().ok()?)
    });
    // AC/OPEN-40
    let postcode = answer
        .get("postal")
        .and_then(|postal| postal.as_str())
        .map(str::trim)
        .filter(|postal| !postal.is_empty())
        .map(str::to_owned);
    Some(Estimate { country, coordinates, postcode, by: IP_GEOLOCATION })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_gives_country_and_coordinates() {
        let estimate = parse_ipinfo(r#"{"ip":"192.0.2.1","country":"DK","loc":"55.6759,12.5655"}"#).unwrap();
        assert_eq!(estimate.country.as_str(), "DK");
        assert_eq!(estimate.coordinates, Coordinates::new(55.6759, 12.5655));
        assert_eq!(estimate.by, IP_GEOLOCATION);
    }

    /// AC/OPEN-40
    #[test]
    fn an_answer_gives_its_postcode_as_given() {
        let estimate = parse_ipinfo(r#"{"country":"GB","loc":"51.46,-0.87","postal":"RG10"}"#).unwrap();
        assert_eq!(estimate.postcode.as_deref(), Some("RG10"));
        let estimate = parse_ipinfo(r#"{"country":"GB","postal":" SW1A 1AA "}"#).unwrap();
        assert_eq!(estimate.postcode.as_deref(), Some("SW1A 1AA"));
    }

    /// AC/OPEN-40
    #[test]
    fn a_missing_blank_or_non_string_postcode_is_none_and_keeps_the_rest() {
        for body in [
            r#"{"country":"GB","loc":"51.46,-0.87"}"#,
            r#"{"country":"GB","loc":"51.46,-0.87","postal":""}"#,
            r#"{"country":"GB","loc":"51.46,-0.87","postal":"   "}"#,
            r#"{"country":"GB","loc":"51.46,-0.87","postal":null}"#,
            r#"{"country":"GB","loc":"51.46,-0.87","postal":1050}"#,
        ] {
            let estimate = parse_ipinfo(body).unwrap();
            assert_eq!(estimate.postcode, None, "{body}");
            assert_eq!(estimate.coordinates, Coordinates::new(51.46, -0.87), "{body}");
        }
    }

    #[test]
    fn a_lowercase_country_is_uppercased() {
        let estimate = parse_ipinfo(r#"{"country":"dk"}"#).unwrap();
        assert_eq!(estimate.country.as_str(), "DK");
    }

    #[test]
    fn missing_or_bad_coordinates_keep_the_country() {
        for body in [r#"{"country":"DK"}"#, r#"{"country":"DK","loc":"north"}"#, r#"{"country":"DK","loc":"95,12"}"#] {
            let estimate = parse_ipinfo(body).unwrap();
            assert_eq!(estimate.coordinates, None, "{body}");
        }
    }

    #[test]
    fn an_answer_without_a_valid_country_is_no_answer() {
        for body in [r#"{"ip":"127.0.0.1","bogon":true}"#, r#"{"country":"DNK"}"#, r#"{"country":7}"#, "not json"] {
            assert_eq!(parse_ipinfo(body), None, "{body}");
        }
    }
}
