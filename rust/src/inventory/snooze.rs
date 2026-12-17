use axum::{
    Extension, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use serde::Deserialize;

use super::{Inventory, InventoryActor, InventoryError};
use crate::auth::Submission;

#[derive(Clone, Copy)]
enum Scope {
    Device,
    Site,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    days: u8,
    reason: Option<String>,
}

pub(super) fn routes() -> Router<Inventory> {
    Router::new()
        .route(
            "/api/devices/{id}/firmware-snooze",
            post(set).delete(resume).layer(Extension(Scope::Device)),
        )
        .route(
            "/api/sites/{id}/firmware-snooze",
            post(set).delete(resume).layer(Extension(Scope::Site)),
        )
}

async fn set(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<i64>,
    body: Submission<Input>,
) -> Result<StatusCode, InventoryError> {
    save(&inventory, &actor, scope, id, Some(body.input)).await
}

async fn resume(
    State(inventory): State<Inventory>,
    Extension(actor): Extension<InventoryActor>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<i64>,
) -> Result<StatusCode, InventoryError> {
    save(&inventory, &actor, scope, id, None).await
}

async fn save(
    inventory: &Inventory,
    actor: &InventoryActor,
    scope: Scope,
    id: i64,
    input: Option<Input>,
) -> Result<StatusCode, InventoryError> {
    if !actor.is_admin() {
        return Err(InventoryError::Forbidden);
    }
    let (seconds, reason) = if let Some(input) = &input {
        let reason = input.reason.as_deref().unwrap_or_default();
        if !matches!(input.days, 7 | 14 | 30)
            || reason.chars().count() > 120
            || reason.contains(char::is_control)
        {
            return Err(InventoryError::Input);
        }
        (
            Some(i64::from(input.days) * 86400),
            Some(reason.trim()).filter(|s| !s.is_empty()),
        )
    } else {
        (None, None)
    };
    let (query, snoozed, resumed) = match scope {
        Scope::Device => (
            "UPDATE devices SET firmware_snooze_until=unixepoch()+?, firmware_snooze_reason=? WHERE id=?",
            "device.firmware_snoozed",
            "device.firmware_resumed",
        ),
        Scope::Site => (
            "UPDATE sites SET firmware_snooze_until=unixepoch()+?, firmware_snooze_reason=? WHERE id=?",
            "site.firmware_snoozed",
            "site.firmware_resumed",
        ),
    };
    let mut tx = inventory
        .store
        .database
        .begin_with("BEGIN IMMEDIATE")
        .await?;
    if sqlx::query(query)
        .bind(seconds)
        .bind(reason)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 0
    {
        return Err(InventoryError::Missing);
    }
    actor
        .record(&mut tx, if input.is_some() { snoozed } else { resumed }, id)
        .await?;
    tx.commit().await?;
    inventory.revision.send_replace(());
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{ServiceExt, body::Body, extract::Request, response::Response};
    use serde_json::json;
    use std::convert::Infallible;

    async fn send(
        mut app: impl ServiceExt<Request, Response = Response, Error = Infallible>,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> StatusCode {
        let request = Request::builder()
            .uri(path)
            .method(if body.is_some() { "POST" } else { "DELETE" })
            .header("content-type", "application/json")
            .body(Body::from(body.map_or_else(String::new, |v| v.to_string())))
            .unwrap();
        app.call(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn snooze_requires_admin_and_expires_or_resumes_on_delete() {
        let root = tempfile::tempdir().unwrap();
        let (inventory, operator, site) = super::super::tests::inventory(&root).await;
        let device = inventory
            .change(
                &operator,
                super::super::Change::SaveDevice(None, super::super::tests::device(site)),
            )
            .await
            .unwrap();
        let app = super::super::router(inventory.clone());
        let admin = app
            .clone()
            .layer(Extension(InventoryActor::admin_for_test()));
        let denied = app.layer(Extension(operator));
        for (scope, id) in [("sites", site), ("devices", device)] {
            let path = format!("/api/{scope}/{id}/firmware-snooze");
            assert_eq!(
                send(denied.clone(), &path, Some(json!({"days":7}))).await,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                send(denied.clone(), &path, None).await,
                StatusCode::FORBIDDEN
            );
            for days in [0, 1, 8, 31, 365] {
                assert_eq!(
                    send(admin.clone(), &path, Some(json!({"days":days}))).await,
                    StatusCode::BAD_REQUEST
                );
            }
            assert_eq!(
                send(
                    admin.clone(),
                    &path,
                    Some(json!({"days":7,"reason":"x".repeat(121)}))
                )
                .await,
                StatusCode::BAD_REQUEST
            );
            for days in [7, 14, 30] {
                let start = jiff::Timestamp::now().as_second();
                assert_eq!(
                    send(
                        admin.clone(),
                        &path,
                        Some(json!({"days":days,"reason":"Tower climb"}))
                    )
                    .await,
                    StatusCode::NO_CONTENT
                );
                let topology = inventory.topology().await.unwrap();
                let snapshot = topology.snapshot();
                let row = if scope == "sites" {
                    &snapshot["sites"][0]
                } else {
                    &snapshot["sites"][0]["aps"][0]
                };
                let until = row["snooze_until"].as_i64().unwrap();
                assert!(
                    (start..=jiff::Timestamp::now().as_second()).contains(&(until - days * 86400))
                );
                assert_eq!(row["snooze_reason"], "Tower climb");
                let expired = inventory
                    .topology_at(jiff::Timestamp::from_second(until).unwrap())
                    .await
                    .unwrap();
                assert!(!expired.snapshot().to_string().contains("snooze_"));
                assert_eq!(
                    send(admin.clone(), &path, None).await,
                    StatusCode::NO_CONTENT
                );
                assert!(
                    !inventory
                        .topology()
                        .await
                        .unwrap()
                        .snapshot()
                        .to_string()
                        .contains("snooze_")
                );
            }
        }
    }
}
