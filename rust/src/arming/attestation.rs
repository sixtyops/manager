use std::{fs, time::SystemTime};

use base64::{Engine, engine::general_purpose::STANDARD};
use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};
use sha2::{Digest, Sha256};
use x509_cert::{
    Certificate,
    der::{Decode, Encode},
    ext::pkix::constraints::BasicConstraints,
};

const HEX: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn load_roots(path: &str) -> Result<Vec<Certificate>, ()> {
    let pem = fs::read(path).map_err(|_| ())?;
    let roots = Certificate::load_pem_chain(&pem).map_err(|_| ())?;
    if roots.is_empty() || roots.iter().any(|root| !is_ca(root) || !valid_now(root)) {
        return Err(());
    }
    Ok(roots)
}

fn is_ca(cert: &Certificate) -> bool {
    cert.tbs_certificate
        .get::<BasicConstraints>()
        .ok()
        .flatten()
        .is_some_and(|(_, c)| c.ca)
}

fn valid_now(cert: &Certificate) -> bool {
    let now = SystemTime::now();
    cert.tbs_certificate.validity.not_before.to_system_time() <= now
        && now <= cert.tbs_certificate.validity.not_after.to_system_time()
}

fn verify_cert(child: &Certificate, issuer: &Certificate) -> Result<(), ()> {
    if child.tbs_certificate.issuer != issuer.tbs_certificate.subject
        || !is_ca(issuer)
        || !valid_now(child)
    {
        return Err(());
    }
    let point = issuer
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .as_bytes()
        .ok_or(())?;
    let key = VerifyingKey::from_sec1_bytes(point).map_err(|_| ())?;
    let sig = Signature::from_der(child.signature.as_bytes().ok_or(())?).map_err(|_| ())?;
    key.verify(&child.tbs_certificate.to_der().map_err(|_| ())?, &sig)
        .map_err(|_| ())
}

pub(crate) fn verify(
    roots: &[Certificate],
    x5c: &[String],
    signature: &str,
    auth: &[u8],
    client: &[u8],
    credential: &[u8],
) -> Result<String, ()> {
    if roots.is_empty() || x5c.is_empty() {
        return Err(());
    }
    let chain = x5c
        .iter()
        .map(|value| {
            let der = STANDARD
                .decode(value)
                .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(value))
                .map_err(|_| ())?;
            Certificate::from_der(&der).map_err(|_| ())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let leaf = chain.first().ok_or(())?;
    if is_ca(leaf) || !valid_now(leaf) {
        return Err(());
    }
    let leaf_point = leaf
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .as_bytes()
        .ok_or(())?;
    if leaf_point == credential {
        return Err(());
    }
    for pair in chain.windows(2) {
        verify_cert(&pair[0], &pair[1])?;
    }
    let last = chain.last().ok_or(())?;
    let root = roots
        .iter()
        .find(|root| root.tbs_certificate.subject == last.tbs_certificate.issuer)
        .ok_or(())?;
    verify_cert(last, root)?;
    let key = VerifyingKey::from_sec1_bytes(leaf_point).map_err(|_| ())?;
    let signature = STANDARD
        .decode(signature)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(signature))
        .map_err(|_| ())?;
    let signature = Signature::from_der(&signature).map_err(|_| ())?;
    let mut signed = auth.to_vec();
    signed.extend(Sha256::digest(client));
    key.verify(&signed, &signature).map_err(|_| ())?;
    let fingerprint = Sha256::digest(chain[0].to_der().map_err(|_| ())?);
    let mut encoded = String::with_capacity(fingerprint.len() * 2);
    for byte in fingerprint {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    Ok(encoded)
}
