use super::{
    BackupFailure, Credential, Device, IpAddr, Map, SnapshotError, Target, Value, json,
    map_read_error,
};
use crate::{
    mikrotik::access::{AccessBaseline, capture},
    recovery::SecretStore,
    snapshots::{Decision, scrub::Payload},
};
use sqlx::{Sqlite, SqliteConnection, Transaction};

#[derive(Clone)]
pub(super) struct Scope {
    pub(super) address: std::net::SocketAddr,
    pub(super) candidate: String,
}

impl Scope {
    pub(super) fn configured() -> Option<Self> {
        let ip = std::env::var("SIXTYOPS_BENCH_MIKROTIK_IP")
            .ok()?
            .parse::<IpAddr>()
            .ok()?;
        let candidate = std::env::var("SIXTYOPS_BENCH_MIKROTIK_KEY_USER").ok()?;
        Some(Self {
            address: (ip, crate::transport::Transport::Ssh.port()).into(),
            candidate,
        })
    }

    pub(super) async fn read(
        &self,
        mut target: Target<'_>,
        credential: &Credential<'_>,
    ) -> Result<Map<String, Value>, BackupFailure> {
        if self.address.ip() != target.address.ip() {
            return Err(BackupFailure::DeviceChanged);
        }
        target.address = self.address;
        let baseline = capture(&target, credential, &self.candidate)
            .await
            .map_err(|e| map_read_error(&e))?;
        let Value::Object(export) =
            serde_json::to_value(baseline).map_err(|_| BackupFailure::InvalidExport)?
        else {
            return Err(BackupFailure::InvalidExport);
        };
        Ok(export)
    }
}

pub(super) async fn target(
    conn: &mut SqliteConnection,
    ip: IpAddr,
) -> sqlx::Result<Option<Device>> {
    sqlx::query_as("SELECT id, vendor, site_id, model, role, poll_revision, secret_id, secret_version, verified_serial, pinned_fingerprint
        FROM devices JOIN secret_versions USING (secret_id)
        WHERE ip = ? AND vendor = 'mikrotik' AND model = 'E60iUGS'
        AND role = 'router' AND parent_device_id IS NULL AND pin_transport = 'ssh'
        AND pending_fingerprint IS NULL AND length(pinned_fingerprint) = 32
        AND pin_approved_at IS NOT NULL AND length(verified_serial) > 0
        AND version = secret_version AND state = 'verified'")
        .bind(ip.to_string()).fetch_optional(conn).await
}

pub(super) async fn save(
    store: &SecretStore,
    tx: &mut Transaction<'_, Sqlite>,
    id: i64,
    at: i64,
    export: Map<String, Value>,
) -> Result<Decision, SnapshotError> {
    let state: AccessBaseline =
        serde_json::from_value(Value::Object(export)).map_err(|_| SnapshotError::Unsupported)?;
    if !state.valid() {
        return Err(SnapshotError::Unsupported);
    }
    let config = json!({"vendor":"mikrotik","scope":"ssh-account-before-enrollment","restorable":false,"access":state});
    let (generation, keys) = store.verified_keyring(tx).await?;
    let payload = Payload {
        config,
        tags: std::collections::BTreeMap::new(),
    };
    let decision = SecretStore::store_payload(tx, id, at, &payload, generation, &keys).await?;
    let verified = store.latest_configs_in_tx(tx, &[id]).await?;
    if !verified
        .get(&id)
        .is_some_and(|(_, value)| value == &payload.config)
    {
        return Err(crate::recovery::StoreError::Authentication.into());
    }
    Ok(decision)
}
