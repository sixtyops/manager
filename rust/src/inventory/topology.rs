use std::collections::BTreeMap;

use jiff::Timestamp;
use serde_json::{Value, json};

use super::{Device, Inventory, InventoryError, Role, Site};

pub(super) struct Topology {
    pub(super) sites: Vec<Site>,
    pub(super) devices: BTreeMap<i64, Device>,
    pub(super) at: String,
    pub(super) expires_at: Option<i64>,
}

impl Inventory {
    pub(super) async fn topology(&self) -> Result<Topology, InventoryError> {
        self.topology_at(Timestamp::now()).await
    }

    pub(super) async fn topology_at(&self, now: Timestamp) -> Result<Topology, InventoryError> {
        let mut tx = self.store.database.begin().await?;
        let sites: Vec<Site> =
            sqlx::query_as("SELECT id, name, location, latitude, longitude,
                CASE WHEN firmware_snooze_until > ?1 THEN firmware_snooze_until END AS snooze_until,
                CASE WHEN firmware_snooze_until > ?1 THEN firmware_snooze_reason END AS snooze_reason
                FROM sites ORDER BY id")
                .bind(now.as_second()).fetch_all(&mut *tx)
                .await?;
        let rows: Vec<TopologyDevice> = sqlx::query_as(
            "SELECT s.id, s.ip, s.site_id, s.vendor, s.model, s.role, s.parent_device_id,
                    s.last_seen_at, s.expires_at, d.firmware_version, d.last_error, d.next_poll_at,
                    CASE WHEN d.pending_fingerprint IS NULL THEN NULL ELSE lower(hex(d.pending_fingerprint)) END AS pending_fingerprint,
                    (d.pinned_fingerprint IS NOT NULL) AS pinned, d.pin_transport,
                    d.hostname, d.observed_snmp_location,
                    h.model AS hint_model, h.firmware AS hint_firmware, h.system_name AS hint_system_name,
                    CASE WHEN d.firmware_snooze_until > ?1 THEN d.firmware_snooze_until END AS snooze_until,
                    CASE WHEN d.firmware_snooze_until > ?1 THEN d.firmware_snooze_reason END AS snooze_reason,
                    CASE WHEN d.observed_snmp_location IS NOT NULL
                              AND trim(d.observed_snmp_location) <> ''
                              AND lower(trim(st.name)) <> 'unassigned'
                              AND lower(trim(d.observed_snmp_location)) <> lower(trim(st.name))
                         THEN 1 ELSE 0 END AS snmp_location_mismatch,
                    CASE WHEN s.expires_at > ?1 THEN d.measured_status ELSE 'unknown' END AS status
             FROM inventory_device_state s JOIN devices d ON d.id = s.id
             LEFT JOIN ap_peer_hints h ON h.device_id = d.id AND h.ap_id = d.parent_device_id
                 AND h.ip = d.ip AND d.role = 'cpe' AND d.verified_serial IS NULL
                 AND d.vendor = 'unknown' AND d.model = 'unknown'
             JOIN sites st ON st.id = d.site_id ORDER BY s.id",
        )
        .bind(now.as_second())
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let expires_at = rows
            .iter()
            .flat_map(|row| [row.expires_at, row.device.snooze_until])
            .chain(sites.iter().map(|site| site.snooze_until))
            .flatten()
            .filter(|expiry| *expiry > now.as_second())
            .min();
        let devices = rows
            .into_iter()
            .map(|mut row| {
                if row.hint_model.is_some()
                    || row.hint_firmware.is_some()
                    || row.hint_system_name.is_some()
                {
                    row.device.peer_hint = Some(PeerHint {
                        model: row.hint_model,
                        firmware: row.hint_firmware,
                        system_name: row.hint_system_name,
                    });
                }
                (row.device.id, row.device)
            })
            .collect();
        Ok(Topology {
            sites,
            devices,
            at: now.to_string(),
            expires_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct TopologyDevice {
    #[sqlx(flatten)]
    device: Device,
    hint_model: Option<String>,
    hint_firmware: Option<String>,
    hint_system_name: Option<String>,
    expires_at: Option<i64>,
}

#[derive(serde::Serialize, PartialEq)]
pub(super) struct PeerHint {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    firmware: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_name: Option<String>,
}

impl Topology {
    pub(super) fn snapshot(&self) -> Value {
        let mut cpes = BTreeMap::<_, Vec<_>>::new();
        let mut aps = BTreeMap::<_, Vec<_>>::new();
        let mut routers = BTreeMap::<_, Vec<_>>::new();
        let mut switches = BTreeMap::<_, Vec<_>>::new();
        let mut totals = [0, 0, 0, 0];
        let mut health = [0, 0, 0];
        for device in self.devices.values() {
            health[device.status.health_index()] += 1;
            if device.role == Role::Cpe {
                cpes.entry((device.site_id, device.parent_device_id))
                    .or_default()
                    .push(device);
                totals[1] += 1;
            } else if device.role == Role::Router {
                routers.entry(device.site_id).or_default().push(device);
                totals[2] += 1;
            } else if device.role == Role::Switch {
                switches.entry(device.site_id).or_default().push(device);
                totals[3] += 1;
            }
        }
        for ap in self
            .devices
            .values()
            .filter(|device| device.role == Role::Ap)
        {
            let children = cpes.remove(&(ap.site_id, Some(ap.id))).unwrap_or_default();
            let mut node = json!(ap);
            node["cpes"] = json!(children);
            aps.entry(ap.site_id).or_default().push(node);
            totals[0] += 1;
        }
        let mut unlinked = BTreeMap::<_, Vec<_>>::new();
        for ((site_id, _), devices) in cpes {
            unlinked.entry(site_id).or_default().extend(devices);
        }
        let sites: Vec<_> = self
            .sites
            .iter()
            .map(|site| {
                let mut node = json!(site);
                node["aps"] = json!(aps.remove(&site.id).unwrap_or_default());
                node["unlinked_cpes"] = json!(unlinked.remove(&site.id).unwrap_or_default());
                node["routers"] = json!(routers.remove(&site.id).unwrap_or_default());
                node["switches"] = json!(switches.remove(&site.id).unwrap_or_default());
                node
            })
            .collect();
        json!({
            "sites": sites, "total_aps": totals[0], "total_cpes": totals[1],
            "total_routers": totals[2], "total_switches": totals[3],
            "overall_health": {"green": health[0], "yellow": health[1], "red": health[2]},
            "last_updated": self.at, "climate": null,
        })
    }
}
