#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Channel {
    Beta(Option<u32>),
    Rc(Option<u32>),
    Stable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NativeVersion {
    pub(crate) release: [u32; 3],
    pub(crate) build: Option<u32>,
    pub(crate) channel: Channel,
    pub(crate) sta: bool,
}

impl NativeVersion {
    pub(crate) fn parse(vendor: &str, value: &str) -> Option<Self> {
        if vendor == "mikrotik" {
            return routeros(value);
        }
        let (version, _, tail) = split(vendor, value)?;
        tail.is_empty().then_some(version)
    }

    pub(crate) fn core<'a>(vendor: &str, value: &'a str) -> Option<&'a str> {
        let (_, core, tail) = split(vendor, value)?;
        tail.is_empty().then_some(core)
    }

    pub(crate) fn image(vendor: &str, stem: &str) -> Option<Self> {
        let (version, _, tail) = split(vendor, stem.strip_prefix('v').unwrap_or(stem))?;
        (tail.is_empty() || tail.starts_with('-') && tail.len() > 1).then_some(version)
    }
}

/// Parse a stable `RouterOS` release. A missing patch means zero.
fn routeros(value: &str) -> Option<NativeVersion> {
    let mut parts = value.split('.');
    let major = number(parts.next()?)?;
    let minor = number(parts.next()?)?;
    let patch = parts.next().map_or(Some(0), number)?;
    (matches!(major, 6 | 7) && parts.next().is_none()).then_some(NativeVersion {
        release: [major, minor, patch],
        build: None,
        channel: Channel::Stable,
        sta: false,
    })
}

fn number(value: &str) -> Option<u32> {
    let n: u32 = value.parse().ok()?;
    (n.to_string() == value).then_some(n)
}

fn split<'a>(vendor: &str, value: &'a str) -> Option<(NativeVersion, &'a str, &'a str)> {
    if !matches!(vendor, "ubiquiti" | "cambium") {
        return None;
    }
    let numeric = value
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(value.len());
    let core = value[..numeric]
        .strip_suffix('.')
        .unwrap_or(&value[..numeric]);
    let suffix = &value[core.len()..];
    let mut parts = core.split('.');
    let major = number(parts.next()?)?;
    let minor = number(parts.next()?)?;
    let patch = match parts.next() {
        Some(value) => number(value)?,
        None if vendor == "cambium" => 0,
        None => return None,
    };
    let build = match parts.next() {
        Some(value) => Some(number(value)?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    let (channel, sta, tail) = qualifier(vendor, suffix)?;
    Some((
        NativeVersion {
            release: [major, minor, patch],
            build,
            channel,
            sta,
        },
        core,
        tail,
    ))
}

fn qualifier<'a>(vendor: &str, suffix: &'a str) -> Option<(Channel, bool, &'a str)> {
    let marker = suffix.strip_prefix(['-', '.', '_', ' ']).unwrap_or(suffix);
    if vendor == "cambium" && suffix.eq_ignore_ascii_case("STA") {
        return Some((Channel::Stable, true, ""));
    }
    for (prefix, channel) in [
        ("beta", Channel::Beta as fn(Option<u32>) -> Channel),
        ("rc", Channel::Rc),
    ] {
        let Some(name) = marker.get(..prefix.len()) else {
            continue;
        };
        if !name.eq_ignore_ascii_case(prefix) {
            continue;
        }
        let rest = &marker[prefix.len()..];
        let digits = rest
            .strip_prefix(['-', '.', '_'])
            .filter(|text| text.starts_with(|ch: char| ch.is_ascii_digit()))
            .unwrap_or(rest);
        let end = digits
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(digits.len());
        let index = if end == 0 {
            None
        } else {
            Some(number(&digits[..end])?)
        };
        let tail = &digits[end..];
        if !tail.is_empty() && !tail.starts_with('-') {
            return None;
        }
        return Some((channel(index), false, tail));
    }
    Some((Channel::Stable, false, suffix))
}

pub(crate) fn matches(vendor: &str, expected: &str, observed: &str) -> bool {
    NativeVersion::parse(vendor, expected)
        .is_some_and(|expected| NativeVersion::parse(vendor, observed) == Some(expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equivalent_prerelease_spelling_preserves_channel_and_iteration() {
        assert!(matches("ubiquiti", "4.1.3 RC2", "4.1.3-rc.2"));
        assert!(matches("cambium", "5.12.0-beta2", "5.12.0.BETA-2"));
        assert!(!matches("ubiquiti", "4.1.3-RC2", "4.1.3-RC3"));
        assert!(!matches("ubiquiti", "4.1.3-RC2", "4.1.3"));
        assert!(!matches("cambium", "5.12.0-beta2", "5.12.0"));
        assert!(!matches("cambium", "4.6.2STA", "4.6.2"));
    }

    #[test]
    fn cambium_two_part_versions_imply_a_zero_patch() {
        assert!(matches("cambium", "4.8.0", "4.8"));
        assert!(matches("cambium", "5.13.0-RC28", "5.13-RC28"));
        assert!(!matches("cambium", "5.13.0-RC28", "5.13"));
        assert!(!matches("cambium", "4.8.0", "4.8.1"));
        assert!(!matches("cambium", "4.8.0", "4.8.0.1"));
        for value in ["4", "4.8.", "4.08", "4..8", "4.8-extra"] {
            assert!(NativeVersion::parse("cambium", value).is_none(), "{value}");
        }
        assert!(NativeVersion::parse("ubiquiti", "4.8").is_none());
    }

    #[test]
    fn routeros_accepts_only_stable_numeric_releases() {
        assert!(matches("mikrotik", "7.21.0", "7.21"));
        assert!(!matches("mikrotik", "7.21.5", "7.21.4"));
        for value in [
            "7",
            "7.21.5.1",
            "7.22rc1",
            "7.22beta3",
            "8.1",
            "7.021",
            "7.21 (stable)",
        ] {
            assert!(NativeVersion::parse("mikrotik", value).is_none(), "{value}");
        }
    }

    #[test]
    fn invalid_or_unrecognized_versions_hold() {
        for version in [
            "4.1",
            "4.1.3.",
            "4.1.3-rc/2",
            "4.1.3-rc02",
            "5.12.0-beta1-garbage",
        ] {
            assert!(
                NativeVersion::parse("ubiquiti", version).is_none(),
                "{version}"
            );
        }
    }
}
