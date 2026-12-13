//! Fail-closed hardware identity resolution for Wave devices.
//!
//! Some firmware (for example real `Wave-AP-Micro`) reports
//! `identification.mac` and omits `identification.serialNumber`.
//! A non-empty serial wins; otherwise a valid unicast MAC is the
//! identity. Anything else resolves to `None` and the caller rejects.

/// Resolve the verified serial from the device-reported fields.
///
/// A non-empty trimmed `serial_number` wins and is returned trimmed.
/// Otherwise `mac` must parse as a real 6-byte MAC address; the result
/// is the canonical uppercase colon-separated form. Malformed,
/// all-zero, and multicast (including broadcast) MACs resolve to `None`.
pub(super) fn resolve_hardware_identity(
    serial_number: Option<&str>,
    mac: Option<&str>,
) -> Option<String> {
    if let Some(serial) = serial_number {
        let trimmed = serial.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let mac = mac?.trim();
    normalize_mac(mac)
}

fn normalize_mac(raw: &str) -> Option<String> {
    let hex: String = if raw.len() == 17 {
        let bytes = raw.as_bytes();
        let separator = bytes[2];
        if separator != b':' && separator != b'-' {
            return None;
        }
        let mut hex = String::with_capacity(12);
        for (index, byte) in bytes.iter().enumerate() {
            if index % 3 == 2 {
                if *byte != separator {
                    return None;
                }
            } else {
                hex.push(*byte as char);
            }
        }
        hex
    } else if raw.len() == 12 {
        raw.to_owned()
    } else {
        return None;
    };
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut octets = [0_u8; 6];
    for (index, slot) in octets.iter_mut().enumerate() {
        let pair = &hex[index * 2..index * 2 + 2];
        *slot = u8::from_str_radix(pair, 16).ok()?;
    }
    if octets == [0; 6] || octets[0] & 1 != 0 {
        return None;
    }
    Some(
        octets
            .iter()
            .map(|octet| format!("{octet:02X}"))
            .collect::<Vec<_>>()
            .join(":"),
    )
}

#[cfg(test)]
mod tests {
    use super::resolve_hardware_identity;

    #[test]
    fn serial_takes_precedence() {
        assert_eq!(
            resolve_hardware_identity(Some(" FIXTURE-SERIAL "), Some("ac:8b:a9:bf:c7:95")),
            Some("FIXTURE-SERIAL".to_owned())
        );
    }

    #[test]
    fn mac_fallback_normalizes_all_forms() {
        for raw in [
            "ac:8b:a9:bf:c7:95",
            "AC:8B:A9:BF:C7:95",
            "ac-8b-a9-bf-c7-95",
            "AC8BA9BFC795",
            "ac8ba9bfc795",
            " ac:8b:a9:bf:c7:95 ",
        ] {
            assert_eq!(
                resolve_hardware_identity(None, Some(raw)),
                Some("AC:8B:A9:BF:C7:95".to_owned()),
                "raw={raw}"
            );
            assert_eq!(
                resolve_hardware_identity(Some("  "), Some(raw)),
                Some("AC:8B:A9:BF:C7:95".to_owned()),
                "blank serial raw={raw}"
            );
        }
    }

    #[test]
    fn multicast_mac_rejects() {
        for mac in ["01:00:5e:00:00:01", "33:33:00:00:00:01"] {
            assert_eq!(
                resolve_hardware_identity(None, Some(mac)),
                None,
                "multicast mac={mac}"
            );
            assert_eq!(
                resolve_hardware_identity(Some(""), Some(mac)),
                None,
                "blank serial multicast mac={mac}"
            );
        }
    }

    #[test]
    fn missing_or_dummy_mac_rejects() {
        for mac in [
            None,
            Some(""),
            Some("  "),
            Some("00:00:00:00:00:00"),
            Some("000000000000"),
            Some("ff:ff:ff:ff:ff:ff"),
            Some("FFFFFFFFFFFF"),
            Some("not-a-mac"),
            Some("ac:8b:a9:bf:c7"),
            Some("ac:8b:a9:bf:c7:95:01"),
            Some("ac:8b:a9:bf:c7:9g"),
            Some("ac:8b-a9:bf-c7:95"),
            Some("ac8ba9bfc79"),
            Some("ac8ba9bfc7955"),
        ] {
            assert_eq!(resolve_hardware_identity(None, mac), None, "mac={mac:?}");
            assert_eq!(
                resolve_hardware_identity(Some(""), mac),
                None,
                "blank serial mac={mac:?}"
            );
        }
    }
}
