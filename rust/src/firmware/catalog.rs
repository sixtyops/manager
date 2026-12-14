use std::collections::HashMap;

use axum::{Extension, Json, extract::State};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::auth::{AuthError, InventoryActor};

use super::{Error, Store};

pub(crate) async fn list_artifacts(
    State(store): State<Store>,
    actor: Option<Extension<InventoryActor>>,
) -> Result<Json<Value>, Error> {
    // Production mounting sits behind the session layer in `auth::web`; this
    // guard keeps the handler fail-closed if that layer is ever bypassed.
    let _actor = actor.ok_or_else(|| Error::Auth(AuthError::Unauthenticated))?;
    let artifacts = catalog(&store.database).await?;
    Ok(Json(json!({ "artifacts": artifacts })))
}

#[derive(Clone, Serialize)]
struct ArtifactApproval {
    vendor: String,
    model: String,
    running_version: String,
    target_version: String,
    approved_at: Option<i64>,
}

async fn catalog(db: &SqlitePool) -> Result<Vec<Value>, Error> {
    // Audit rows record the artifact/approval id as the target (see
    // `firmware.upload` in `install_blob` and `firmware.approve` in
    // `approve`); also accept the sha256 as a target so a sha-targeted
    // audit row still resolves. The correlated `LIMIT 1` subqueries pick
    // the newest audit row, so duplicate audit events never duplicate
    // artifacts or approvals.
    let rows = sqlx::query_as::<_, (i64, String, String, i64, Option<i64>, Option<String>)>(
        "SELECT fa.id, fa.sha256, fa.filename, fa.size AS size_bytes, \
         (SELECT at FROM audit_events \
          WHERE action = 'firmware.upload' \
            AND (target = CAST(fa.id AS TEXT) OR target = fa.sha256) \
          ORDER BY id DESC LIMIT 1) AS uploaded_at, \
         (SELECT actor FROM audit_events \
          WHERE action = 'firmware.upload' \
            AND (target = CAST(fa.id AS TEXT) OR target = fa.sha256) \
          ORDER BY id DESC LIMIT 1) AS uploaded_by \
         FROM firmware_artifacts fa \
         ORDER BY COALESCE(uploaded_at, 0) DESC, fa.sha256 ASC \
         LIMIT 200",
    )
    .fetch_all(db)
    .await?;
    let approvals_by_sha256 = approvals_by_sha256(db).await?;
    let mut artifacts = Vec::with_capacity(rows.len());
    for (id, sha256, filename, size_bytes, uploaded_at, uploaded_by) in rows {
        let approvals = approvals_by_sha256
            .get(&sha256)
            .cloned()
            .unwrap_or_default();
        artifacts.push(json!({
            "id": id,
            "sha256": sha256,
            "filename": filename,
            "size_bytes": size_bytes,
            "uploaded_at": uploaded_at,
            "uploaded_by": uploaded_by,
            "approvals": approvals,
        }));
    }
    Ok(artifacts)
}

async fn approvals_by_sha256(
    db: &SqlitePool,
) -> Result<HashMap<String, Vec<ArtifactApproval>>, Error> {
    let rows = sqlx::query_as::<_, (String, String, String, String, String, Option<i64>)>(
        "SELECT p.sha256, p.vendor, p.model, p.running_version, p.target_version, \
         (SELECT at FROM audit_events \
          WHERE action IN ('firmware.approve', 'firmware.approve_downgrade') \
            AND (target = CAST(p.id AS TEXT) OR target = p.sha256) \
          ORDER BY id DESC LIMIT 1) AS approved_at \
         FROM firmware_approvals p \
         ORDER BY p.id",
    )
    .fetch_all(db)
    .await?;
    let mut grouped: HashMap<String, Vec<ArtifactApproval>> = HashMap::new();
    for (sha256, vendor, model, running_version, target_version, approved_at) in rows {
        grouped.entry(sha256).or_default().push(ArtifactApproval {
            vendor,
            model,
            running_version,
            target_version,
            approved_at,
        });
    }
    Ok(grouped)
}

#[cfg(test)]
mod tests {
    use axum::{Router, ServiceExt, body::Body, extract::Request, http::StatusCode, routing::get};
    use std::convert::Infallible;

    use super::*;
    use crate::{auth::InventoryActor, bootstrap::storage::Database, recovery::SecretStore};

    async fn open_store(root: &std::path::Path) -> Store {
        let db_path = root.join("data/manager.db");
        let database = Database::open(&db_path).await.unwrap();
        let recovery = SecretStore::open(
            database.pool().clone(),
            root.join("keys"),
            root.join("backups"),
        )
        .await
        .unwrap();
        Store::open(recovery, &db_path).await.unwrap()
    }

    fn app(store: Store, authenticated: bool) -> Router {
        if authenticated {
            app_with_actor(store, InventoryActor::for_test())
        } else {
            Router::new()
                .route("/api/firmware/artifacts", get(list_artifacts))
                .with_state(store)
        }
    }

    fn app_with_actor(store: Store, actor: InventoryActor) -> Router {
        Router::new()
            .route("/api/firmware/artifacts", get(list_artifacts))
            .with_state(store)
            .layer(axum::Extension(actor))
    }

    async fn fetch_catalog(
        mut app: impl ServiceExt<Request, Response = axum::response::Response, Error = Infallible>,
    ) -> (StatusCode, Value) {
        let response = app
            .call(
                Request::get("/api/firmware/artifacts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    #[tokio::test]
    async fn unauthenticated_request_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let store = open_store(root.path()).await;
        let (status, _body) = fetch_catalog(app(store, false)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn empty_catalog_returns_empty_list() {
        let root = tempfile::tempdir().unwrap();
        let store = open_store(root.path()).await;
        let (status, body) = fetch_catalog(app(store, true)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "artifacts": [] }));
    }

    #[tokio::test]
    async fn catalog_returns_artifact_with_approval_and_no_disk_path() {
        let root = tempfile::tempdir().unwrap();
        let store = open_store(root.path()).await;
        let sha256 = "a".repeat(64);
        sqlx::query(
            "INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, 'tna-30x.bin', 12345)",
        )
        .bind(&sha256)
        .execute(&store.database)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO audit_events (actor, request_id, action, target, at) \
             VALUES ('test-operator', 'req-upload', 'firmware.upload', \
             (SELECT CAST(id AS TEXT) FROM firmware_artifacts WHERE sha256 = ?), 1700000000)",
        )
        .bind(&sha256)
        .execute(&store.database)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO firmware_approvals (sha256, vendor, model, running_version, target_version) \
             VALUES (?, 'tachyon', 'TNA-301', '1.0', '1.1')",
        )
        .bind(&sha256)
        .execute(&store.database)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO audit_events (actor, request_id, action, target, at) \
             VALUES ('test-admin', 'req-approve', 'firmware.approve', \
             (SELECT CAST(id AS TEXT) FROM firmware_approvals WHERE sha256 = ?), 1700000100)",
        )
        .bind(&sha256)
        .execute(&store.database)
        .await
        .unwrap();

        let (status, body) = fetch_catalog(app(store, true)).await;
        assert_eq!(status, StatusCode::OK);
        let artifacts = body["artifacts"].as_array().unwrap();
        assert_eq!(artifacts.len(), 1);
        let artifact = &artifacts[0];
        assert_eq!(artifact["sha256"], sha256);
        assert_eq!(artifact["filename"], "tna-30x.bin");
        assert_eq!(artifact["size_bytes"], 12345);
        assert_eq!(artifact["uploaded_at"], 1_700_000_000);
        assert_eq!(artifact["uploaded_by"], "test-operator");
        let approvals = artifact["approvals"].as_array().unwrap();
        assert_eq!(approvals.len(), 1);
        assert_eq!(approvals[0]["vendor"], "tachyon");
        assert_eq!(approvals[0]["model"], "TNA-301");
        assert_eq!(approvals[0]["running_version"], "1.0");
        assert_eq!(approvals[0]["target_version"], "1.1");
        assert_eq!(approvals[0]["approved_at"], 1_700_000_100);
        let rendered = body.to_string();
        assert!(
            !rendered.contains(".firmware"),
            "catalog must not expose disk paths: {rendered}"
        );
    }

    #[tokio::test]
    async fn duplicate_audit_events_do_not_duplicate_artifacts_or_approvals() {
        let root = tempfile::tempdir().unwrap();
        let store = open_store(root.path()).await;
        let sha256 = "b".repeat(64);
        sqlx::query(
            "INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, 'tna-30x.bin', 12345)",
        )
        .bind(&sha256)
        .execute(&store.database)
        .await
        .unwrap();
        for (request_id, actor, at) in [
            ("req-upload-1", "first-operator", 1_700_000_000_i64),
            ("req-upload-2", "second-operator", 1_700_000_500),
        ] {
            sqlx::query(
                "INSERT INTO audit_events (actor, request_id, action, target, at) \
                 VALUES (?, ?, 'firmware.upload', \
                 (SELECT CAST(id AS TEXT) FROM firmware_artifacts WHERE sha256 = ?), ?)",
            )
            .bind(actor)
            .bind(request_id)
            .bind(&sha256)
            .bind(at)
            .execute(&store.database)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO firmware_approvals (sha256, vendor, model, running_version, target_version) \
             VALUES (?, 'tachyon', 'TNA-301', '1.0', '1.1')",
        )
        .bind(&sha256)
        .execute(&store.database)
        .await
        .unwrap();
        for (request_id, at) in [
            ("req-approve-1", 1_700_000_600_i64),
            ("req-approve-2", 1_700_000_900),
        ] {
            sqlx::query(
                "INSERT INTO audit_events (actor, request_id, action, target, at) \
                 VALUES ('test-admin', ?, 'firmware.approve', \
                 (SELECT CAST(id AS TEXT) FROM firmware_approvals WHERE sha256 = ?), ?)",
            )
            .bind(request_id)
            .bind(&sha256)
            .bind(at)
            .execute(&store.database)
            .await
            .unwrap();
        }

        let (status, body) = fetch_catalog(app(store, true)).await;
        assert_eq!(status, StatusCode::OK);
        let artifacts = body["artifacts"].as_array().unwrap();
        assert_eq!(
            artifacts.len(),
            1,
            "duplicate upload audits must not duplicate artifacts: {body}"
        );
        let artifact = &artifacts[0];
        assert_eq!(artifact["uploaded_at"], 1_700_000_500);
        assert_eq!(artifact["uploaded_by"], "second-operator");
        let approvals = artifact["approvals"].as_array().unwrap();
        assert_eq!(
            approvals.len(),
            1,
            "duplicate approve audits must not duplicate approvals: {body}"
        );
        assert_eq!(approvals[0]["approved_at"], 1_700_000_900);
    }

    #[tokio::test]
    async fn artifact_without_audit_event_returns_null_upload_fields() {
        let root = tempfile::tempdir().unwrap();
        let store = open_store(root.path()).await;
        let sha256 = "c".repeat(64);
        sqlx::query(
            "INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, 'tna-30x.bin', 12345)",
        )
        .bind(&sha256)
        .execute(&store.database)
        .await
        .unwrap();

        let (status, body) = fetch_catalog(app(store, true)).await;
        assert_eq!(status, StatusCode::OK);
        let artifacts = body["artifacts"].as_array().unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0]["sha256"], sha256);
        assert!(
            artifacts[0]["uploaded_at"].is_null(),
            "missing audit must yield null uploaded_at: {body}"
        );
        assert!(
            artifacts[0]["uploaded_by"].is_null(),
            "missing audit must yield null uploaded_by: {body}"
        );
        assert_eq!(artifacts[0]["approvals"], json!([]));
    }

    #[tokio::test]
    async fn viewer_session_gets_ok() {
        let root = tempfile::tempdir().unwrap();
        let store = open_store(root.path()).await;
        let (status, body) =
            fetch_catalog(app_with_actor(store, InventoryActor::viewer_for_test())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "artifacts": [] }));
    }
}
