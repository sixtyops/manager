//! Best-effort connected-station discovery for Wave APs.
//!
//! Only explicit wireless station or peer tables are read. Bridge and
//! ARP tables are never used as a peer source. Every failure returns
//! `None`, except an expired session (`401`), which propagates so the
//! caller retries the session and still logs out cleanly.

use std::collections::HashMap;
use std::net::Ipv4Addr;

use reqwest::header::HeaderValue;
use serde_json::Value;

use crate::read_contract::{AssociatedPeer, ReadError};

use super::Reader;
use super::diag::json_key_summary;
use super::identity::normalize_unicast_mac;
use super::{Result, TOKEN};

use crate::read_contract::MAX_PEERS;

/// Parse a recognized wireless stations table from a Wave payload.
///
/// Returns `Some(peers)` when a recognized stations array is present,
/// even if every row is invalid or the array is empty. Returns `None`
/// when no recognized stations table is present.
fn parse_table(
    bytes: &[u8],
    self_mac: Option<&str>,
    endpoint: &'static str,
) -> Option<Vec<AssociatedPeer>> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let self_mac = self_mac.and_then(normalize_unicast_mac);
    let mut found = false;
    let mut rows: Vec<&Value> = Vec::new();
    gather(&value, &mut rows, &mut found, 0);
    if !found {
        return None;
    }
    let mut invalid_identity = 0_usize;
    let mut self_rows = 0_usize;
    let mut peers: Vec<AssociatedPeer> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for row in &rows {
        let Some(peer) = station(row) else {
            invalid_identity += 1;
            continue;
        };
        if self_mac.as_deref() == Some(peer.mac.as_str()) {
            self_rows += 1;
            continue;
        }
        if let Some(&slot) = index.get(&peer.mac) {
            if peers[slot].ipv4.is_none() {
                peers[slot].ipv4 = peer.ipv4;
            }
        } else {
            if peers.len() >= MAX_PEERS {
                break;
            }
            index.insert(peer.mac.clone(), peers.len());
            peers.push(peer);
        }
    }
    if peers.is_empty() {
        tracing::info!(
            endpoint,
            station_rows = rows.len(),
            invalid_identity,
            self_rows,
            first_row = %super::diag::station_summary(rows.first().copied()),
            "ubiquiti.no_valid_stations"
        );
    }
    Some(peers)
}

/// Fetch connected stations for an AP. First reuse the already fetched
/// device payload. Then try `statistics`, then `interfaces`. A `401`
/// returns session-expired instead of a best-effort `None`.
pub(super) async fn fetch(
    reader: &Reader<'_>,
    token: &HeaderValue,
    device_bytes: &[u8],
    self_mac: Option<&str>,
) -> Result<Option<Vec<AssociatedPeer>>> {
    if let Some(peers) = parse_table(device_bytes, self_mac, "device") {
        return Ok(Some(peers));
    }
    for (endpoint, path) in [("statistics", "/statistics"), ("interfaces", "/interfaces")] {
        match probe(reader, token, endpoint, path, self_mac).await? {
            Probe::Peers(peers) => {
                tracing::info!(
                    endpoint = endpoint,
                    parsed_peers = peers.len(),
                    "ubiquiti.peers_probed"
                );
                return Ok(Some(peers));
            }
            Probe::Miss(status, keys) => {
                tracing::info!(endpoint = endpoint, status = status, keys = %keys, "ubiquiti.peers_probed");
            }
        }
    }
    Ok(None)
}

enum Probe {
    Peers(Vec<AssociatedPeer>),
    Miss(u16, String),
}

async fn probe(
    reader: &Reader<'_>,
    token: &HeaderValue,
    endpoint: &'static str,
    path: &str,
    self_mac: Option<&str>,
) -> Result<Probe> {
    let request = reader
        .client
        .get(reader.url(path))
        .header(TOKEN, token.clone());
    let Ok(response) = reader.send(request).await else {
        return Ok(Probe::Miss(0, String::new()));
    };
    let status = response.status().as_u16();
    if status == 401 {
        return Err(ReadError::SessionExpired.into());
    }
    let bytes = Reader::body(response, reader.work_deadline)
        .await
        .unwrap_or_default();
    if status == 200
        && let Some(peers) = parse_table(&bytes, self_mac, endpoint)
    {
        return Ok(Probe::Peers(peers));
    }
    Ok(Probe::Miss(status, json_key_summary(&bytes)))
}

fn gather<'a>(value: &'a Value, rows: &mut Vec<&'a Value>, found: &mut bool, depth: usize) {
    if depth >= 4 {
        return;
    }
    match value {
        Value::Object(map) => {
            push_array(map.get("stations"), rows, found);
            push_array(map.get("peers"), rows, found);
            if let Some(wireless) = map.get("wireless").and_then(Value::as_object) {
                push_array(wireless.get("stations"), rows, found);
                push_array(wireless.get("peers"), rows, found);
                push_interfaces(wireless.get("interfaces"), rows, found, depth);
            }
            push_interfaces(map.get("interfaces"), rows, found, depth);
        }
        Value::Array(items) => {
            for item in items {
                gather(item, rows, found, depth + 1);
            }
        }
        _ => {}
    }
}

fn push_interfaces<'a>(
    value: Option<&'a Value>,
    rows: &mut Vec<&'a Value>,
    found: &mut bool,
    depth: usize,
) {
    if depth >= 4 {
        return;
    }
    let Some(items) = value.and_then(Value::as_array) else {
        return;
    };
    for item in items {
        let Some(map) = item.as_object() else {
            continue;
        };
        push_array(map.get("stations"), rows, found);
        push_array(map.get("peers"), rows, found);
        if let Some(wireless) = map.get("wireless").and_then(Value::as_object) {
            push_array(wireless.get("stations"), rows, found);
            push_array(wireless.get("peers"), rows, found);
        }
        push_interfaces(map.get("interfaces"), rows, found, depth + 1);
    }
}

fn push_array<'a>(value: Option<&'a Value>, rows: &mut Vec<&'a Value>, found: &mut bool) {
    let Some(items) = value.and_then(Value::as_array) else {
        return;
    };
    *found = true;
    rows.extend(items.iter());
}

fn station(row: &Value) -> Option<AssociatedPeer> {
    // Keep the management address paired with the identity that reported it.
    let (mac, ipv4) = if let Some(raw) = row.pointer("/common/identification/mac") {
        let mac = normalize_unicast_mac(raw.as_str()?)?;
        if let Some(other) = station_mac(row)
            && normalize_unicast_mac(&other)? != mac
        {
            return None;
        }
        let ip = row
            .pointer("/common/mgmtIp")
            .and_then(Value::as_str)
            .and_then(parse_ipv4);
        (mac, ip)
    } else {
        (
            normalize_unicast_mac(&station_mac(row)?)?,
            station_ipv4(row),
        )
    };
    let identity = row.pointer("/common/identification").unwrap_or(row);
    let hint = |key: &str| {
        identity
            .get(key)?
            .as_str()
            .and_then(crate::read_contract::peer_text)
            .map(str::to_owned)
    };
    Some(AssociatedPeer {
        mac,
        ipv4: ipv4.map(|ip| ip.to_string()),
        model: hint("model"),
        firmware: hint("firmwareVersion"),
        system_name: hint("hostname"),
    })
}

fn station_mac(row: &Value) -> Option<String> {
    let direct = ["mac", "macAddress", "mac_address"];
    for key in direct {
        if let Some(value) = row.get(key).and_then(Value::as_str) {
            return Some(value.to_owned());
        }
    }
    if let Some(remote) = row.get("remote") {
        for key in ["mac", "macAddress"] {
            if let Some(value) = remote.get(key).and_then(Value::as_str) {
                return Some(value.to_owned());
            }
        }
    }
    row.get("identification")?
        .get("mac")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn station_ipv4(row: &Value) -> Option<Ipv4Addr> {
    for key in ["ipv4", "ip", "ipAddress", "lastIp"] {
        if let Some(ip) = row.get(key).and_then(Value::as_str).and_then(parse_ipv4) {
            return Some(ip);
        }
    }
    if let Some(ip) = ip_addresses_first(row) {
        return Some(ip);
    }
    let remote = row.get("remote")?;
    for key in ["ipAddress", "ip", "ipv4", "lastIp"] {
        if let Some(ip) = remote.get(key).and_then(Value::as_str).and_then(parse_ipv4) {
            return Some(ip);
        }
    }
    ip_addresses_first(remote)
}

fn ip_addresses_first(value: &Value) -> Option<Ipv4Addr> {
    value
        .get("ipAddresses")?
        .as_array()?
        .first()?
        .as_str()
        .and_then(parse_ipv4)
}

fn parse_ipv4(raw: &str) -> Option<Ipv4Addr> {
    let raw = raw.trim();
    match raw.split_once('/') {
        Some((ip, prefix)) => {
            if prefix.contains('/') {
                return None;
            }
            let prefix: u32 = prefix.trim().parse().ok()?;
            if prefix > 32 {
                return None;
            }
            ip.trim().parse().ok()
        }
        None => raw.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::{AssociatedPeer, parse_ipv4};

    fn parse(bytes: &[u8], self_mac: Option<&str>) -> Option<Vec<AssociatedPeer>> {
        super::parse_table(bytes, self_mac, "statistics")
    }

    fn macs(bytes: &[u8]) -> Vec<(String, Option<String>)> {
        parse(bytes, None)
            .expect("recognized stations table")
            .into_iter()
            .map(|peer| (peer.mac, peer.ipv4))
            .collect()
    }

    #[test]
    fn parses_wireless_stations_and_remote_ip() {
        let bytes = br#"{"wireless":{"stations":[
            {"mac":"ac:8b:a9:bf:c7:96","remote":{"ipAddress":"192.0.2.50"}},
            {"macAddress":"AC8BA9BFC797","ipAddress":"192.0.2.51"}
        ]}}"#;
        assert_eq!(
            macs(bytes),
            vec![
                (
                    "AC:8B:A9:BF:C7:96".to_string(),
                    Some("192.0.2.50".to_string())
                ),
                (
                    "AC:8B:A9:BF:C7:97".to_string(),
                    Some("192.0.2.51".to_string())
                ),
            ]
        );
    }

    #[test]
    fn parses_wireless_peers_top_level_stations_and_interfaces() {
        assert_eq!(
            macs(br#"{"wireless":{"peers":[{"mac":"ac:8b:a9:bf:c7:96","ipv4":"192.0.2.50"}]}}"#),
            vec![(
                "AC:8B:A9:BF:C7:96".to_string(),
                Some("192.0.2.50".to_string())
            )]
        );
        assert_eq!(
            macs(br#"{"stations":[{"mac":"ac:8b:a9:bf:c7:96","lastIp":"192.0.2.50"}]}"#),
            vec![(
                "AC:8B:A9:BF:C7:96".to_string(),
                Some("192.0.2.50".to_string())
            )]
        );
        assert_eq!(
            macs(br#"{"interfaces":[{"wireless":{"stations":[{"mac":"ac:8b:a9:bf:c7:96","ip":"192.0.2.50/24"}]}}]}"#),
            vec![("AC:8B:A9:BF:C7:96".to_string(), Some("192.0.2.50".to_string()))]
        );
        assert_eq!(
            macs(br#"{"interfaces":[{"stations":[{"remote":{"mac":"ac:8b:a9:bf:c7:96","ipAddresses":["192.0.2.50"]}}]}]}"#),
            vec![("AC:8B:A9:BF:C7:96".to_string(), Some("192.0.2.50".to_string()))]
        );
    }

    #[test]
    fn reads_display_hints_from_the_station_identity() {
        let peers = parse(
            br#"{"stations":[{"common":{"identification":{
            "mac":"02:00:00:00:00:01","model":"Wave-Nano",
            "firmwareVersion":"3.3.0","hostname":" roof "
        }}}]}"#,
            None,
        )
        .unwrap();
        assert_eq!(peers[0].model.as_deref(), Some("Wave-Nano"));
        assert_eq!(peers[0].firmware.as_deref(), Some("3.3.0"));
        assert_eq!(peers[0].system_name.as_deref(), Some("roof"));
    }

    #[test]
    fn common_identity_rejects_conflicts_and_never_borrows_an_address() {
        let rows = br#"{"wireless":{"peers":[
            {"mac":"02:00:00:00:00:01","common":{"identification":{"mac":"02:00:00:00:00:02"},"mgmtIp":"192.0.2.1"}},
            {"common":{"identification":{"mac":"00:00:00:00:00:00"},"mgmtIp":"192.0.2.2"}},
            {"common":{"mgmtIp":"192.0.2.3"}},
            {"ip":"192.0.2.4","common":{"identification":{"mac":"02:00:00:00:00:04"},"mgmtIp":"bad"}}
        ]}}"#;
        assert_eq!(macs(rows), vec![("02:00:00:00:00:04".to_owned(), None)]);
    }

    #[test]
    fn parses_top_level_arrays_from_statistics_and_interfaces() {
        assert_eq!(
            macs(br#"[{"wireless":{"stations":[{"mac":"ac:8b:a9:bf:c7:96","remote":{"lastIp":"192.0.2.50"}}]}}]"#),
            vec![("AC:8B:A9:BF:C7:96".to_string(), Some("192.0.2.50".to_string()))]
        );
        assert_eq!(
            macs(br#"[{"interfaces":[{"wireless":{"stations":[{"identification":{"mac":"ac:8b:a9:bf:c7:96"},"ipv4":"192.0.2.50"}]}}]}]"#),
            vec![("AC:8B:A9:BF:C7:96".to_string(), Some("192.0.2.50".to_string()))]
        );
    }

    #[test]
    fn station_without_ipv4_keeps_none() {
        assert_eq!(
            macs(br#"{"stations":[{"mac":"ac:8b:a9:bf:c7:96"},{"mac":"ac:8b:a9:bf:c7:97","ip":"not-an-ip"}]}"#),
            vec![
                ("AC:8B:A9:BF:C7:96".to_string(), None),
                ("AC:8B:A9:BF:C7:97".to_string(), None),
            ]
        );
    }

    #[test]
    fn rejects_invalid_station_macs() {
        let peers = macs(
            br#"{"stations":[
                {"mac":"not-a-mac"},
                {"mac":"00:00:00:00:00:00"},
                {"mac":"01:00:5e:00:00:01"},
                {"mac":"ff:ff:ff:ff:ff:ff"},
                {"mac":"ac:8b:a9:bf:c7:96"}
            ]}"#,
        );
        assert_eq!(peers, vec![("AC:8B:A9:BF:C7:96".to_string(), None)]);
    }

    #[test]
    fn deduplicates_preferring_ipv4() {
        let peers = macs(
            br#"{"stations":[
                {"mac":"ac:8b:a9:bf:c7:96"},
                {"mac":"AC:8B:A9:BF:C7:96","ip":"192.0.2.50"},
                {"mac":"ac8ba9bfc796","ip":"192.0.2.99"}
            ]}"#,
        );
        assert_eq!(
            peers,
            vec![(
                "AC:8B:A9:BF:C7:96".to_string(),
                Some("192.0.2.50".to_string())
            )]
        );
    }

    #[test]
    fn empty_stations_array_is_some_and_missing_table_is_none() {
        assert!(matches!(parse(br#"{"stations":[]}"#, None), Some(p) if p.is_empty()));
        assert!(matches!(
            parse(br#"{"wireless":{"stations":[]}}"#, None),
            Some(p) if p.is_empty()
        ));
        assert!(
            parse(
                br#"{"bridge":[{"mac":"ac:8b:a9:bf:c7:96","ip":"192.0.2.50"}]}"#,
                None
            )
            .is_none()
        );
        assert!(
            parse(
                br#"{"arp":[{"mac":"ac:8b:a9:bf:c7:96","ip":"192.0.2.50"}]}"#,
                None
            )
            .is_none()
        );
        assert!(parse(br#"{"identification":{"mac":"ac:8b:a9:bf:c7:95"}}"#, None).is_none());
        assert!(parse(b"not json", None).is_none());
        assert!(parse(br#"{"stations":{}}"#, None).is_none());
    }

    #[test]
    fn top_level_interface_array_without_stations_is_none() {
        let bytes = br#"[{"id":"eth0","identification":{"mac":"ac:8b:a9:bf:c7:95"},"ipAddress":"100.66.52.245"}]"#;
        assert!(parse(bytes, None).is_none());
        assert!(parse(br#"[{"mac":"ac:8b:a9:bf:c7:96","ip":"192.0.2.50"}]"#, None).is_none());
    }

    #[test]
    fn skips_station_matching_self_mac() {
        let bytes = br#"{"stations":[
            {"mac":"ac:8b:a9:bf:c7:95","ip":"192.0.2.1"},
            {"mac":"ac:8b:a9:bf:c7:96","ip":"192.0.2.50"}
        ]}"#;
        let peers = parse(bytes, Some("ac:8b:a9:bf:c7:95")).expect("recognized stations table");
        assert_eq!(
            peers
                .iter()
                .map(|peer| peer.mac.as_str())
                .collect::<Vec<_>>(),
            vec!["AC:8B:A9:BF:C7:96"]
        );
        let only_self = parse(
            br#"{"stations":[{"mac":"AC8BA9BFC795","ip":"192.0.2.1"}]}"#,
            Some("AC:8B:A9:BF:C7:95"),
        )
        .expect("recognized stations table");
        assert!(only_self.is_empty());
    }

    #[test]
    fn parse_ipv4_rejects_invalid_cidr() {
        assert_eq!(parse_ipv4("192.0.2.1/99"), None);
        assert_eq!(parse_ipv4("192.0.2.1/abc"), None);
        assert_eq!(parse_ipv4("192.0.2.1/24/extra"), None);
        assert_eq!(parse_ipv4("192.0.2.1/"), None);
        assert_eq!(parse_ipv4("192.0.2.1/-1"), None);
        assert!(parse_ipv4("192.0.2.1/0").is_some());
        assert!(parse_ipv4("192.0.2.1/24").is_some());
        assert!(parse_ipv4("192.0.2.1/32").is_some());
        assert!(parse_ipv4("192.0.2.1").is_some());
        assert_eq!(
            macs(br#"{"stations":[{"mac":"ac:8b:a9:bf:c7:96","ip":"192.0.2.1/99"}]}"#),
            vec![("AC:8B:A9:BF:C7:96".to_string(), None)]
        );
    }

    #[test]
    fn caps_peers_at_limit() {
        use std::fmt::Write as _;

        let mut rows = String::from(r#"{"stations":["#);
        for index in 0..600_u32 {
            if index > 0 {
                rows.push(',');
            }
            let _ = write!(
                rows,
                r#"{{"mac":"ac:8b:a9:bf:{:02x}:{:02x}"}}"#,
                index >> 8,
                index & 0xff
            );
        }
        rows.push_str("]}");
        let peers = parse(rows.as_bytes(), None).expect("recognized stations table");
        assert_eq!(peers.len(), 512);
    }
}
