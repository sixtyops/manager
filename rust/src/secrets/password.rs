//! Deterministic per-device password derivation.
//!
//! The format matches Treehouse `netbox/lib/secret_kdf.py` byte for byte, so an
//! offline holder of the seed can reproduce any password from its tuple.

use std::fmt;

use ring::hmac;
use zeroize::Zeroizing;

const CONTEXT_LABEL: &str = "treehouse-config-kdf";
/// 24 base32 characters keep 120 bits of the HMAC output.
pub const DERIVED_LENGTH: usize = 24;

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum PasswordError {
    #[error("The device model has no proven password profile.")]
    UnsupportedProfile,
    #[error("The password derivation input is not valid.")]
    InvalidInput,
    #[error("The operating system random source is unavailable.")]
    Random,
}

/// A device password. `Debug` and `Display` never show the value.
pub struct DevicePassword(Zeroizing<String>);

impl DevicePassword {
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DevicePassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl fmt::Display for DevicePassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Derive one password from `(seed_id, slot, purpose, version)`.
/// A remote source, such as `OpenBao` Transit, answers asynchronously.
pub(crate) trait PasswordSource {
    fn derive(
        &self,
        slot: &str,
        purpose: &str,
        version: i64,
    ) -> impl Future<Output = Result<DevicePassword, PasswordError>> + Send;
}

/// Local seed held encrypted in `SecretStore`. Needs no external service.
pub(crate) struct LocalSeed {
    pub(crate) seed: Zeroizing<Vec<u8>>,
}

impl PasswordSource for LocalSeed {
    fn derive(
        &self,
        slot: &str,
        purpose: &str,
        version: i64,
    ) -> impl Future<Output = Result<DevicePassword, PasswordError>> + Send {
        std::future::ready(derive(&self.seed, slot, purpose, version))
    }
}

/// New local seed: 32 OS-CSPRNG bytes as 64 lowercase hex characters. The HMAC
/// key is the UTF-8 text, as in `secret_kdf.derive(seed: str, ...)`.
pub(crate) fn new_seed() -> Result<Zeroizing<Vec<u8>>, PasswordError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = Zeroizing::new([0_u8; 32]);
    getrandom::fill(bytes.as_mut_slice()).map_err(|_| PasswordError::Random)?;
    let mut seed = Zeroizing::new(Vec::with_capacity(64));
    for byte in bytes.iter() {
        seed.push(HEX[usize::from(byte >> 4)]);
        seed.push(HEX[usize::from(byte & 0x0f)]);
    }
    Ok(seed)
}

fn encode_message(slot: &str, purpose: &str, version: i64) -> Result<Vec<u8>, PasswordError> {
    if slot.is_empty() || purpose.is_empty() || version < 1 {
        return Err(PasswordError::InvalidInput);
    }
    let version = version.to_string();
    let mut message = Vec::new();
    for field in [CONTEXT_LABEL, slot, purpose, &version] {
        let length = u32::try_from(field.len()).map_err(|_| PasswordError::InvalidInput)?;
        message.extend_from_slice(&length.to_be_bytes());
        message.extend_from_slice(field.as_bytes());
    }
    Ok(message)
}

fn derive(
    seed: &[u8],
    slot: &str,
    purpose: &str,
    version: i64,
) -> Result<DevicePassword, PasswordError> {
    if seed.is_empty() {
        return Err(PasswordError::InvalidInput);
    }
    let message = encode_message(slot, purpose, version)?;
    let digest = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, seed), &message);
    Ok(DevicePassword(base32_lower_prefix(digest.as_ref())))
}

/// RFC 4648 base32, lowercase, first `DERIVED_LENGTH` characters. Equals
/// Python `base64.b32encode(digest).decode().lower()[:24]`.
fn base32_lower_prefix(digest: &[u8]) -> Zeroizing<String> {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = Zeroizing::new(String::with_capacity(DERIVED_LENGTH));
    let mut buffer: u16 = 0;
    let mut bits = 0;
    for byte in digest {
        buffer = (buffer << 8) | u16::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[usize::from((buffer >> bits) & 0x1f)]));
            if out.len() == DERIVED_LENGTH {
                return out;
            }
        }
        buffer &= (1 << bits) - 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Golden vectors from Treehouse `netbox/lib/secret_kdf.py` at a61681d42.
    #[test]
    fn derivation_matches_the_python_reference() {
        let message = encode_message("a", "admin", 3).unwrap();
        assert_eq!(
            message,
            b"\0\0\0\x14treehouse-config-kdf\0\0\0\x01a\0\0\0\x05admin\0\0\0\x013"
        );
        for (seed, slot, version, expected) in [
            (
                "fixture-seed-not-secret",
                "SN-FIXTURE-0001",
                1,
                "bwmo7lq7sovipqvxjawnmxtg",
            ),
            (
                "fixture-seed-not-secret",
                "SN-FIXTURE-0001",
                2,
                "wvsx3jlo33m6qfojcmofy7cv",
            ),
            (
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "TN-ÄÖ-42",
                17,
                "oei3cwxiltwcebnel3s3kgpr",
            ),
        ] {
            let password = derive(seed.as_bytes(), slot, "admin", version).unwrap();
            assert_eq!(password.expose(), expected);
        }
    }

    #[test]
    fn derivation_rejects_invalid_input() {
        for (seed, slot, purpose, version) in [
            ("", "slot", "admin", 1),
            ("seed", "", "admin", 1),
            ("seed", "slot", "", 1),
            ("seed", "slot", "admin", 0),
        ] {
            assert_eq!(
                derive(seed.as_bytes(), slot, purpose, version).err(),
                Some(PasswordError::InvalidInput)
            );
        }
    }

    #[test]
    fn new_seeds_are_256_bit_hex_and_distinct() {
        let first = new_seed().unwrap();
        let second = new_seed().unwrap();
        assert_eq!(first.len(), 64);
        assert!(
            first
                .iter()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_ne!(*first, *second);
    }

    #[test]
    fn debug_and_display_redact_the_value() {
        let marker = "SYNTHETIC-marker_9z";
        let password = DevicePassword(Zeroizing::new(marker.to_owned()));
        for shown in [
            format!("{password:?}"),
            format!("{password}"),
            format!("{:?}", Some(&password)),
        ] {
            assert!(!shown.contains(marker));
            assert!(shown.contains("[redacted]"));
        }
    }
}
