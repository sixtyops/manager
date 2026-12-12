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
