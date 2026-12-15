//! Map the public ePMP SKU script to a hardware generation and firmware.

use crate::read_contract::ReadError;

/// ePMP hardware generation. SKUs differ by region and antenna, but each
/// generation uses the same web API and the same firmware image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Generation {
    Ac,
    Ax,
}

impl Generation {
    /// Cambium numbers every ePMP AX SKU in the 53000 range.
    fn from_sku(sku: u32) -> Self {
        if (53_000..54_000).contains(&sku) {
            Self::Ax
        } else {
            Self::Ac
        }
    }

    pub(super) fn model(self) -> &'static str {
        match self {
            Self::Ac => "ePMP AC",
            Self::Ax => "ePMP AX",
        }
    }
}

/// Read the public SKU script. Any Cambium SKU maps to its generation.
pub(super) fn fingerprint(bytes: &[u8]) -> Result<(u32, Generation, &str), ReadError> {
    let script = std::str::from_utf8(bytes).map_err(|_| ReadError::InvalidResponse)?;
    let (mut sku, mut firmware) = (None, None);
    for statement in script.split(';') {
        let Some((key, value)) = statement.split_once('=') else {
            continue;
        };
        match key.trim() {
            "window.sku" if sku.is_none() => {
                sku = Some(
                    value
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| ReadError::InvalidResponse)?,
                );
            }
            "window.cambiumFWVersion" if firmware.is_none() => {
                let value = value.trim();
                firmware = value
                    .strip_prefix('\'')
                    .and_then(|value| value.strip_suffix('\''))
                    .or_else(|| {
                        value
                            .strip_prefix('"')
                            .and_then(|value| value.strip_suffix('"'))
                    })
                    .and_then(|value| value.strip_prefix("Version "));
                if firmware.is_none() {
                    return Err(ReadError::InvalidResponse);
                }
            }
            "window.sku" | "window.cambiumFWVersion" => return Err(ReadError::InvalidResponse),
            _ => (),
        }
    }
    let firmware = firmware.ok_or(ReadError::InvalidResponse)?;
    version_core(firmware).ok_or(ReadError::InvalidResponse)?;
    let sku = sku.ok_or(ReadError::IdentityMismatch)?;
    Ok((sku, Generation::from_sku(sku), firmware))
}

/// Return the numeric `x.y.z` part of a version such as `4.6.2STA`.
/// The suffix may hold only ASCII letters and digits.
pub(super) fn version_core(version: &str) -> Option<&str> {
    let end = version
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(version.len());
    let (core, suffix) = version.split_at(end);
    let parts = core.split('.');
    (parts.clone().count() >= 3
        && parts.into_iter().all(|part| !part.is_empty())
        && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    .then_some(core)
}
