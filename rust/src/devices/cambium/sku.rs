//! Map the public ePMP SKU script to a hardware generation and firmware.

use crate::{
    firmware::protocol::version::{Channel, NativeVersion},
    read_contract::ReadError,
};

/// ePMP hardware generation. SKUs differ by region and antenna, but each
/// generation uses the same web API and the same firmware image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Generation {
    Ac,
    Ax,
}

impl Generation {
    /// Pre-login hint: Cambium numbers every ePMP AX SKU in the 53000 range.
    /// The post-login `cambiumHWModel` name overrides it.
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

/// What the post-login `cambiumHWModel` name says about the hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HwModel {
    Generation(Generation),
    /// ePMP 1000/2000 and Force 1xx/200 (802.11n). Not supported.
    Legacy,
    /// Name missing or not recognized. Keep the SKU hint.
    Unknown,
}

impl HwModel {
    /// Classify a name such as `5 GHz ePMP3000L (FCC)` or `ePMP 4616`.
    pub(super) fn from_name(name: Option<&str>) -> Self {
        let Some(name) = name else {
            return Self::Unknown;
        };
        let name: String = name
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let has = |part: &str| name.contains(part);
        if has("epmp4") || has("force4") {
            Self::Generation(Generation::Ax)
        } else if has("epmp3000") || has("force300") || has("f300") {
            Self::Generation(Generation::Ac)
        } else if has("epmp1000")
            || has("epmp2000")
            || ["force100", "force110", "force180", "force190", "force200"]
                .iter()
                .any(|part| has(part))
        {
            Self::Legacy
        } else {
            Self::Unknown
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

/// Return the numeric part of the reported firmware version.
pub(super) fn version_core(version: &str) -> Option<&str> {
    NativeVersion::core("cambium", version)
}

pub(super) fn same_reported_firmware(public: &str, authenticated: &str) -> bool {
    let (Some(public), Some(authenticated)) = (
        NativeVersion::parse("cambium", public),
        NativeVersion::parse("cambium", authenticated),
    ) else {
        return false;
    };
    public == authenticated
        || (public.sta != authenticated.sta
            && public.channel == Channel::Stable
            && authenticated.channel == Channel::Stable
            && public.release == authenticated.release
            && public.build == authenticated.build)
}
