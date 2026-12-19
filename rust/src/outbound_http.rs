use reqwest::Client;
use rustls::pki_types::pem::PemObject as _;
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::sync::OnceCell;

#[derive(Debug, thiserror::Error)]
#[error("Could not build pinned HTTP client.")]
pub(crate) struct Error;

static SYSTEM_TLS: OnceCell<Arc<rustls::ClientConfig>> = OnceCell::const_new();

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
                    Err(_) => std::fs::read("/etc/ssl/cert.pem").map_err(|_| Error)?,
                };
                let mut roots = rustls::RootCertStore::empty();
                roots.add_parsable_certificates(
                    rustls::pki_types::CertificateDer::pem_slice_iter(&bundle)
                        .filter_map(Result::ok),
                );
                if roots.is_empty() {
                    return Err(Error);
                }
                let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .map_err(|_| Error)?
                .with_root_certificates(roots)
                .with_no_client_auth();
                Ok(Arc::new(tls))
            })
            .await
            .map_err(|_| Error)?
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
        .map_err(|_| Error)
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
