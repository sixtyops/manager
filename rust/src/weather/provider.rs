use std::time::Duration;

use jiff::Timestamp;
use reqwest::Url;
use serde::{Deserialize, de::DeserializeOwned};
use thiserror::Error;

use crate::firmware::sources::transport::{pinned_client, public};

use super::Sample;

const ZIP_HOST: &str = "api.zippopotam.us";
const NWS_HOST: &str = "api.weather.gov";
const USER_AGENT: &str = "SixtyOps Manager (https://github.com/sixtyops/manager)";
const MAX_BODY: usize = 256 * 1024;

#[derive(Debug, Error)]
pub(super) enum Error {
    #[error("Weather endpoint is outside the allowlist.")]
    Endpoint,
    #[error("Weather service is unavailable.")]
    Unavailable,
    #[error("Weather service returned invalid data.")]
    Data,
}

fn endpoint(raw: &str, host: &str) -> Result<Url, Error> {
    let url = Url::parse(raw).map_err(|_| Error::Endpoint)?;
    if matches!(host, ZIP_HOST | NWS_HOST)
        && url.scheme() == "https"
        && url.domain() == Some(host)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
    {
        Ok(url)
    } else {
        Err(Error::Endpoint)
    }
}

async fn get<T: DeserializeOwned>(raw: &str, host: &str) -> Result<T, Error> {
    let url = endpoint(raw, host)?;
    let address = tokio::net::lookup_host((host, 443))
        .await
        .map_err(|_| Error::Unavailable)?
        .find(|address| public(address.ip()))
        .ok_or(Error::Unavailable)?;
    let client = pinned_client(host, address, true)
        .await
        .map_err(|_| Error::Unavailable)?;
    let mut response = client
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await
        .map_err(|_| Error::Unavailable)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(Error::Unavailable);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unavailable)? {
        if chunk.len() > MAX_BODY - bytes.len() {
            return Err(Error::Data);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::Data)
}

#[derive(Deserialize)]
struct Zip {
    places: Vec<Place>,
}

#[derive(Deserialize)]
struct Place {
    latitude: String,
    longitude: String,
}

impl Place {
    fn coordinates(&self) -> Result<(f64, f64), Error> {
        let latitude = self.latitude.parse::<f64>().map_err(|_| Error::Data)?;
        let longitude = self.longitude.parse::<f64>().map_err(|_| Error::Data)?;
        if (-90.0..=90.0).contains(&latitude) && (-180.0..=180.0).contains(&longitude) {
            Ok((latitude, longitude))
        } else {
            Err(Error::Data)
        }
    }
}

#[derive(Deserialize)]
struct GeoJson<T> {
    properties: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Point {
    observation_stations: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stations {
    observation_stations: Vec<String>,
}

#[derive(Deserialize)]
struct Observation {
    timestamp: String,
    temperature: Temperature,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Temperature {
    unit_code: String,
    value: Option<f64>,
}

impl Observation {
    fn sample(self) -> Result<Sample, Error> {
        let temp_c = self
            .temperature
            .value
            .filter(|value| (-100.0..=100.0).contains(value))
            .filter(|_| self.temperature.unit_code == "wmoUnit:degC")
            .ok_or(Error::Data)?;
        let sampled_at = self
            .timestamp
            .parse::<Timestamp>()
            .map_err(|_| Error::Data)?;
        Ok(Sample { temp_c, sampled_at })
    }
}

pub(super) async fn fetch(zip: &str) -> Result<Sample, Error> {
    tokio::time::timeout(Duration::from_secs(12), fetch_observation(zip))
        .await
        .map_err(|_| Error::Unavailable)?
}

async fn fetch_observation(zip: &str) -> Result<Sample, Error> {
    let location: Zip = get(&format!("https://{ZIP_HOST}/us/{zip}"), ZIP_HOST).await?;
    let (lat, lon) = location.places.first().ok_or(Error::Data)?.coordinates()?;
    let point: GeoJson<Point> = get(
        &format!("https://{NWS_HOST}/points/{lat:.4},{lon:.4}"),
        NWS_HOST,
    )
    .await?;
    let stations: Stations = get(&point.properties.observation_stations, NWS_HOST).await?;
    let station = stations.observation_stations.first().ok_or(Error::Data)?;
    let mut url = endpoint(station, NWS_HOST)?;
    url.path_segments_mut()
        .map_err(|()| Error::Endpoint)?
        .pop_if_empty()
        .extend(["observations", "latest"]);
    let observation: GeoJson<Observation> = get(url.as_str(), NWS_HOST).await?;
    observation.properties.sample()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_urls_outside_exact_https_allowlist() {
        for url in [
            "http://api.weather.gov/points",
            "https://api.weather.gov:444/points",
            "https://api.weather.gov.example.org/points",
            "https://api.weather.gov@127.0.0.1/points",
            "https://user@api.weather.gov/points",
            "https://[::1]/",
            "https://api.zippopotam.us/",
        ] {
            assert!(matches!(endpoint(url, NWS_HOST), Err(Error::Endpoint)));
        }
        assert!(endpoint("https://api.weather.gov/stations/KORD", NWS_HOST).is_ok());
    }

    #[test]
    fn parses_nws_observation_with_its_original_timestamp() -> Result<(), Box<dyn std::error::Error>>
    {
        let observation: GeoJson<Observation> = serde_json::from_str(
            r#"{"properties":{"timestamp":"2026-12-16T15:00:00+00:00","temperature":{"unitCode":"wmoUnit:degC","value":-5.0}}}"#,
        )?;
        let sample = observation.properties.sample()?;
        assert_eq!(sample.temp_c.to_bits(), (-5.0_f64).to_bits());
        assert_eq!(sample.sampled_at.to_string(), "2026-12-16T15:00:00Z");
        Ok(())
    }

    #[test]
    fn rejects_missing_temperature_and_wrong_units() -> Result<(), serde_json::Error> {
        for json in [
            r#"{"timestamp":"2026-12-16T15:00:00Z","temperature":{"unitCode":"wmoUnit:degC","value":null}}"#,
            r#"{"timestamp":"2026-12-16T15:00:00Z","temperature":{"unitCode":"wmoUnit:degF","value":22}}"#,
        ] {
            let observation: Observation = serde_json::from_str(json)?;
            assert!(matches!(observation.sample(), Err(Error::Data)));
        }
        Ok(())
    }
}
