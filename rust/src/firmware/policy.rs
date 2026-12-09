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
    version(&input.running_version)
        && version(&input.target_version)
        && input.running_version != input.target_version
        && image
            .strip_prefix(&format!("{release}-r{build}"))
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
}

fn version(value: &str) -> bool {
    let parts = value.split('.');
    parts.clone().count() == 4
        && parts.into_iter().all(|part| {
            part.bytes().all(|byte| byte.is_ascii_digit())
                && part
                    .parse::<u32>()
                    .is_ok_and(|number| number.to_string() == part)
        })
}
