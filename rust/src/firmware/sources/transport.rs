use super::{Error, FirmwareSource};
use crate::firmware::policy;
use reqwest::{Client, Response, Url};
use rustls::pki_types::pem::PemObject as _;
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::sync::OnceCell;

pub(super) const WAVE_API: &str = "https://fw-update.ui.com/api/firmware?filter=eq~~platform~~wave&limit=500&filter=eq~~product~~";
pub(super) const WAVE_DOWNLOAD: &str = "https://fw-download.ubnt.com/data/";

static SYSTEM_TLS: OnceCell<Arc<rustls::ClientConfig>> = OnceCell::const_new();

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

pub(crate) fn public(address: IpAddr) -> bool {
    let IpAddr::V4(ip) = address else {
        return false;
    };
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && !matches!(
            ip.octets(),
            [0 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [192, 0, 0, _]
                | [192, 88, 99, _]
                | [198, 18 | 19, ..]
        )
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

#[expect(deprecated, reason = "Use the ring provider for the static build.")]
pub(crate) async fn pinned_client(
    host: &str,
    address: SocketAddr,
    https: bool,
) -> Result<Client, Error> {
    let tls = SYSTEM_TLS
        .get_or_try_init(|| async {
            tokio::task::spawn_blocking(|| {
                let bundle = match std::fs::read("/etc/ssl/certs/ca-certificates.crt") {
                    Ok(bundle) => bundle,
                    Err(_) => std::fs::read("/etc/ssl/cert.pem").map_err(|_| Error::Vendor)?,
                };
                let mut roots = rustls::RootCertStore::empty();
                roots.add_parsable_certificates(
                    rustls::pki_types::CertificateDer::pem_slice_iter(&bundle)
                        .filter_map(Result::ok),
                );
                if roots.is_empty() {
                    return Err(Error::Vendor);
                }
                let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .map_err(|_| Error::Vendor)?
                .with_root_certificates(roots)
                .with_no_client_auth();
                Ok(Arc::new(tls))
            })
            .await
            .map_err(|_| Error::Vendor)?
        })
        .await?;
    Client::builder()
        .use_preconfigured_tls(tls.as_ref().clone())
        .https_only(https)
        .no_proxy()
        .resolve(host, address)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(90))
        .build()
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

#[test]
fn dns_excludes_nonpublic_destinations() {
    for ip in [
        "127.0.0.1",
        "10.0.0.2",
        "172.31.0.1",
        "192.168.0.1",
        "100.64.0.1",
        "169.254.169.254",
        "0.0.0.0",
        "::1",
        "::ffff:127.0.0.1",
    ] {
        assert!(!public(ip.parse().unwrap()));
    }
    assert!(public("1.1.1.1".parse().unwrap()));
}
