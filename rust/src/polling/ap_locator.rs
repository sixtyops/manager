//! Rediscover a missing parent AP from addresses a connected CPE reports.

use std::{future::Future, net::IpAddr};

use tokio::time::Instant;

use crate::{
    bootstrap::inventory::{Inventory, observation::ObservationError, poll_targets::PollDevice},
    read_contract::{AssociatedPeer, ReadError, ReadOutcome, Role},
};

use super::{is_unicast_peer_address, peers::reconcile_committed_ap_peers};

const MAX_AP_LOCATE_CANDIDATES: usize = 4;

/// Route peers from a verified, committed poll: AP polls reconcile their
/// CPE peers, and CPE polls try to relocate a missing parent AP.
pub(super) async fn reconcile_verified_peers(
    inventory: &Inventory,
    device: &PollDevice,
    id: i64,
    revision: i64,
    peers: Option<&[AssociatedPeer]>,
    verified_is_ap: bool,
    deadline: Instant,
) -> Result<(), ObservationError> {
    let Some(peers) = peers else {
        return Ok(());
    };
    if device.is_ap() || verified_is_ap {
        reconcile_committed_ap_peers(inventory, device, id, revision, peers, deadline).await
    } else if device.is_cpe()
        && let Some(ap_id) = device.parent_device_id
        && !peers.is_empty()
    {
        locate_missing_ap_from_cpe(
            inventory,
            device,
            ap_id,
            peers,
            deadline,
            |target, deadline| async move { super::read(inventory, &target, deadline).await },
        )
        .await?;
        Ok(())
    } else {
        Ok(())
    }
}

/// Probe candidate AP addresses a verified CPE reported. Returns true only
/// when a candidate verified as the saved AP and its move committed.
///
/// A healthy, unpinned, or serial-less AP returns false before any probe.
pub(super) async fn locate_missing_ap_from_cpe<F, Fut>(
    inventory: &Inventory,
    cpe: &PollDevice,
    ap_id: i64,
    peers: &[AssociatedPeer],
    deadline: Instant,
    mut read_fn: F,
) -> Result<bool, ObservationError>
where
    F: FnMut(PollDevice, Instant) -> Fut,
    Fut: Future<Output = Result<ReadOutcome, ReadError>>,
{
    let Some(ap) = inventory.missing_parent_ap(ap_id).await? else {
        return Ok(false);
    };
    let Some(serial) = ap.verified_serial.as_deref() else {
        return Ok(false);
    };
    let mut probed = 0_usize;
    for candidate in candidate_addresses(peers, &ap.ip) {
        if probed >= MAX_AP_LOCATE_CANDIDATES || Instant::now() >= deadline {
            break;
        }
        if !inventory
            .destination_is_available(&candidate.to_string(), ap.id)
            .await?
        {
            continue;
        }
        probed += 1;
        let target = ap.at_ip(candidate.to_string());
        let Ok(ReadOutcome::Verified {
            identity,
            observed_at,
        }) = read_fn(target, deadline).await
        else {
            continue;
        };
        if identity.role != Role::Ap
            || identity.serial.is_empty()
            || identity.serial != serial
            || !identity.model.eq_ignore_ascii_case(&ap.model)
        {
            continue;
        }
        let moved = inventory
            .commit_ap_move(
                &ap.fence(),
                cpe.id,
                serial,
                candidate,
                observed_at.as_second(),
            )
            .await?;
        tracing::info!(
            ap_id = ap.id,
            cpe_id = cpe.id,
            relocated = moved,
            "ap.locator_checked"
        );
        if moved {
            return Ok(true);
        }
    }
    Ok(false)
}

fn candidate_addresses(peers: &[AssociatedPeer], ap_ip: &str) -> Vec<IpAddr> {
    let mut found: Vec<IpAddr> = Vec::new();
    for peer in peers {
        let Some(address) = peer
            .ipv4
            .as_deref()
            .and_then(|value| value.parse::<IpAddr>().ok())
            .filter(|address| is_unicast_peer_address(*address))
        else {
            continue;
        };
        if address.to_string() == ap_ip || found.contains(&address) {
            continue;
        }
        found.push(address);
    }
    found
}
