use std::sync::{Arc, OnceLock};

use reqwest::Client;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, verify_server_cert_signed_by_trust_anchor};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
};
use sha2::{Digest, Sha256};

use crate::read_contract::{Fingerprint, ReadError};

#[derive(Debug)]
pub(crate) enum Refusal {
    Pending(Fingerprint),
    Changed,
    InvalidTls,
}

#[derive(Debug)]
pub(crate) struct PinVerifier {
    pin: Option<Fingerprint>,
    algorithms: WebPkiSupportedAlgorithms,
    pub refusal: OnceLock<Refusal>,
}

#[expect(
    deprecated,
    reason = "The pinned reader uses ring for the static build."
)]
fn config(pin: Option<Fingerprint>) -> Result<(ClientConfig, Arc<PinVerifier>), ReadError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinVerifier {
        pin,
        algorithms: provider.signature_verification_algorithms,
        refusal: OnceLock::new(),
    });
    let mut tls = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| ReadError::Tls)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::clone(&verifier) as Arc<dyn ServerCertVerifier>)
        .with_no_client_auth();
    tls.resumption = Resumption::disabled();
    Ok((tls, verifier))
}

pub(crate) fn client(pin: Option<Fingerprint>) -> Result<(Client, Arc<PinVerifier>), ReadError> {
    let (tls, verifier) = config(pin)?;
    let client = Client::builder()
        .use_preconfigured_tls(tls)
        .https_only(true)
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| ReadError::Tls)?;
    Ok((client, verifier))
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let digest = Sha256::digest(leaf.as_ref()).into();
        if self.pin.is_some_and(|pin| pin != digest) {
            let _ = self.refusal.set(Refusal::Changed);
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }

        // The approved leaf identifies the device. WebPKI checks validity and server key usage.
        let (anchor, intermediates) = chain.split_last().unwrap_or((leaf, &[]));
        let mut roots = RootCertStore::empty();
        let verified = roots.add(anchor.clone()).and_then(|()| {
            verify_server_cert_signed_by_trust_anchor(
                &ParsedCertificate::try_from(leaf)?,
                &roots,
                intermediates,
                now,
                self.algorithms.all,
            )
        });
        if let Err(error) = verified {
            let _ = self.refusal.set(Refusal::InvalidTls);
            return Err(error);
        }
        if self.pin.is_none() {
            let _ = self.refusal.set(Refusal::Pending(digest));
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, signed, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, signed, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

pub(crate) const HTTPS_PORT: u16 = 443;

/// Capture a pin on one HTTPS endpoint. The verifier stops TLS before HTTP.
pub(crate) async fn capture(
    address: std::net::SocketAddr,
    deadline: tokio::time::Instant,
) -> Result<Fingerprint, ReadError> {
    let (tls, verifier) = config(None)?;
    let stream = tokio::time::timeout_at(deadline, tokio::net::TcpStream::connect(address))
        .await
        .map_err(|_| ReadError::Deadline)?
        .map_err(|_| ReadError::Transport)?;
    // Once TCP connects, a failed or stalled handshake is a TLS refusal.
    // Only an unavailable TCP endpoint permits SSH discovery.
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
    let handshake = connector.connect(ServerName::from(address.ip()), stream);
    let _ = tokio::time::timeout_at(deadline, handshake)
        .await
        .map_err(|_| ReadError::Tls)?;
    match verifier.refusal.get() {
        Some(Refusal::Pending(pin)) => Ok(*pin),
        _ => Err(ReadError::Tls),
    }
}
