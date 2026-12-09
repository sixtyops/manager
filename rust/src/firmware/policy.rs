use super::Match;

pub(super) fn filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub(super) fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn compatible(input: &Match, filename: &str) -> bool {
    match (input.vendor.as_str(), input.model.as_str()) {
        ("tachyon", "TNA-301" | "TNA-303X") => (),
        _ => return false,
    }
    let (Some(running), Some(target)) = (
        version(&input.running_version),
        version(&input.target_version),
    ) else {
        return false;
    };
    if target <= running {
        return false;
    }
    let Some((release, build)) = input.target_version.rsplit_once('.') else {
        return false;
    };
    let Some(image) = filename
        .strip_prefix("tna-30x-")
        .and_then(|name| name.strip_suffix(".bin"))
    else {
        return false;
    };
    let image = image.strip_prefix('v').unwrap_or(image);
    image
        .strip_prefix(&format!("{release}-r{build}"))
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
}

fn version(value: &str) -> Option<[u32; 4]> {
    let mut parts = value.split('.');
    let mut version = [0; 4];
    for number in &mut version {
        let part = parts.next()?;
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
        if number.to_string() != part {
            return None;
        }
    }
    parts.next().is_none().then_some(version)
}

#[cfg(test)]
mod tests {
    use super::{Match, compatible};

    const FILENAME: &str = "tna-30x-1.10.1-r55177.bin";

    fn facts(running: &str, target: &str) -> Match {
        Match {
            sha256: String::new(),
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            running_version: running.into(),
            target_version: target.into(),
        }
    }

    #[test]
    fn older_image_is_ineligible() {
        assert!(!compatible(&facts("1.11.1.1", "1.10.1.55177"), FILENAME));
    }

    #[test]
    fn same_version_is_ineligible() {
        assert!(!compatible(
            &facts("1.10.1.55177", "1.10.1.55177"),
            FILENAME,
        ));
    }

    #[test]
    fn newer_image_is_eligible() {
        assert!(compatible(&facts("1.9.1.99999", "1.10.1.55177"), FILENAME));
    }

    #[test]
    fn unparseable_versions_are_ineligible() {
        assert!(!compatible(&facts("unknown", "1.10.1.55177"), FILENAME));
        assert!(!compatible(
            &facts("1.9.1.99999", "1.10.1.unknown"),
            "tna-30x-1.10.1-runknown.bin",
        ));
    }
}
