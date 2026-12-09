use std::{collections::BTreeMap, time::Duration};

use tokio::time::Instant;

use serde_json::{Value, json};

use super::{Device, Inventory, InventoryError, Role, Site};

pub(super) struct Topology {
    pub(super) sites: Vec<Site>,
    pub(super) devices: BTreeMap<i64, Device>,
    pub(super) at: String,
    pub(super) expires: Option<Instant>,
}

impl Inventory {
    pub(super) async fn topology(&self) -> Result<Topology, InventoryError> {
        let mut tx = self.store.database.begin().await?;
        let sites =
            sqlx::query_as("SELECT id, name, location, latitude, longitude FROM sites ORDER BY id")
                .fetch_all(&mut *tx)
                .await?;
        let devices: Vec<Device> =
            sqlx::query_as("SELECT * FROM inventory_device_state ORDER BY id")
                .fetch_all(&mut *tx)
                .await?;
        let (at, now): (String, i64) =
            sqlx::query_as("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), unixepoch()")
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        let expires = devices
            .iter()
            .filter(|device| device.status != super::status::Status::Unknown)
            .filter_map(|device| device.expires_at)
            .min()
            .map(|expiry| {
                let seconds = u64::try_from(expiry - now).unwrap_or_default();
                Instant::now() + Duration::from_secs(seconds)
            });
        let devices = devices
            .into_iter()
            .map(|device| (device.id, device))
            .collect();
        Ok(Topology {
            sites,
            devices,
            at,
            expires,
        })
    }
}

impl Topology {
    pub(super) fn snapshot(&self) -> Value {
        let mut cpes = BTreeMap::<_, Vec<_>>::new();
        let mut aps = BTreeMap::<_, Vec<_>>::new();
        let mut totals = [0, 0];
        let mut health = [0, 0, 0];
        for device in self.devices.values() {
            health[device.status.health_index()] += 1;
            if device.role == Role::Cpe {
                cpes.entry((device.site_id, device.parent_device_id))
                    .or_default()
                    .push(device);
                totals[1] += 1;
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
                node["switches"] = json!([]);
                node
            })
            .collect();
        json!({
            "sites": sites, "total_aps": totals[0], "total_cpes": totals[1], "total_switches": 0,
            "overall_health": {"green": health[0], "yellow": health[1], "red": health[2]},
            "last_updated": self.at, "climate": null,
        })
    }
}
