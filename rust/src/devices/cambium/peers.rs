use std::collections::HashSet;
use std::net::Ipv4Addr;

use crate::read_contract::AssociatedPeer;

use super::{Json, Value, string};

// The AP status capture confirms the first table. The second follows the Cambium MIB.
const TABLES: [(&str, &str, &str); 2] = [
    (
        "cambiumAPConnectedSTATable",
        "connectedSTAMAC",
        "connectedSTAIP",
    ),
    (
        "cambiumAPConnectedSTAListTable",
        "connectedSTAListMAC",
        "connectedSTAListIP",
    ),
];

pub(super) fn has_table(props: &Json) -> bool {
    TABLES.iter().any(|(name, _, _)| props.contains_key(*name))
}

pub(super) fn parse(props: &Json) -> Option<Vec<AssociatedPeer>> {
    let mut tables = TABLES
        .iter()
        .filter(|(name, _, _)| props.contains_key(*name));
    let &(name, mac_key, ip_key) = tables.next()?;
    if tables.next().is_some() {
        return None;
    }
    let mut macs = HashSet::new();
    let mut addresses = HashSet::new();
    let rows = props.get(name)?.as_array()?;
    if rows.len() > crate::read_contract::MAX_PEERS {
        return None;
    }
    rows.iter()
        .map(|row| {
            let row = row.as_object()?;
            let mac = unicast_mac(string(row, mac_key)?)?;
            if !macs.insert(mac.clone()) {
                return None;
            }
            let ipv4 = match row.get(ip_key) {
                None | Some(Value::Null) => None,
                Some(value) => {
                    let ip = value.as_str()?.trim().parse::<Ipv4Addr>().ok()?;
                    if ip.octets()[0] == 0
                        || ip.octets()[0] >= 224
                        || ip.is_loopback()
                        || ip.is_link_local()
                        || !addresses.insert(ip)
                    {
                        return None;
                    }
                    Some(ip.to_string())
                }
            };
            let model = string(row, "connectedSTAModelName")
                .or_else(|| string(row, "model"))
                .and_then(crate::read_contract::peer_text)
                .map(str::to_owned);
            Some(AssociatedPeer {
                mac,
                ipv4,
                model,
                firmware: None,
                system_name: None,
            })
        })
        .collect()
}

pub(super) fn wireless_mac(props: &Json) -> Option<String> {
    unicast_mac(string(props, "cambiumWirelessMACAddress")?)
}

fn unicast_mac(raw: &str) -> Option<String> {
    let mut octets = [0_u8; 6];
    let mut parts = raw.split(':');
    for octet in &mut octets {
        let part = parts.next()?;
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *octet = u8::from_str_radix(part, 16).ok()?;
    }
    (parts.next().is_none() && octets[0] & 1 == 0 && octets != [0; 6])
        .then(|| raw.to_ascii_lowercase())
}
