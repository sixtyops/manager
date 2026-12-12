use std::{fs, time::SystemTime};

use base64::{Engine, engine::general_purpose::STANDARD};
use p256::ecdsa::VerifyingKey;
use sha2::{Digest, Sha256};
use x509_cert::{
    Certificate,
    der::{Decode, Encode},
    ext::pkix::{KeyUsage, KeyUsages, constraints::BasicConstraints},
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

fn basic_constraints(cert: &Certificate) -> Option<BasicConstraints> {
    cert.tbs_certificate
        .get::<BasicConstraints>()
        .ok()
        .flatten()
        .map(|(_, constraints)| constraints)
}

fn is_ca(cert: &Certificate) -> bool {
    basic_constraints(cert).is_some_and(|c| c.ca)
}

fn ca_key_usage_allowed(cert: &Certificate) -> bool {
    match cert.tbs_certificate.get::<KeyUsage>() {
        Ok(Some((_, usage))) => usage.0.contains(KeyUsages::KeyCertSign),
        Ok(None) => true,
        Err(_) => false,
    }
}

fn path_len_allowed(cert: &Certificate, intermediates_below: usize) -> bool {
    match cert.tbs_certificate.get::<BasicConstraints>() {
        Ok(Some((_, constraints))) => constraints
            .path_len_constraint
            .is_none_or(|limit| intermediates_below <= usize::from(limit)),
        Ok(None) | Err(_) => false,
    }
}

fn valid_now(cert: &Certificate) -> bool {
    let now = SystemTime::now();
    cert.tbs_certificate.validity.not_before.to_system_time() <= now
        && now <= cert.tbs_certificate.validity.not_after.to_system_time()
}

fn strip_der_sequence(der: &[u8]) -> Option<&[u8]> {
    if *der.first()? != 0x30 {
        return None;
    }
    let second = *der.get(1)?;
    let (start, len) = if second < 0x80 {
        (2, usize::from(second))
    } else {
        let octets = usize::from(second & 0x7f);
        if octets == 0 || octets > 4 || der.len() < 2 + octets {
            return None;
        }
        let mut len = 0usize;
        for &byte in &der[2..2 + octets] {
            len = (len << 8) | usize::from(byte);
        }
        (2 + octets, len)
    };
    der.get(start..start.checked_add(len)?)
        .filter(|slice| start + slice.len() == der.len())
}

#[expect(
    deprecated,
    reason = "WebAuthn X.509 verification uses ring for the static build."
)]
fn verify_signature_with_spki(
    issuer: &Certificate,
    sig_alg_der: Option<&[u8]>,
    message: &[u8],
    signature: &[u8],
) -> Result<(), ()> {
    let key_alg_der = issuer
        .tbs_certificate
        .subject_public_key_info
        .algorithm
        .to_der()
        .map_err(|_| ())?;
    let key_alg = strip_der_sequence(&key_alg_der).ok_or(())?;
    let key_bytes = issuer
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .as_bytes()
        .ok_or(())?;
    let algs = rustls::crypto::ring::default_provider().signature_verification_algorithms;
    if let Some(sig_alg_der) = sig_alg_der {
        let sig_alg = strip_der_sequence(sig_alg_der).ok_or(())?;
        let verifier = algs
            .all
            .iter()
            .find(|alg| {
                alg.public_key_alg_id().as_ref() == key_alg
                    && alg.signature_alg_id().as_ref() == sig_alg
            })
            .ok_or(())?;
        return verifier
            .verify_signature(key_bytes, message, signature)
            .map_err(|_| ());
    }
    for verifier in algs.all {
        if verifier.public_key_alg_id().as_ref() == key_alg
            && verifier
                .verify_signature(key_bytes, message, signature)
                .is_ok()
        {
            return Ok(());
        }
    }
    Err(())
}

fn verify_cert(
    child: &Certificate,
    issuer: &Certificate,
    intermediates_below: usize,
) -> Result<(), ()> {
    if child.tbs_certificate.issuer != issuer.tbs_certificate.subject
        || !is_ca(issuer)
        || !ca_key_usage_allowed(issuer)
        || !path_len_allowed(issuer, intermediates_below)
        || !valid_now(child)
        || !valid_now(issuer)
    {
        return Err(());
    }
    let sig_alg_der = child.signature_algorithm.to_der().map_err(|_| ())?;
    let tbs_der = child.tbs_certificate.to_der().map_err(|_| ())?;
    let sig_bytes = child.signature.as_bytes().ok_or(())?;
    verify_signature_with_spki(issuer, Some(&sig_alg_der), &tbs_der, sig_bytes)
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
    for (index, pair) in chain.windows(2).enumerate() {
        verify_cert(&pair[0], &pair[1], index)?;
    }
    let last = chain.last().ok_or(())?;
    let intermediates_below = chain.len().saturating_sub(1);
    let root = roots
        .iter()
        .find(|root| root.tbs_certificate.subject == last.tbs_certificate.issuer)
        .ok_or(())?;
    verify_cert(last, root, intermediates_below)?;
    let signature = STANDARD
        .decode(signature)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(signature))
        .map_err(|_| ())?;
    let mut signed = auth.to_vec();
    signed.extend(Sha256::digest(client));
    verify_signature_with_spki(leaf, None, &signed, &signature)?;
    let fingerprint = Sha256::digest(chain[0].to_der().map_err(|_| ())?);
    let mut encoded = String::with_capacity(fingerprint.len() * 2);
    for byte in fingerprint {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    Ok(encoded)
}

fn cbor_header(bytes: &[u8], pos: &mut usize) -> Result<(u8, u64), ()> {
    let head = *bytes.get(*pos).ok_or(())?;
    *pos += 1;
    let major = head >> 5;
    let info = head & 0x1f;
    let value = match info {
        0..=23 => u64::from(info),
        24 => {
            let b = *bytes.get(*pos).ok_or(())?;
            *pos += 1;
            u64::from(b)
        }
        25 => {
            let slice: [u8; 2] = bytes
                .get(*pos..*pos + 2)
                .ok_or(())?
                .try_into()
                .map_err(|_| ())?;
            *pos += 2;
            u64::from(u16::from_be_bytes(slice))
        }
        26 => {
            let slice: [u8; 4] = bytes
                .get(*pos..*pos + 4)
                .ok_or(())?
                .try_into()
                .map_err(|_| ())?;
            *pos += 4;
            u64::from(u32::from_be_bytes(slice))
        }
        27 => {
            let slice: [u8; 8] = bytes
                .get(*pos..*pos + 8)
                .ok_or(())?
                .try_into()
                .map_err(|_| ())?;
            *pos += 8;
            u64::from_be_bytes(slice)
        }
        _ => return Err(()),
    };
    Ok((major, value))
}

fn cbor_bytes32(bytes: &[u8], pos: &mut usize) -> Result<[u8; 32], ()> {
    let (major, len) = cbor_header(bytes, pos)?;
    if major != 2 || len != 32 {
        return Err(());
    }
    let end = pos.checked_add(32).ok_or(())?;
    let slice: [u8; 32] = bytes.get(*pos..end).ok_or(())?.try_into().map_err(|_| ())?;
    *pos = end;
    Ok(slice)
}

pub(crate) fn parse_cose_p256_key(bytes: &[u8], allow_trailing: bool) -> Result<[u8; 65], ()> {
    let mut pos = 0;
    let (major, pairs) = cbor_header(bytes, &mut pos)?;
    if major != 5 || pairs != 5 {
        return Err(());
    }
    let (mut has_kty, mut has_alg, mut has_crv) = (false, false, false);
    let (mut x, mut y): (Option<[u8; 32]>, Option<[u8; 32]>) = (None, None);
    for _ in 0..pairs {
        let (key_major, key_val) = cbor_header(bytes, &mut pos)?;
        let key: i128 = match key_major {
            0 => i128::from(key_val),
            1 => -1 - i128::from(key_val),
            _ => return Err(()),
        };
        match key {
            1 if !has_kty => {
                if cbor_header(bytes, &mut pos)? != (0, 2) {
                    return Err(());
                }
                has_kty = true;
            }
            3 if !has_alg => {
                if cbor_header(bytes, &mut pos)? != (1, 6) {
                    return Err(());
                }
                has_alg = true;
            }
            -1 if !has_crv => {
                if cbor_header(bytes, &mut pos)? != (0, 1) {
                    return Err(());
                }
                has_crv = true;
            }
            -2 if x.is_none() => x = Some(cbor_bytes32(bytes, &mut pos)?),
            -3 if y.is_none() => y = Some(cbor_bytes32(bytes, &mut pos)?),
            _ => return Err(()),
        }
    }
    if !has_kty || !has_alg || !has_crv || (!allow_trailing && pos != bytes.len()) {
        return Err(());
    }
    let (Some(x), Some(y)) = (x, y) else {
        return Err(());
    };
    let mut sec1 = [0_u8; 65];
    sec1[0] = 0x04;
    sec1[1..33].copy_from_slice(&x);
    sec1[33..65].copy_from_slice(&y);
    VerifyingKey::from_sec1_bytes(&sec1).map_err(|_| ())?;
    Ok(sec1)
}
