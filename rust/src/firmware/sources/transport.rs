use super::{Error, FirmwareSource};
use crate::firmware::policy;
use reqwest::{Client, Response, Url};
use std::{net::SocketAddr, time::Duration};

pub(crate) use crate::outbound_http::public;

pub(super) const WAVE_API: &str = "https://fw-update.ui.com/api/firmware?filter=eq~~platform~~wave&limit=500&filter=eq~~product~~";
pub(super) const WAVE_DOWNLOAD: &str = "https://fw-download.ubnt.com/data/";

pub(super) fn binary_name<'a>(source: &dyn FirmwareSource, url: &'a str) -> Result<&'a str, Error> {
    let path = url.strip_prefix(source.binaries()).ok_or(Error::Vendor)?;
    let supported = if source.binaries() == super::cambium::IMAGES {
        path.strip_suffix(".img").is_some() || path.strip_suffix(".tar.gz").is_some()
    } else {
        path.strip_suffix(".bin").is_some()
    };
    if !supported || !path.split('/').all(policy::filename) {
        return Err(Error::Vendor);
    }
    path.rsplit('/').next().ok_or(Error::Vendor)
}

async fn get(raw: &str, limit: usize) -> Result<Response, Error> {
    let url = Url::parse(raw).map_err(|_| Error::Vendor)?;
    let host = url.domain().ok_or(Error::Vendor)?;
    // Pin a public DNS result so a second lookup cannot redirect to a local service.
    let address =
        tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((host, 443)))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|_| Error::Vendor)?
            .find(|addr| public(addr.ip()))
            .ok_or(Error::Vendor)?;
    let client = pinned_client(host, address, true).await?;
    request(&client, url, limit).await
}

pub(crate) async fn pinned_client(
    host: &str,
    address: SocketAddr,
    https: bool,
) -> Result<Client, Error> {
    crate::outbound_http::pinned_client(host, address, https)
        .await
        .map_err(|_| Error::Vendor)
}

pub(super) async fn request(client: &Client, url: Url, limit: usize) -> Result<Response, Error> {
    let response = client.get(url).send().await.map_err(|_| Error::Vendor)?;
    if response.status() != reqwest::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|size| size > limit as u64)
    {
        return Err(Error::Vendor);
    }
    Ok(response)
}

pub(super) async fn image(source: &dyn FirmwareSource, url: &str) -> Result<Response, Error> {
    binary_name(source, url)?;
    get(url, crate::firmware::MAX_IMAGE).await
}

pub(super) async fn page(
    source: &dyn FirmwareSource,
    family: &super::SourceFamily,
) -> Result<String, Error> {
    let url = format!("{}{}", source.pages(), family.article);
    read_page(get(&url, MAX_PAGE).await?).await
}

pub(super) const MAX_PAGE: usize = 2 * 1024 * 1024;

pub(super) async fn read_page(mut response: Response) -> Result<String, Error> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Vendor)? {
        if chunk.len() > MAX_PAGE - bytes.len() {
            return Err(Error::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| Error::Vendor)
}
