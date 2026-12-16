use axum::{
    Extension, Json,
    extract::{Path as UrlPath, State},
    http::StatusCode,
};

use super::{Admin, Store, driver, internal, reconnect};
use crate::firmware::{leases::Recovery, protocol::Versions};

pub(in crate::firmware) async fn readback(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    // A second readback must not outlive the lease released by the first one.
    let _permit = store.readback_permit.try_acquire().map_err(|_| {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail":"Another firmware readback is in progress."})),
        )
    })?;
    let pending = Recovery::pending(&store.database, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            (
                StatusCode::CONFLICT,
                Json(
                    serde_json::json!({"detail":"No pending firmware recovery for this attempt."}),
                ),
            )
        })?;
    let context = driver::device_context(&store, pending.device_id).await?;
    let policy = reconnect::ReconnectPolicy::for_vendor(
        &context.vendor,
        &pending.starting_version,
        context.address.ip().is_loopback(),
    );
    tokio::time::sleep(policy.boot_floor).await;
    let unverified = || {
        (
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"detail":"Cannot verify firmware recovery. The site remains on hold."}),
            ),
        )
    };
    let (identity, active_bank) = if context.vendor == "tachyon" {
        let (session, identity) = context.connect().await.map_err(|_| unverified())?;
        let banks = session.bootbank().await.map_err(|_| unverified())?;
        (identity, banks.active.firmux)
    } else {
        let identity = context
            .recover_vendor(Versions {
                model: &pending.model,
                starting: &pending.starting_version,
                target: &pending.target_version,
                digest: &pending.artifact_sha256,
            })
            .await
            .map_err(|_| unverified())?;
        let active = identity.firmware.clone();
        (identity, active)
    };
    if !pending
        .confirm(
            &store.database,
            &admin,
            &identity.model,
            &identity.firmware,
            &active_bank,
        )
        .await
        .map_err(internal)?
    {
        return Err(unverified());
    }
    Ok(Json(
        serde_json::json!({"attempt_id":id,"running_version":identity.firmware,"readback_required":false}),
    ))
}
