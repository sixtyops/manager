use std::{collections::HashMap, future::Future, net::IpAddr};

use tokio::time::Instant;

use crate::{
    bootstrap::inventory::{Inventory, poll_targets::PollDevice},
    read_contract::{AssociatedPeer, ReadError, ReadOutcome},
};

use super::is_unicast_peer_address;
use crate::bootstrap::inventory::observation::ObservationError;
#[cfg(feature = "bench")]
use crate::read_contract::Identity;

pub(super) async fn reconcile_ap_peers<F, Fut>(
    inventory: &Inventory,
    ap: &PollDevice,
    peers: &[AssociatedPeer],
    deadline: Instant,
    mut read_peer: F,
) -> Result<(), ObservationError>
where
    F: FnMut(PollDevice, Instant) -> Fut,
    Fut: Future<Output = Result<ReadOutcome, ReadError>>,
{
    #[cfg(feature = "bench")]
    let mut skipped = HashMap::<String, usize>::new();
    #[cfg(feature = "bench")]
    let mut details = Vec::<String>::new();
    #[cfg(feature = "bench")]
    let mut record = |reason: &str| *skipped.entry(reason.to_owned()).or_default() += 1;
    let peer_counts = count_peer_macs(peers);
    for peer in peers {
        let Some(address) = peer
            .ipv4
            .as_deref()
            .and_then(|value| value.parse::<IpAddr>().ok())
            .filter(|address| is_unicast_peer_address(*address))
        else {
            #[cfg(feature = "bench")]
            record("no_ipv4");
            continue;
        };
        let Some(mac) = normalize_mac(&peer.mac) else {
            #[cfg(feature = "bench")]
            record("bad_mac");
            continue;
        };
        if peer_counts.get(&mac) != Some(&1) {
            #[cfg(feature = "bench")]
            record("duplicate_mac");
            continue;
        }
        let candidates = inventory.cpe_candidates_by_radio_mac(&mac).await?;
        let [candidate] = candidates.as_slice() else {
            #[cfg(feature = "bench")]
            {
                record("candidate_count");
                details.push(format!("candidate_count={}", candidates.len()));
            }
            continue;
        };
        let Some(serial) = candidate.verified_serial.as_deref() else {
            #[cfg(feature = "bench")]
            record("no_verified_serial");
            continue;
        };
        let candidate = (*candidate).clone();
        if !inventory
            .destination_is_available(&address.to_string(), candidate.id)
            .await?
        {
            #[cfg(feature = "bench")]
            record("destination_unavailable");
            continue;
        }
        let target = candidate.at_ip(address.to_string());
        let read_result = read_peer(target, deadline).await;
        let Ok(ReadOutcome::Verified {
            identity,
            observed_at: cpe_observed_at,
        }) = read_result
        else {
            #[cfg(feature = "bench")]
            {
                let kind = match read_result {
                    Err(error) => error.to_string(),
                    Ok(ReadOutcome::TrustPending(_)) => "trust_pending".to_owned(),
                    Ok(ReadOutcome::Verified { .. }) => unreachable!(),
                };
                details.push(format!("read_peer_error_kind={kind}"));
                record("read_peer");
            }
            continue;
        };
        if !identity_confirms_peer(&identity, serial, &mac) {
            #[cfg(feature = "bench")]
            record_peer_identity_mismatch(&identity, serial, &mac, &mut record, &mut details);
            continue;
        }
        inventory
            .commit_cpe_move(
                &ap.fence(),
                &candidate.fence(),
                serial,
                &mac,
                address,
                cpe_observed_at.as_second(),
            )
            .await?;
    }
    #[cfg(feature = "bench")]
    {
        drop(record);
        for (reason, count) in skipped {
            println!("rust-peer-poll: skip_reason={reason} count={count}");
        }
        for detail in details {
            println!("rust-peer-poll: diagnostic {detail}");
        }
    }
    Ok(())
}

fn count_peer_macs(peers: &[AssociatedPeer]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for peer in peers {
        if let Some(mac) = normalize_mac(&peer.mac) {
            *counts.entry(mac).or_insert(0_usize) += 1;
        }
    }
    counts
}

#[cfg(feature = "bench")]
fn record_peer_identity_mismatch(
    identity: &Identity,
    serial: &str,
    mac: &str,
    record: &mut impl FnMut(&str),
    details: &mut Vec<String>,
) {
    record("identity_confirms_peer");
    let serial_matches = identity.serial == serial;
    let mac_relation = identity
        .interface_macs
        .iter()
        .map(|value| mac_relation(value, mac))
        .find(|relation| relation == "equal_after_normalize")
        .unwrap_or_else(|| {
            identity
                .interface_macs
                .first()
                .map_or_else(|| "different".to_owned(), |value| mac_relation(value, mac))
        });
    details.push(format!(
        "identity_serial={} identity_mac={mac_relation}",
        if serial_matches {
            "matched"
        } else {
            "different"
        }
    ));
}

#[cfg(feature = "bench")]
pub(super) fn mac_relation(actual: &str, expected: &str) -> String {
    let normalize = |raw: &str| {
        raw.chars()
            .filter(char::is_ascii_hexdigit)
            .map(|ch| ch.to_ascii_lowercase())
            .collect::<String>()
    };
    let left = normalize(actual);
    let right = normalize(expected);
    if left.len() == 12 && left == right {
        return "equal_after_normalize".to_owned();
    }
    if left.len() == 12
        && right.len() == 12
        && left[..10] == right[..10]
        && let (Ok(a), Ok(b)) = (
            u8::from_str_radix(&left[10..], 16),
            u8::from_str_radix(&right[10..], 16),
        )
    {
        let offset = i16::from(b) - i16::from(a);
        if offset != 0 {
            return format!("last_octet_offset={offset}");
        }
    }
    "different".to_owned()
}

#[cfg(all(test, feature = "bench"))]
#[test]
fn bench_mac_relation_redacts_values_and_classifies_normalized_addresses() {
    assert_eq!(
        mac_relation("AA:BB:CC:DD:EE:10", "aa-bb-cc-dd-ee-10"),
        "equal_after_normalize"
    );
    assert_eq!(
        mac_relation("aa:bb:cc:dd:ee:10", "aa:bb:cc:dd:ee:17"),
        "last_octet_offset=7"
    );
    assert_eq!(
        mac_relation("aa:bb:cc:dd:ee:10", "00:11:22:33:44:55"),
        "different"
    );
}

pub(super) fn normalize_mac(raw: &str) -> Option<String> {
    let octets = raw.split(':').collect::<Vec<_>>();
    (octets.len() == 6
        && octets
            .iter()
            .all(|octet| octet.len() == 2 && octet.bytes().all(|byte| byte.is_ascii_hexdigit())))
    .then(|| raw.to_ascii_lowercase())
}

pub(super) fn identity_confirms_peer(
    identity: &crate::read_contract::Identity,
    serial: &str,
    mac: &str,
) -> bool {
    identity.serial == serial
        && identity
            .interface_macs
            .iter()
            .any(|value| normalize_mac(value).as_deref() == Some(mac))
}
