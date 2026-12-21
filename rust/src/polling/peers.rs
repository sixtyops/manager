use std::{collections::HashMap, future::Future, net::IpAddr};

use tokio::time::Instant;

use crate::{
    bootstrap::inventory::{
        Inventory,
        cpe_onboarding::{AutoOnboardCpe, VerifiedAutoCpe},
        poll_targets::PollDevice,
    },
    read_contract::{AssociatedPeer, ReadError, ReadOutcome, Role},
};

use super::{
    cpe_onboarding::{MAX_NEW_CPES_PER_POLL, NewPeerProbe},
    is_unicast_peer_address,
};
use crate::bootstrap::inventory::observation::ObservationError;
#[cfg(feature = "bench")]
use crate::read_contract::Identity;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PeerReconcileCounts {
    pub(super) total_peers: usize,
    pub(super) onboarded: usize,
    pub(super) auth_failed: usize,
    pub(super) already_known: usize,
    pub(super) relocated: usize,
    pub(super) skipped_no_ipv4: usize,
    pub(super) skipped_bad_mac: usize,
    pub(super) skipped_duplicate_mac: usize,
    pub(super) skipped_blocked: usize,
    pub(super) skipped_unreachable: usize,
    pub(super) skipped_mac_mismatch: usize,
    pub(super) skipped_deadline: usize,
    pub(super) skipped_cap: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerTargetSkip {
    NoIpv4,
    BadMac,
    DuplicateMac,
}

impl PeerTargetSkip {
    fn record(self, counts: &mut PeerReconcileCounts) {
        match self {
            Self::NoIpv4 => counts.skipped_no_ipv4 += 1,
            Self::BadMac => counts.skipped_bad_mac += 1,
            Self::DuplicateMac => counts.skipped_duplicate_mac += 1,
        }
    }

    #[cfg(feature = "bench")]
    fn bench_reason(self) -> &'static str {
        match self {
            Self::NoIpv4 => "no_ipv4",
            Self::BadMac => "bad_mac",
            Self::DuplicateMac => "duplicate_mac",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewPeerOutcome {
    CreatedVerified,
    CreatedAuthFailed,
    Blocked,
    Deadline,
    Unreachable,
    MacMismatch,
    NotCreated,
}

impl NewPeerOutcome {
    fn probed(self) -> bool {
        !matches!(self, Self::Blocked | Self::Deadline)
    }

    fn record(self, counts: &mut PeerReconcileCounts) {
        match self {
            Self::CreatedVerified => counts.onboarded += 1,
            Self::CreatedAuthFailed => {
                counts.onboarded += 1;
                counts.auth_failed += 1;
            }
            Self::Blocked => counts.skipped_blocked += 1,
            Self::Deadline => counts.skipped_deadline += 1,
            Self::Unreachable => counts.skipped_unreachable += 1,
            Self::MacMismatch => counts.skipped_mac_mismatch += 1,
            Self::NotCreated => {}
        }
    }
}

enum RelocationOutcome {
    Unchanged,
    Relocated,
    NoVerifiedSerial,
    DestinationUnavailable,
    Unreachable {
        kind: String,
    },
    IdentityMismatch {
        identity: crate::read_contract::Identity,
    },
}

pub(super) async fn reconcile_ap_peers<F, Fut, P, PFut>(
    inventory: &Inventory,
    ap: &PollDevice,
    peers: &[AssociatedPeer],
    deadline: Instant,
    read_peer: F,
    probe_new: P,
) -> Result<(), ObservationError>
where
    F: FnMut(PollDevice, Instant) -> Fut,
    Fut: Future<Output = Result<ReadOutcome, ReadError>>,
    P: FnMut(IpAddr, Instant) -> PFut,
    PFut: Future<Output = NewPeerProbe>,
{
    reconcile_ap_peers_counted(inventory, ap, peers, deadline, read_peer, probe_new)
        .await
        .map(|_| ())
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep peer reconcile and hint persistence in one reviewable flow"
)]
pub(super) async fn reconcile_ap_peers_counted<F, Fut, P, PFut>(
    inventory: &Inventory,
    ap: &PollDevice,
    peers: &[AssociatedPeer],
    deadline: Instant,
    mut read_peer: F,
    mut probe_new: P,
) -> Result<PeerReconcileCounts, ObservationError>
where
    F: FnMut(PollDevice, Instant) -> Fut,
    Fut: Future<Output = Result<ReadOutcome, ReadError>>,
    P: FnMut(IpAddr, Instant) -> PFut,
    PFut: Future<Output = NewPeerProbe>,
{
    #[cfg(feature = "bench")]
    let mut skipped = HashMap::<String, usize>::new();
    #[cfg(feature = "bench")]
    let mut details = Vec::<String>::new();
    #[cfg(feature = "bench")]
    let mut record = |reason: &str| *skipped.entry(reason.to_owned()).or_default() += 1;
    let peer_counts = count_peer_macs(peers);
    let mut counts = PeerReconcileCounts {
        total_peers: peers.len(),
        ..PeerReconcileCounts::default()
    };
    let mut cap_used = 0_usize;
    for peer in peers {
        let (address, mac) = match peer_target(peer, &peer_counts) {
            Ok(target) => target,
            Err(skip) => {
                skip.record(&mut counts);
                #[cfg(feature = "bench")]
                record(skip.bench_reason());
                continue;
            }
        };
        let candidates = inventory.cpe_candidates_by_radio_mac(&mac).await?;
        if candidates.is_empty() {
            // Unknown-vendor placeholders are excluded from relocation candidates.
            // Refresh their hints even when the new-peer probe budget is exhausted.
            inventory
                .record_peer_hint(&ap.fence(), &mac, address, peer)
                .await?;
            if cap_used >= MAX_NEW_CPES_PER_POLL {
                counts.skipped_cap += 1;
                #[cfg(feature = "bench")]
                record("onboarding_cap");
                continue;
            }
            let outcome =
                onboard_new_peer(inventory, ap, &mac, address, deadline, &mut probe_new).await?;
            // Every probe consumes cap budget, not only creations, so a
            // poll full of unreachable peers cannot probe all of them.
            cap_used += usize::from(outcome.probed());
            if matches!(
                outcome,
                NewPeerOutcome::CreatedAuthFailed | NewPeerOutcome::Blocked
            ) {
                inventory
                    .record_peer_hint(&ap.fence(), &mac, address, peer)
                    .await?;
            }
            outcome.record(&mut counts);
            continue;
        }
        let Some(candidate) = matching_cpe(&candidates, ap) else {
            counts.skipped_blocked += 1;
            #[cfg(feature = "bench")]
            {
                record("ambiguous_or_wrong_vendor");
                details.push(format!("candidate_count={}", candidates.len()));
            }
            continue;
        };
        counts.already_known += 1;
        if candidate.verified_serial.is_none() {
            inventory
                .record_peer_hint(&ap.fence(), &mac, address, peer)
                .await?;
        }
        #[cfg(feature = "bench")]
        let serial = candidate.verified_serial.as_deref().unwrap_or_default();
        let outcome = relocate_existing_peer(
            inventory,
            ap,
            candidate,
            address,
            &mac,
            deadline,
            &mut read_peer,
        )
        .await?;
        match outcome {
            RelocationOutcome::Unchanged => {}
            RelocationOutcome::Relocated => counts.relocated += 1,
            RelocationOutcome::NoVerifiedSerial => {
                #[cfg(feature = "bench")]
                record("no_verified_serial");
            }
            RelocationOutcome::DestinationUnavailable => {
                counts.skipped_blocked += 1;
                #[cfg(feature = "bench")]
                record("destination_unavailable");
            }
            RelocationOutcome::Unreachable { kind } => {
                let _ = &kind;
                counts.skipped_unreachable += 1;
                #[cfg(feature = "bench")]
                {
                    details.push(format!("read_peer_error_kind={kind}"));
                    record("read_peer");
                }
            }
            RelocationOutcome::IdentityMismatch { identity } => {
                counts.skipped_mac_mismatch += 1;
                let _ = &identity;
                #[cfg(feature = "bench")]
                record_peer_identity_mismatch(&identity, serial, &mac, &mut record, &mut details);
            }
        }
    }
    log_peer_reconcile_summary(ap.id, &counts);
    #[cfg(feature = "bench")]
    {
        drop(record);
        log_peer_bench_summary(skipped, details);
    }
    Ok(counts)
}

fn matching_cpe<'a>(candidates: &'a [PollDevice], ap: &PollDevice) -> Option<&'a PollDevice> {
    match candidates {
        [candidate] if candidate.vendor.eq_ignore_ascii_case(&ap.vendor) => Some(candidate),
        _ => None,
    }
}

async fn relocate_existing_peer<F, Fut>(
    inventory: &Inventory,
    ap: &PollDevice,
    candidate: &PollDevice,
    address: IpAddr,
    mac: &str,
    deadline: Instant,
    read_peer: &mut F,
) -> Result<RelocationOutcome, ObservationError>
where
    F: FnMut(PollDevice, Instant) -> Fut,
    Fut: Future<Output = Result<ReadOutcome, ReadError>>,
{
    if candidate.ip == address.to_string()
        && candidate.parent_device_id == Some(ap.id)
        && (candidate.site_id == ap.site_id || !candidate.site_unassigned)
    {
        return Ok(RelocationOutcome::Unchanged);
    }
    let Some(serial) = candidate.verified_serial.as_deref() else {
        return Ok(RelocationOutcome::NoVerifiedSerial);
    };
    if !inventory
        .destination_is_available(&address.to_string(), candidate.id)
        .await?
    {
        return Ok(RelocationOutcome::DestinationUnavailable);
    }
    let target = candidate.at_ip(address.to_string());
    let read_result = read_peer(target, deadline).await;
    let Ok(ReadOutcome::Verified {
        identity,
        observed_at,
    }) = read_result
    else {
        let kind = match read_result {
            Err(error) => error.to_string(),
            Ok(ReadOutcome::TrustPending(_)) => "trust_pending".to_owned(),
            Ok(ReadOutcome::Verified { .. }) => unreachable!(),
        };
        return Ok(RelocationOutcome::Unreachable { kind });
    };
    if !identity_confirms_peer(&identity, serial, mac) {
        return Ok(RelocationOutcome::IdentityMismatch { identity });
    }
    let moved = inventory
        .commit_cpe_move(
            &ap.fence(),
            &candidate.fence(),
            serial,
            mac,
            address,
            observed_at.as_second(),
        )
        .await?;
    Ok(if moved {
        RelocationOutcome::Relocated
    } else {
        RelocationOutcome::DestinationUnavailable
    })
}

fn log_peer_reconcile_summary(ap_id: i64, counts: &PeerReconcileCounts) {
    tracing::info!(
        ap_id = ap_id,
        total_peers = counts.total_peers,
        onboarded = counts.onboarded,
        auth_failed = counts.auth_failed,
        already_known = counts.already_known,
        relocated = counts.relocated,
        skipped_no_ipv4 = counts.skipped_no_ipv4,
        skipped_bad_mac = counts.skipped_bad_mac,
        skipped_duplicate_mac = counts.skipped_duplicate_mac,
        skipped_blocked = counts.skipped_blocked,
        skipped_unreachable = counts.skipped_unreachable,
        skipped_mac_mismatch = counts.skipped_mac_mismatch,
        skipped_deadline = counts.skipped_deadline,
        skipped_cap = counts.skipped_cap,
        "ap.peers_reconciled"
    );
}

pub(super) async fn reconcile_committed_ap_peers(
    inventory: &Inventory,
    device: &PollDevice,
    id: i64,
    revision: i64,
    peers: &[AssociatedPeer],
    deadline: Instant,
) -> Result<(), ObservationError> {
    // Discovery can replace the placeholder identity. Use the committed AP
    // for peer checks. The inventory fences reject stale fallback data.
    let fresh_ap = inventory
        .poll_device(id, revision)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| device.clone());
    let ap_probe = fresh_ap.clone();
    reconcile_ap_peers(
        inventory,
        &fresh_ap,
        peers,
        deadline,
        |target, deadline| async move { super::read(inventory, &target, deadline).await },
        move |address, deadline| {
            let ap = ap_probe.clone();
            async move {
                super::cpe_onboarding::probe_new_cpe(inventory, &ap, address, deadline).await
            }
        },
    )
    .await
}

fn peer_target(
    peer: &AssociatedPeer,
    peer_counts: &HashMap<String, usize>,
) -> Result<(IpAddr, String), PeerTargetSkip> {
    let Some(address) = peer
        .ipv4
        .as_deref()
        .and_then(|value| value.parse::<IpAddr>().ok())
        .filter(|address| is_unicast_peer_address(*address))
    else {
        return Err(PeerTargetSkip::NoIpv4);
    };
    let Some(mac) = normalize_mac(&peer.mac) else {
        return Err(PeerTargetSkip::BadMac);
    };
    if peer_counts.get(&mac) != Some(&1) {
        return Err(PeerTargetSkip::DuplicateMac);
    }
    Ok((address, mac))
}

/// Probe and persist one peer that has no saved CPE row.
async fn onboard_new_peer<P, PFut>(
    inventory: &Inventory,
    ap: &PollDevice,
    mac: &str,
    address: IpAddr,
    deadline: Instant,
    probe_new: &mut P,
) -> Result<NewPeerOutcome, ObservationError>
where
    P: FnMut(IpAddr, Instant) -> PFut,
    PFut: Future<Output = NewPeerProbe>,
{
    if Instant::now() >= deadline {
        return Ok(NewPeerOutcome::Deadline);
    }
    let ip = address.to_string();
    if inventory.cpe_onboarding_blocker(mac, &ip).await? {
        return Ok(NewPeerOutcome::Blocked);
    }
    let auth_failed;
    let (pin, verified, vendor, model) = match probe_new(address, deadline).await {
        NewPeerProbe::Verified {
            pin,
            identity,
            discovered,
            observed_at,
        } => {
            // Non-Tachyon readers may report no interface MACs. The AP
            // already reported this MAC for the peer, so an empty list
            // accepts the verified identity; a non-empty list must name it.
            if identity.role != Role::Cpe
                || identity.serial.is_empty()
                || (!identity.interface_macs.is_empty()
                    && !identity
                        .interface_macs
                        .iter()
                        .any(|value| normalize_mac(value).as_deref() == Some(mac)))
            {
                return Ok(NewPeerOutcome::MacMismatch);
            }
            auth_failed = false;
            let (vendor, model) = match &discovered {
                Some(found) => (found.vendor.clone(), found.model.clone()),
                None => (ap.vendor.clone(), identity.model.clone()),
            };
            (
                pin,
                Some(VerifiedAutoCpe {
                    serial: identity.serial,
                    firmware: identity.firmware,
                    observed_at: observed_at.as_second(),
                    interface_macs: identity.interface_macs,
                }),
                vendor,
                model,
            )
        }
        NewPeerProbe::AuthenticationFailed { pin } => {
            // Keep the placeholder identity. Storing the AP vendor here
            // would make the next poll fail discovery verification
            // forever; `unknown` lets a credential rotation re-discover
            // the real vendor, model, and serial cleanly.
            auth_failed = true;
            (pin, None, "unknown".to_string(), "unknown".to_string())
        }
        NewPeerProbe::Unreachable => return Ok(NewPeerOutcome::Unreachable),
    };
    let Ok(credential) = inventory.poll_credential(ap).await else {
        return Ok(NewPeerOutcome::NotCreated);
    };
    let fence = ap.fence();
    let created = inventory
        .auto_onboard_cpe(AutoOnboardCpe {
            ap_id: fence.device_id,
            ap_revision: fence.revision,
            site_id: fence.site_id,
            ap_ip: fence.ip,
            ap_secret_version: fence.secret_version,
            ip: &ip,
            mac,
            vendor: &vendor,
            model: &model,
            pin,
            credential: &credential,
            verified,
        })
        .await?;
    Ok(match (created, auth_failed) {
        (Some(_), true) => NewPeerOutcome::CreatedAuthFailed,
        (Some(_), false) => NewPeerOutcome::CreatedVerified,
        (None, _) => NewPeerOutcome::NotCreated,
    })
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
fn log_peer_bench_summary(skipped: HashMap<String, usize>, details: Vec<String>) {
    for (reason, count) in skipped {
        println!("rust-peer-poll: skip_reason={reason} count={count}");
    }
    for detail in details {
        println!("rust-peer-poll: diagnostic {detail}");
    }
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
