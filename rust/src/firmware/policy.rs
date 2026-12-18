use super::{
    Match,
    protocol::version::{Channel, NativeVersion},
};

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

pub(super) fn is_downgrade(input: &Match) -> bool {
    match (
        version(&input.vendor, &input.running_version),
        version(&input.vendor, &input.target_version),
    ) {
        (Some(running), Some(target)) => target < running,
        _ => false,
    }
}

pub(super) fn compatible(input: &Match, filename: &str) -> bool {
    compatible_with_downgrade(input, filename, false)
}

pub(super) fn compatible_with_downgrade(
    input: &Match,
    filename: &str,
    allow_downgrade: bool,
) -> bool {
    #[cfg(feature = "bench")]
    if input.vendor == "mikrotik" {
        return filename == crate::mikrotik::firmware::FILE
            && crate::mikrotik::firmware::supports(super::protocol::Versions {
                model: &input.model,
                starting: &input.running_version,
                target: &input.target_version,
                digest: &input.sha256,
            });
    }
    if input.vendor != "tachyon" {
        return native_compatible(input, filename, allow_downgrade);
    }
    let (expected_prefix, switch) = match (input.vendor.as_str(), input.model.as_str()) {
        ("tachyon", "TNA-301" | "TNA-302" | "TNA-303X") => ("tna-30x-", false),
        // Preliminary models (TNA-303L-65-LIB, TNA-305A/X) stay unmapped until bench proof.
        ("tachyon", "TNA-303L" | "TNA-303L-65") => ("tna-303l-", false),
        // Vendor form: tns-<release>-r<build>-<date>-tns-100-squashfs-sysupgrade.bin
        ("tachyon", crate::devices::registry::TNS_100) => ("tns-", true),
        _ => return false,
    };
    let (Some(running), Some(target)) = (
        version(&input.vendor, &input.running_version),
        version(&input.vendor, &input.target_version),
    ) else {
        return false;
    };
    if target == running || (target < running && !allow_downgrade) {
        return false;
    }
    let Some(canonical_target) = canonical_version(&input.target_version) else {
        return false;
    };
    let Some((release, build)) = canonical_target.rsplit_once('.') else {
        return false;
    };
    let Some(image) = filename
        .strip_prefix(expected_prefix)
        .and_then(|name| name.strip_suffix(".bin"))
    else {
        return false;
    };
    let image = image.strip_prefix('v').unwrap_or(image);
    let Some(suffix) = image.strip_prefix(&format!("{release}-r{build}")) else {
        return false;
    };
    if switch {
        return tns_100_marker(suffix);
    }
    suffix.is_empty() || suffix.starts_with('-')
}

/// Accept `-tns-100-...` or `-<date>-tns-100-...` after the exact build.
fn tns_100_marker(suffix: &str) -> bool {
    let Some(rest) = suffix.strip_prefix('-') else {
        return false;
    };
    let rest = match rest.split_once('-') {
        Some((date, rest)) if !date.is_empty() && date.bytes().all(|b| b.is_ascii_digit()) => rest,
        _ => rest,
    };
    rest.strip_prefix("tns-100-")
        .is_some_and(|tail| !tail.is_empty())
}

/// Canonicalize `"A.B.C.D"` or `"A.B.C rev D"` to `"A.B.C.D"`.
///
/// Every component must be a canonical `u32`: ASCII digits with exact
/// round-trip formatting, so no leading zeros, spaces, or other garbage.
pub(super) fn canonical_version(value: &str) -> Option<String> {
    let version = components(value)?;
    Some(format!(
        "{}.{}.{}.{}",
        version[0], version[1], version[2], version[3]
    ))
}

fn component(part: &str) -> Option<u32> {
    if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number: u32 = part.parse().ok()?;
    (number.to_string() == part).then_some(number)
}

pub(super) fn components(value: &str) -> Option<[u32; 4]> {
    if let Some((base, build)) = value.split_once(" rev ") {
        if base.split('.').count() != 3 {
            return None;
        }
        let mut version = [0; 4];
        for (number, part) in version[..3].iter_mut().zip(base.split('.')) {
            *number = component(part)?;
        }
        version[3] = component(build)?;
        return Some(version);
    }
    let mut parts = value.split('.');
    let mut version = [0; 4];
    for number in &mut version {
        *number = component(parts.next()?)?;
    }
    parts.next().is_none().then_some(version)
}

pub(super) fn canonical_for(vendor: &str, value: &str) -> Option<String> {
    if vendor == "tachyon" {
        return canonical_version(value);
    }
    version(vendor, value).map(|_| value.to_owned())
}

pub(super) fn version(vendor: &str, value: &str) -> Option<([u32; 3], Channel, Option<u32>)> {
    if vendor == "tachyon" {
        let [major, minor, patch, build] = components(value)?;
        return Some(([major, minor, patch], Channel::Stable, Some(build)));
    }
    let version = NativeVersion::parse(vendor, value)?;
    Some((version.release, version.channel, version.build))
}

fn native_compatible(input: &Match, name: &str, allow_downgrade: bool) -> bool {
    if !filename(name) {
        return false;
    }
    let Some(spec) = crate::devices::registry::find_model(&input.vendor, &input.model) else {
        return false;
    };
    let (Some(starting), Some(target)) = (
        version(&input.vendor, &input.running_version),
        version(&input.vendor, &input.target_version),
    ) else {
        return false;
    };
    if target == starting || (target < starting && !allow_downgrade) {
        return false;
    }
    let name = name.to_ascii_lowercase();
    let name = if input.vendor == "ubiquiti" {
        name.split_once('-')
            .and_then(|(platform, rest)| {
                (platform.len() == 4 && platform.bytes().all(|byte| byte.is_ascii_hexdigit()))
                    .then_some(rest)
            })
            .unwrap_or(&name)
    } else {
        &name
    };
    let Some(image) = name
        .strip_prefix(spec.family)
        .and_then(|name| name.strip_prefix(['-', '.']))
    else {
        return false;
    };
    let Some(stem) = image
        .strip_suffix(".bin")
        .or_else(|| image.strip_suffix(".img"))
        .or_else(|| {
            (input.vendor == "cambium")
                .then(|| image.strip_suffix(".tar.gz"))
                .flatten()
        })
    else {
        return false;
    };
    NativeVersion::image(&input.vendor, stem).is_some_and(|image| {
        NativeVersion::parse(&input.vendor, &input.target_version) == Some(image)
    })
}

#[cfg(test)]
mod tests {
    use super::{Match, canonical_version, compatible, compatible_with_downgrade};

    const FILENAME: &str = "tna-30x-1.10.1-r55177.bin";
    const IMAGE_30X: &str = "tna-30x-1.15.2-r55273-20261202-sysupgrade.bin";
    const IMAGE_303L: &str = "tna-303l-1.15.2-r8648-20261202-sysupgrade.bin";

    fn facts(running: &str, target: &str) -> Match {
        facts_for("TNA-301", running, target)
    }

    fn facts_for(model: &str, running: &str, target: &str) -> Match {
        Match {
            sha256: String::new(),
            vendor: "tachyon".into(),
            model: model.into(),
            running_version: running.into(),
            target_version: target.into(),
            allow_downgrade: false,
        }
    }

    #[test]
    fn native_images_match_model_family_and_exact_version() {
        let mut wave = facts_for("Wave-Nano", "2.3.4", "2.4.0");
        wave.vendor = "ubiquiti".into();
        assert!(compatible(&wave, "02da-wave-2.4.0-fixture.bin"));
        assert!(!compatible(&wave, "02da-wave-2.4.01-fixture.bin"));
        let mut epmp = facts_for("ePMP AC", "4.6.2STA", "5.11.1");
        epmp.vendor = "cambium".into();
        assert!(compatible(&epmp, "ePMP-AC-v5.11.1.img"));
        assert!(!compatible(&epmp, "ePMP-AX-v5.11.1.img"));
    }

    #[test]
    fn release_order_and_filenames_distinguish_beta_rc_and_final() {
        let mut wave = facts_for("Wave-Nano", "3.4.4", "4.1.3 RC2");
        wave.vendor = "ubiquiti".into();
        assert!(compatible(&wave, "02da-wave-4.1.3-rc2-build.bin"));
        assert!(!compatible(&wave, "02da-wave-4.1.3-rc3-build.bin"));
        wave.running_version = "4.1.3".into();
        assert!(!compatible(&wave, "02da-wave-4.1.3-rc2-build.bin"));
        wave.running_version = "4.1.3-RC2".into();
        wave.target_version = "4.1.3".into();
        assert!(compatible(&wave, "02da-wave-4.1.3-build.bin"));
        assert!(!compatible(&wave, "02da-wave-4.1.3-rc2-build.bin"));

        let mut epmp = facts_for("ePMP AC", "5.10.4", "5.12.0-beta2");
        epmp.vendor = "cambium".into();
        assert!(compatible(&epmp, "ePMP-AC-v5.12.0-BETA.2.img"));
        epmp.running_version = "5.12.0-beta3".into();
        assert!(!compatible(&epmp, "ePMP-AC-v5.12.0-BETA.2.img"));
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
    fn canonical_version_accepts_dotted_and_rev_forms() {
        assert_eq!(
            canonical_version("1.15.1.55177").as_deref(),
            Some("1.15.1.55177")
        );
        assert_eq!(
            canonical_version("1.15.1 rev 55177").as_deref(),
            Some("1.15.1.55177")
        );
        assert_eq!(
            canonical_version("1.15.2 rev 55273").as_deref(),
            Some("1.15.2.55273")
        );
        assert_eq!(canonical_version("0.0.0.0").as_deref(), Some("0.0.0.0"));
    }

    #[test]
    fn canonical_version_rejects_non_canonical_forms() {
        for raw in [
            "",
            "unknown",
            "1.15.1",
            "1.15.1.55177.1",
            "01.15.1.55177",
            "1.15.1.055177",
            "1.15.1 rev 055177",
            " 1.15.1.55177",
            "1.15.1.55177 ",
            "1.15.1  rev  55177",
            "1.15 rev 55177",
            "1.15.1.55177 rev 1",
            "1.15.1 rev abc",
            "99999999999999999999.15.1.55177",
        ] {
            assert_eq!(canonical_version(raw), None, "input {raw:?}");
        }
    }

    #[test]
    fn rev_form_upgrade_is_eligible() {
        assert!(compatible(
            &facts("1.15.1 rev 55177", "1.15.2 rev 55273"),
            IMAGE_30X,
        ));
    }

    #[test]
    fn dotted_form_upgrade_is_eligible() {
        assert!(compatible(
            &facts("1.15.1.55177", "1.15.2.55273"),
            IMAGE_30X,
        ));
        assert!(compatible(
            &facts("1.15.1 rev 55177", "1.15.2.55273"),
            IMAGE_30X,
        ));
        assert!(compatible(
            &facts("1.15.1.55177", "1.15.2 rev 55273"),
            IMAGE_30X,
        ));
    }

    #[test]
    fn tna_302_uses_30x_image_family() {
        assert!(compatible(
            &facts_for("TNA-302", "1.15.1.55177", "1.15.2.55273"),
            IMAGE_30X,
        ));
        assert!(compatible(
            &facts_for("TNA-303X", "1.15.1 rev 55177", "1.15.2 rev 55273"),
            IMAGE_30X,
        ));
    }

    #[test]
    fn tna_303l_models_use_303l_image_family() {
        for model in ["TNA-303L", "TNA-303L-65"] {
            assert!(
                compatible(&facts_for(model, "1.15.1.8541", "1.15.2.8648"), IMAGE_303L,),
                "model {model}"
            );
            assert!(
                compatible(
                    &facts_for(model, "1.15.1 rev 8541", "1.15.2 rev 8648"),
                    IMAGE_303L,
                ),
                "model {model}"
            );
        }
    }

    #[test]
    fn preliminary_models_have_no_compatible_firmware_image() {
        const IMAGE_305: &str = "tna-305-1.15.1-r8706-20261209-squashfs-sysupgrade.bin";
        for (model, running, target) in [
            ("TNA-305A", "1.15.0.8638", "1.15.1.8706"),
            ("TNA-305X", "1.15.0.8638", "1.15.1.8706"),
            ("TNA-303L-65-LIB", "1.15.1.8541", "1.15.2.8648"),
        ] {
            let facts = facts_for(model, running, target);
            for image in [IMAGE_305, IMAGE_303L, IMAGE_30X] {
                // Manual and dispatch paths use `compatible`; auto and staging use the downgrade form.
                assert!(!compatible(&facts, image), "{model} {image}");
                assert!(
                    !compatible_with_downgrade(&facts, image, true),
                    "{model} {image}"
                );
                assert!(
                    !compatible_with_downgrade(&facts, image, false),
                    "{model} {image}"
                );
            }
        }
    }

    #[test]
    fn cross_family_images_are_rejected() {
        assert!(!compatible(
            &facts_for("TNA-303L", "1.15.1.8541", "1.15.2.8648"),
            IMAGE_30X,
        ));
        assert!(!compatible(
            &facts_for("TNA-303L-65", "1.15.1.8541", "1.15.2.8648"),
            IMAGE_30X,
        ));
        assert!(!compatible(
            &facts_for("TNA-301", "1.15.1.55177", "1.15.2.55273"),
            IMAGE_303L,
        ));
        assert!(!compatible(
            &facts_for("TNA-302", "1.15.1.55177", "1.15.2.55273"),
            IMAGE_303L,
        ));
    }

    #[test]
    fn unknown_model_and_rev_downgrade_are_rejected() {
        assert!(!compatible(
            &facts_for("TNA-305", "1.15.1.55177", "1.15.2.55273"),
            IMAGE_30X,
        ));
        assert!(!compatible(
            &facts_for("TNA-305", "1.15.1.8541", "1.15.2.8648"),
            IMAGE_303L,
        ));
        assert!(!compatible(
            &facts("1.15.2 rev 55273", "1.15.1 rev 55177"),
            "tna-30x-1.15.1-r55177-20261202-sysupgrade.bin",
        ));
        assert!(!compatible(
            &facts("1.15.2 rev 55273", "1.15.2 rev 55273"),
            IMAGE_30X,
        ));
    }

    #[test]
    fn explicit_downgrade_is_eligible_only_with_opt_in() {
        let image = "tna-30x-v1.15.1-r55177-20260728-tn-110-prs-squashfs-sysupgrade.bin";
        assert!(!compatible(&facts("1.15.2.55273", "1.15.1.55177"), image));
        assert!(compatible_with_downgrade(
            &facts("1.15.2.55273", "1.15.1.55177"),
            image,
            true,
        ));
        assert!(compatible_with_downgrade(
            &facts("1.15.2 rev 55273", "1.15.1 rev 55177"),
            image,
            true,
        ));
        assert!(!compatible_with_downgrade(
            &facts("1.15.2 rev 55273", "1.15.1 rev 55177"),
            image,
            false,
        ));
    }

    #[test]
    fn opt_in_still_rejects_same_version_cross_family_and_unknown_model() {
        let image = "tna-30x-v1.15.1-r55177-20260728-tn-110-prs-squashfs-sysupgrade.bin";
        assert!(!compatible_with_downgrade(
            &facts("1.15.2.55273", "1.15.2.55273"),
            "tna-30x-1.15.2-r55273-20260728-sysupgrade.bin",
            true,
        ));
        assert!(!compatible_with_downgrade(
            &facts_for("TNA-301", "1.15.2.55273", "1.15.1.55177"),
            "tna-303l-1.15.1-r55177-20260728-sysupgrade.bin",
            true,
        ));
        assert!(!compatible_with_downgrade(
            &facts_for("TNA-305", "1.15.2.55273", "1.15.1.55177"),
            image,
            true,
        ));
    }

    const IMAGE_TNS: &str = "tns-1.12.9-r54736-20260626-tns-100-squashfs-sysupgrade.bin";
    const RADIO_MODELS: [&str; 8] = [
        "TNA-301",
        "TNA-302",
        "TNA-303X",
        "TNA-303L",
        "TNA-303L-65",
        "TNA-303L-65-LIB",
        "TNA-305A",
        "TNA-305X",
    ];

    #[test]
    fn tns_100_accepts_only_its_exact_vendor_image() {
        let switch = facts_for("TNS-100", "1.12.8.54729", "1.12.9.54736");
        assert!(compatible(&switch, IMAGE_TNS));
        assert!(compatible(
            &facts_for("TNS-100", "1.12.8 rev 54729", "1.12.9 rev 54736"),
            IMAGE_TNS,
        ));
        for image in [
            "tns-1.12.9-r54737-20260626-tns-100-squashfs-sysupgrade.bin",
            "tns-1.12.9-r547360-20260626-tns-100-squashfs-sysupgrade.bin",
            "tns-1.12.8-r54736-20260626-tns-100-squashfs-sysupgrade.bin",
            "tns-1.12.9-r54736-20260626-tns-1000-squashfs-sysupgrade.bin",
            "tns-1.12.9-r54736-20260626-tns-200-squashfs-sysupgrade.bin",
            "tns-1.12.9-r54736-20260626-squashfs-sysupgrade.bin",
            "tns-1.12.9-r54736.bin",
            "tns-100-1.12.9-r54736.bin",
            "tns-1.12.9-r54736-20260626-tns-100-squashfs-sysupgrade.img",
        ] {
            assert!(!compatible(&switch, image), "{image}");
        }
    }

    #[test]
    fn tns_100_rejects_every_radio_image() {
        let switch = facts_for("TNS-100", "1.12.8.54729", "1.12.9.54736");
        for image in [
            "tna-30x-1.12.9-r54736-20260626-sysupgrade.bin",
            "tna-303l-1.12.9-r54736-20260626-sysupgrade.bin",
            "tna-305-1.12.9-r54736-20260626-squashfs-sysupgrade.bin",
            IMAGE_30X,
            IMAGE_303L,
        ] {
            assert!(!compatible(&switch, image), "{image}");
            assert!(!compatible_with_downgrade(&switch, image, true), "{image}");
        }
    }

    #[test]
    fn every_radio_rejects_the_tns_100_image() {
        for model in RADIO_MODELS {
            for (running, target) in [
                ("1.12.8.54729", "1.12.9.54736"),
                ("1.15.1.55177", "1.12.9.54736"),
            ] {
                let radio = facts_for(model, running, target);
                assert!(!compatible(&radio, IMAGE_TNS), "{model}");
                assert!(
                    !compatible_with_downgrade(&radio, IMAGE_TNS, true),
                    "{model}"
                );
            }
        }
    }

    #[test]
    fn tns_100_rejects_equal_and_unapproved_downgrade() {
        let back = "tns-1.12.8-r54729-20251121-tns-100-squashfs-sysupgrade.bin";
        let equal = facts_for("TNS-100", "1.12.9.54736", "1.12.9.54736");
        assert!(!compatible(&equal, IMAGE_TNS));
        assert!(!compatible_with_downgrade(&equal, IMAGE_TNS, true));
        let downgrade = facts_for("TNS-100", "1.12.9.54736", "1.12.8.54729");
        assert!(!compatible(&downgrade, back));
        assert!(!compatible_with_downgrade(&downgrade, back, false));
        // Bench two-hop return path needs the explicit downgrade allowance.
        assert!(compatible_with_downgrade(&downgrade, back, true));
        assert!(!compatible_with_downgrade(&downgrade, IMAGE_TNS, true));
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
