use serde_json::Value;

use crate::read_contract::{AssociatedPeer, peer_text};

#[cfg(feature = "bench")]
pub(super) fn print_identity_failure(reason: &str) {
    println!("rust-peer-poll: identity_check_failed={reason}");
}

#[cfg(not(feature = "bench"))]
pub(super) fn print_identity_failure(_reason: &str) {}

#[cfg(feature = "bench")]
pub(super) fn print_peer_structure(
    document: &Value,
    pinned_mac: Option<&str>,
    pinned_serial: Option<&str>,
) {
    if std::env::var_os("SIXTYOPS_RUST_PEER_POLL_BENCH").is_some() {
        println!(
            "rust-peer-poll: structural_example={}",
            peer_structure(document, pinned_mac, pinned_serial)
        );
    }
}

#[cfg(feature = "bench")]
pub(super) fn peer_structure(
    document: &Value,
    pinned_mac: Option<&str>,
    pinned_serial: Option<&str>,
) -> String {
    let peers = document
        .get("wireless")
        .and_then(|wireless| wireless.get("peers"))
        .and_then(Value::as_array);
    peers.map_or_else(
        || "{\"wireless\":{\"peers\":null}}".to_owned(),
        |peers| {
            let rows = peers
                .iter()
                .map(|peer| peer_structure_row(peer, pinned_mac, pinned_serial))
                .collect::<Vec<_>>()
                .join(",");
            format!("{{\"wireless\":{{\"peers\":[{rows}]}}}}")
        },
    )
}

#[cfg(feature = "bench")]
fn peer_structure_row(
    peer: &Value,
    pinned_mac: Option<&str>,
    pinned_serial: Option<&str>,
) -> String {
    let Some(object) = peer.as_object() else {
        return "{}".to_owned();
    };
    let mut fields = serde_json::Map::new();
    for key in [
        "mac",
        "ipv4",
        "ipv6",
        "model",
        "model_id",
        "system_name",
        "fw",
    ] {
        let class = object
            .get(key)
            .map_or_else(|| Value::String("absent".to_owned()), peer_value_class);
        fields.insert(key.to_owned(), class);
    }
    if let Some(pinned_mac) = pinned_mac {
        let relation = object
            .get("mac")
            .and_then(Value::as_str)
            .map_or("different", |mac| mac_relation(pinned_mac, mac));
        fields.insert(
            "pinned_mac_relation".to_owned(),
            Value::String(relation.to_owned()),
        );
    }
    if let Some(serial) = pinned_serial {
        let relation = object
            .values()
            .filter_map(Value::as_str)
            .any(|value| value == serial);
        fields.insert(
            "pinned_serial_relation".to_owned(),
            Value::String(if relation { "equal" } else { "different" }.to_owned()),
        );
    }
    serde_json::to_string(&Value::Object(fields)).unwrap_or_else(|_| "{}".to_owned())
}

#[cfg(feature = "bench")]
fn peer_value_class(value: &Value) -> Value {
    let class = match value {
        Value::Null => "null".to_owned(),
        Value::String(value) if value.is_empty() => "empty".to_owned(),
        Value::String(value) => {
            let hex_case = if value
                .bytes()
                .any(|byte| byte.is_ascii_hexdigit() && byte.is_ascii_alphabetic())
            {
                let lower = value.bytes().filter(u8::is_ascii_lowercase).count();
                let upper = value.bytes().filter(u8::is_ascii_uppercase).count();
                match (lower > 0, upper > 0) {
                    (true, true) => "mixed",
                    (true, false) => "lower",
                    (false, true) => "upper",
                    _ => "none",
                }
            } else {
                "none"
            };
            let separator = [
                (':', "colon"),
                ('-', "hyphen"),
                ('.', "dot"),
                ('_', "underscore"),
            ]
            .into_iter()
            .find_map(|(ch, name)| value.contains(ch).then_some(name))
            .unwrap_or("none");
            format!(
                "string:length={},hex_case={},separator={}",
                value.len(),
                hex_case,
                separator
            )
        }
        Value::Array(_) => "array".to_owned(),
        Value::Object(_) => "object".to_owned(),
        Value::Bool(_) => "boolean".to_owned(),
        Value::Number(_) => "number".to_owned(),
    };
    Value::String(class)
}

#[cfg(feature = "bench")]
pub(super) fn mac_relation(pinned: &str, peer: &str) -> &'static str {
    if pinned == peer {
        return "equal";
    }
    let normalize = |raw: &str| {
        raw.chars()
            .filter(char::is_ascii_hexdigit)
            .map(|ch| ch.to_ascii_lowercase())
            .collect::<String>()
    };
    let left = normalize(pinned);
    let right = normalize(peer);
    if left.len() == 12 && left == right {
        return "equal_after_normalize";
    }
    if left.len() == 12
        && right.len() == 12
        && left[..10] == right[..10]
        && let (Ok(a), Ok(b)) = (
            u8::from_str_radix(&left[10..], 16),
            u8::from_str_radix(&right[10..], 16),
        )
    {
        return match i16::from(b) - i16::from(a) {
            1 => "last_octet_offset=1",
            -1 => "last_octet_offset=-1",
            _ => "different",
        };
    }
    "different"
}

pub(super) fn parse_peers(document: &Value) -> Option<Vec<AssociatedPeer>> {
    let peers = document.get("wireless")?.get("peers")?.as_array()?;
    Some(
        peers
            .iter()
            .take(crate::read_contract::MAX_PEERS)
            .map(|peer| AssociatedPeer {
                mac: peer
                    .get("mac")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                ipv4: peer.get("ipv4").and_then(Value::as_str).map(str::to_owned),
                model: peer
                    .get("model")
                    .and_then(Value::as_str)
                    .and_then(peer_text)
                    .map(str::to_owned),
                firmware: peer
                    .get("fw")
                    .and_then(Value::as_str)
                    .and_then(peer_text)
                    .map(super::normalize_firmux),
                system_name: peer
                    .get("system_name")
                    .and_then(Value::as_str)
                    .and_then(peer_text)
                    .map(str::to_owned),
            })
            .collect(),
    )
}

pub(super) fn normalize_mac(raw: &str) -> Option<String> {
    let octets = raw.split(':').collect::<Vec<_>>();
    (octets.len() == 6
        && octets
            .iter()
            .all(|octet| octet.len() == 2 && octet.bytes().all(|byte| byte.is_ascii_hexdigit())))
    .then(|| raw.to_ascii_lowercase())
}
