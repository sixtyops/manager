use std::net::IpAddr;

use jiff::Timestamp;
use tokio::time::Instant;

use crate::{
    bootstrap::inventory::{Inventory, poll_targets::PollDevice},
    read_contract::{DiscoveredIdentity, Fingerprint, Identity},
};

use super::{DeviceCredential, read_target};

/// Bounds new CPE onboarding in one AP poll cycle. A 50-CPE AP onboards
/// smoothly across cycles instead of starving the site lease in one poll.
pub(super) const MAX_NEW_CPES_PER_POLL: usize = 8;

pub(super) enum NewPeerProbe {
    Verified {
        pin: Fingerprint,
        identity: Identity,
        discovered: Option<DiscoveredIdentity>,
        observed_at: Timestamp,
    },
    AuthenticationFailed {
        pin: Fingerprint,
    },
    /// Unreachable, timed out, or identity did not confirm. Retry next poll.
    Unreachable,
}

const KNOWN_VENDORS: [&str; 3] = ["tachyon", "cambium", "ubiquiti"];

fn vendor_order(ap_vendor: &str) -> Vec<String> {
    let mut order = vec![ap_vendor.to_ascii_lowercase()];
    for vendor in KNOWN_VENDORS {
        if order[0] != vendor {
            order.push(vendor.to_string());
        }
    }
    order
}

/// Capture the TLS pin with no credentials sent, then make the first
/// authenticated read with the parent AP credentials. The AP vendor reader
/// is tried first; discovery is the fallback when it cannot identify the CPE.
pub(super) async fn probe_new_cpe(
    inventory: &Inventory,
    ap: &PollDevice,
    address: IpAddr,
    deadline: Instant,
) -> NewPeerProbe {
    let ip = address.to_string();
    let mut pin = None;
    for vendor in vendor_order(&ap.vendor) {
        if Instant::now() >= deadline {
            return NewPeerProbe::Unreachable;
        }
        let probe = PollDevice::peer_probe(ip.clone(), &vendor, ap.site_id);
        if let Ok((crate::read_contract::ReadOutcome::TrustPending(found), _)) =
            read_target(&probe, deadline, None, None).await
        {
            pin = Some(found);
            break;
        }
    }
    let Some(pin) = pin else {
        return NewPeerProbe::Unreachable;
    };
    let Ok(payload) = inventory.poll_credential(ap).await else {
        return NewPeerProbe::Unreachable;
    };
    let Ok(secret) = serde_json::from_slice::<DeviceCredential>(&payload) else {
        return NewPeerProbe::Unreachable;
    };
    let ap_vendor = ap.vendor.to_ascii_lowercase();
    let mut order = vec![ap_vendor.clone()];
    if ap_vendor != "unknown" {
        order.push("unknown".to_string());
    }
    for vendor in order {
        if Instant::now() >= deadline {
            return NewPeerProbe::Unreachable;
        }
        let probe = PollDevice::peer_probe(ip.clone(), &vendor, ap.site_id);
        match read_target(&probe, deadline, Some(pin), Some(&secret)).await {
            Ok((
                crate::read_contract::ReadOutcome::Verified {
                    identity,
                    observed_at,
                },
                discovered,
            )) => {
                if identity.role == crate::read_contract::Role::Cpe && !identity.serial.is_empty() {
                    return NewPeerProbe::Verified {
                        pin,
                        identity,
                        discovered,
                        observed_at,
                    };
                }
                return NewPeerProbe::Unreachable;
            }
            Err(crate::read_contract::ReadError::Authentication) => {
                // The AP vendor reader reached the CPE and rejected the
                // credentials. Do not retry other readers with the same
                // credentials; that can lock the CPE account.
                return NewPeerProbe::AuthenticationFailed { pin };
            }
            Err(
                crate::read_contract::ReadError::IdentityMismatch
                | crate::read_contract::ReadError::InvalidResponse,
            ) if vendor != "unknown" => {}
            Ok(_) | Err(_) => return NewPeerProbe::Unreachable,
        }
    }
    NewPeerProbe::Unreachable
}
