use super::{Context, Store, vendor::Protocol};
use crate::{read_contract::ReadError, snapshots::SnapshotError};

pub(super) enum Snapshot {
    Config(serde_json::Map<String, serde_json::Value>),
    /// The TNS-100 switch has no supported config export (registry
    /// `supports_backup = false`). Flash keeps config with `reset=false`.
    NoConfig,
    #[cfg(feature = "bench")]
    Interfaces(crate::mikrotik::export::Export),
}
impl Snapshot {
    pub(super) async fn capture(
        context: &Context,
        protocol: Protocol,
    ) -> Result<(Protocol, Self), ReadError> {
        #[cfg(feature = "bench")]
        if matches!(protocol, Protocol::Chr(_)) {
            let export = crate::mikrotik::firmware::baseline(
                &context.target(super::DEVICE_TIMEOUT),
                &context.credential(),
            )
            .await?;
            return Ok((Protocol::Chr(Some(export.digest)), Self::Interfaces(export)));
        }
        if context.expected.role == crate::read_contract::Role::Switch {
            return Ok((protocol, Self::NoConfig));
        }
        Ok((protocol, Self::Config(context.snapshot().await?)))
    }
    pub(super) async fn save(
        &self,
        store: &Store,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        id: i64,
        at: i64,
    ) -> Result<(), SnapshotError> {
        match self {
            Self::Config(export) => {
                store
                    .recovery
                    .save_config_snapshot(tx, id, at, export.clone())
                    .await?;
            }
            Self::NoConfig => {}
            #[cfg(feature = "bench")]
            Self::Interfaces(export) => {
                let metadata = serde_json::json!({"vendor":"mikrotik","scope":"disposable-chr-interfaces","restorable":false,"digest":export.digest});
                store
                    .recovery
                    .save_private_export(tx, id, at, metadata, export.original.clone())
                    .await?;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "bench")]
pub(super) async fn hardware_grant(
    conn: &mut sqlx::SqliteConnection,
    id: i64,
) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM armed_grants g JOIN hardware_keys k ON k.id=g.key_id
        WHERE g.id=? AND g.consumed_at IS NOT NULL AND k.hardware_attested=1 AND k.dev_bench_key=0)")
        .bind(id).fetch_one(conn).await
}

#[cfg(feature = "bench")]
impl super::Dispatch {
    pub(super) async fn chr_binding_valid(&self, attempt: &super::Attempt) -> bool {
        if self.gate.rollout_id.is_some() {
            return false;
        }
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM devices d JOIN firmware_attempts a ON a.device_id=d.id
            JOIN armed_grants g ON g.id=a.grant_id JOIN hardware_keys k ON k.id=g.key_id
            WHERE d.id=? AND a.id=? AND d.vendor='mikrotik' AND d.model='CHR' AND d.role='router'
            AND d.ip='127.0.0.1' AND d.pin_transport='ssh' AND d.pending_fingerprint IS NULL
            AND d.pinned_fingerprint=? AND d.pin_approved_at IS NOT NULL AND d.verified_serial=?
            AND d.secret_id=? AND d.secret_version=? AND a.artifact_sha256=? AND a.state=?
            AND EXISTS(SELECT 1 FROM firmware_approvals p WHERE p.sha256=a.artifact_sha256
                AND p.vendor=d.vendor AND p.model=d.model AND p.running_version=a.starting_version
                AND p.target_version=a.target_version)
            AND g.id=? AND g.plan_digest=? AND g.window_key=? AND g.consumed_at IS NOT NULL
            AND k.hardware_attested=1 AND k.dev_bench_key=0)",
        )
        .bind(attempt.device_id)
        .bind(attempt.id)
        .bind(self.context.pin.as_slice())
        .bind(self.context.expected.verified_serial.as_deref())
        .bind(&self.context.secret_id)
        .bind(self.context.secret_version)
        .bind(&attempt.artifact_sha256)
        .bind(attempt.state.as_str())
        .bind(self.gate.grant_id)
        .bind(&self.gate.plan_digest)
        .bind(&self.gate.window_key)
        .fetch_one(&self.database)
        .await
        .unwrap_or(false)
    }
}

pub(super) async fn check_grant(
    tx: &mut sqlx::SqliteConnection,
    store: &Store,
    context: &Context,
    grant_id: i64,
) -> Result<(), (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    use super::internal;
    use axum::{Json, http::StatusCode};
    #[cfg(feature = "bench")]
    if context.vendor == "mikrotik" && !hardware_grant(tx, grant_id).await.map_err(internal)? {
        return Err((
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail":"The CHR bench requires a hardware-backed manual grant."}),
            ),
        ));
    }
    if store.dev_firmware_bench
        && matches!(context.vendor.as_str(), "ubiquiti" | "cambium")
        && !crate::arming::dev_bench_grant(tx, grant_id)
            .await
            .map_err(internal)?
    {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "detail":"This firmware protocol needs a dev bench grant."
            })),
        ));
    }
    Ok(())
}
