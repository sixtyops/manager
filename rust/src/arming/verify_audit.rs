use axum::{Json, extract::State};
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};
use url::Url;

use super::web::Web;
use crate::{
    arming::verify_assertion,
    auth::{Admin, AuthError},
    bootstrap::connectors::AuditSinkStatus,
};

pub(super) async fn verify_audit(
    State(web): State<Web>,
    admin: axum::Extension<Admin>,
) -> Result<Json<Value>, AuthError> {
    let result = inspect(&web.pool, &web.origin, web.audit_sink_status).await?;
    if result["verified"] == false {
        let mut tx = web.pool.begin_with("BEGIN IMMEDIATE").await?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_events WHERE action='security.unsigned_write_detected' AND target='manager-writes' AND detail_json=?)").bind(result.to_string()).fetch_one(&mut *tx).await?;
        if !exists {
            sqlx::query("INSERT INTO audit_events(actor,request_id,action,target,detail_json) VALUES(?,?,'security.unsigned_write_detected','manager-writes',?)")
                .bind(admin.username()).bind(admin.request_id()).bind(result.to_string()).execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }
    Ok(Json(result))
}

async fn inspect(
    pool: &SqlitePool,
    origin: &Url,
    audit_sink_status: AuditSinkStatus,
) -> Result<Value, AuthError> {
    let rows = sqlx::query("SELECT g.id,g.sign_count,g.assertion_client_data_json,g.assertion_authenticator_data,g.assertion_signature,g.assertion_credential_id,g.assertion_challenge,g.plan_digest,g.window_key,k.public_key_sec1 FROM armed_grants g JOIN hardware_keys k ON k.id=g.key_id ORDER BY g.id").fetch_all(pool).await?;
    let mut checked = 0;
    let mut legacy = 0;
    let mut valid = Vec::new();
    let mut legacy_ids = Vec::new();
    let mut invalid = Vec::new();
    for row in rows {
        let id: i64 = row.get("id");
        let client: Option<Vec<u8>> = row.get("assertion_client_data_json");
        let auth: Option<Vec<u8>> = row.get("assertion_authenticator_data");
        let signature: Option<Vec<u8>> = row.get("assertion_signature");
        let credential: Option<Vec<u8>> = row.get("assertion_credential_id");
        let challenge: Option<Vec<u8>> = row.get("assertion_challenge");
        let (Some(client), Some(auth), Some(signature), Some(_credential), Some(challenge)) =
            (client, auth, signature, credential, challenge)
        else {
            legacy += 1;
            legacy_ids.push(id);
            continue;
        };
        checked += 1;
        let key: Vec<u8> = row.get("public_key_sec1");
        let count: i64 = row.get("sign_count");
        if verify_assertion(
            origin,
            &challenge,
            &client,
            &auth,
            &signature,
            &key,
            count.saturating_sub(1),
        )
        .is_ok()
        {
            valid.push((
                id,
                row.get::<String, _>("plan_digest"),
                row.get::<String, _>("window_key"),
            ));
        } else {
            invalid.push(json!({"id":id}));
        }
    }
    let mut unsigned = Vec::new();
    for row in sqlx::query("SELECT id,window_key FROM firmware_rollouts WHERE status!='queued'")
        .fetch_all(pool)
        .await?
    {
        let id: i64 = row.get("id");
        let window: String = row.get("window_key");
        let bound: Option<i64> = sqlx::query_scalar(
            "SELECT grant_id FROM armed_grant_dispatch_bindings WHERE job_kind=? AND job_id=?",
        )
        .bind(super::DispatchJobKind::FirmwareRollout.as_str())
        .bind(id)
        .fetch_optional(pool)
        .await?;
        if !bound.is_some_and(|gid| {
            valid.iter().any(|(g, _, w)| *g == gid && w == &window) || legacy_ids.contains(&gid)
        }) {
            unsigned.push(json!({"kind":"firmware_rollouts","id":id}));
        }
    }
    for row in
        sqlx::query("SELECT job_id FROM config_job_stages WHERE state NOT IN ('pending','queued')")
            .fetch_all(pool)
            .await?
    {
        let id: i64 = row.get("job_id");
        let bound: Option<i64> = sqlx::query_scalar(
            "SELECT grant_id FROM armed_grant_dispatch_bindings WHERE job_kind=? AND job_id=?",
        )
        .bind(super::DispatchJobKind::ConfigJob.as_str())
        .bind(id)
        .fetch_optional(pool)
        .await?;
        if !bound
            .is_some_and(|gid| valid.iter().any(|(g, _, _)| *g == gid) || legacy_ids.contains(&gid))
        {
            unsigned.push(json!({"kind":"config_job_stages","id":id}));
        }
    }
    for row in sqlx::query("SELECT a.id,a.grant_id FROM firmware_attempts a WHERE NOT EXISTS(SELECT 1 FROM firmware_rollout_devices d WHERE d.attempt_id=a.id)").fetch_all(pool).await? {
        let id: i64 = row.get("id");
        let grant_id: Option<i64> = row.get("grant_id");
        if !grant_id.is_some_and(|gid| valid.iter().any(|(g,_,_)| *g == gid) || legacy_ids.contains(&gid)) {
            unsigned.push(json!({"kind":"firmware_attempts","id":id}));
        }
    }
    let configured = audit_sink_status.is_configured();
    let verified = invalid.is_empty() && unsigned.is_empty() && legacy == 0;
    Ok(
        json!({"verified":verified,"checked_grants":checked,"legacy_unproven_grants":legacy,"invalid_grants":invalid,"unsigned_manager_writes":unsigned,"syslog_configured":configured}),
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use p256::ecdsa::{SigningKey, signature::Signer};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use url::Url;

    use super::{AuditSinkStatus, inspect};
    use crate::bootstrap::storage::Database;

    async fn db() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let database = Database::open(&dir.path().join("manager.db"))
            .await
            .unwrap();
        (dir, database)
    }

    async fn signed_grant(
        database: &Database,
    ) -> (i64, SigningKey, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        let pool = database.pool();
        sqlx::query(
            "INSERT INTO users(username,password_hash,role) VALUES('alex.smith','x','admin')",
        )
        .execute(pool)
        .await
        .unwrap();
        let uid: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username='alex.smith'")
            .fetch_one(pool)
            .await
            .unwrap();
        let key = SigningKey::from_bytes((&[19_u8; 32]).into()).unwrap();
        let challenge = b"audit-test-challenge".to_vec();
        let client = serde_json::to_vec(&json!({"type":"webauthn.get","challenge":URL_SAFE_NO_PAD.encode(&challenge),"origin":"https://manager.example"})).unwrap();
        let mut auth = Sha256::digest(b"manager.example").to_vec();
        auth.push(5);
        auth.extend(1_u32.to_be_bytes());
        let mut signed = auth.clone();
        signed.extend(Sha256::digest(&client));
        let signature: p256::ecdsa::Signature = key.sign(&signed);
        let signature = signature.to_der().as_bytes().to_vec();
        let credential = b"credential-id".to_vec();
        sqlx::query("INSERT INTO hardware_keys(user_id,credential_id,public_key_sec1,label,sign_count) VALUES(?,?,?,?,1)")
            .bind(uid).bind(&credential).bind(key.verifying_key().to_sec1_point(false).as_bytes()).bind("test key").execute(pool).await.unwrap();
        let key_id: i64 = sqlx::query_scalar("SELECT id FROM hardware_keys LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO armed_grants(plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at,assertion_client_data_json,assertion_authenticator_data,assertion_signature,assertion_credential_id,assertion_challenge) VALUES('digest','2026-12-12',?,?,1,unixepoch(),unixepoch()+3600,?,?,?,?,?)")
            .bind(key_id).bind(uid).bind(&client).bind(&auth).bind(&signature).bind(&credential).bind(&challenge).execute(pool).await.unwrap();
        let grant_id: i64 = sqlx::query_scalar("SELECT id FROM armed_grants LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
        (grant_id, key, client, auth, signature, challenge)
    }

    async fn rollout(database: &Database, status: &str) -> i64 {
        sqlx::query("INSERT INTO firmware_rollouts(status,window_key,cutoff_utc_ms,ramp_ordinal,job_id) VALUES(?, '2026-12-12', 1, 1, 'job')")
            .bind(status).execute(database.pool()).await.unwrap().last_insert_rowid()
    }

    #[tokio::test]
    async fn reports_injected_audit_sink_status() {
        let (_dir, database) = db().await;
        let origin = Url::parse("https://manager.example").unwrap();
        for (status, configured) in [
            (AuditSinkStatus::Disabled, false),
            (AuditSinkStatus::Configured, true),
        ] {
            let result = inspect(database.pool(), &origin, status).await.unwrap();
            assert_eq!(result["syslog_configured"], configured);
            assert_eq!(result["verified"], true);
        }
    }

    #[tokio::test]
    async fn valid_signed_grant_bound_rollout_verifies() {
        let (_dir, database) = db().await;
        let (grant_id, _, _, _, _, _) = signed_grant(&database).await;
        let rollout_id = rollout(&database, "running").await;
        sqlx::query("INSERT INTO armed_grant_dispatch_bindings(grant_id,job_kind,job_id) VALUES(?,'firmware_rollout',?)")
            .bind(grant_id)
            .bind(rollout_id)
            .execute(database.pool())
            .await
            .unwrap();
        let result = inspect(
            database.pool(),
            &Url::parse("https://manager.example").unwrap(),
            AuditSinkStatus::Disabled,
        )
        .await
        .unwrap();
        assert_eq!(result["verified"], true);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action='security.unsigned_write_detected'",
        )
        .fetch_one(database.pool())
        .await
        .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn firmware_binding_cannot_authorize_or_sign_config_with_same_id()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::arming::{
            DispatchJobKind, bind_dispatch_grant, require_active_grant, rollout_grant_is_active,
        };
        let (_dir, database) = db().await;
        signed_grant(&database).await;
        let id = rollout(&database, "running").await;
        assert_eq!(id, 1);
        let mut conn = database.pool().acquire().await?;
        let window = "2026-12-12";
        bind_dispatch_grant(
            &mut conn,
            "digest",
            window,
            DispatchJobKind::FirmwareRollout,
            id,
            true,
        )
        .await?;
        assert!(matches!(
            require_active_grant(&mut conn, "digest", window, DispatchJobKind::ConfigJob, id).await,
            Err(crate::arming::ArmingError::Rejected)
        ));
        assert!(
            !rollout_grant_is_active(&mut conn, "digest", window, DispatchJobKind::ConfigJob, id)
                .await?
        );
        sqlx::query("INSERT INTO queue_jobs(id,operation_key,site_id,state,created_at,updated_at) VALUES(1,'config','1','done',1,1)").execute(&mut *conn).await?;
        sqlx::query("INSERT INTO config_job_admission(job_id,actor_id,actor,request_id,intent_digest,intent_json,target_ids) VALUES(1,1,'admin','request',zeroblob(32),'{}','[]')").execute(&mut *conn).await?;
        sqlx::query("INSERT INTO config_job_stages(job_id,state,stage_targets_json,updated_at) VALUES(1,'complete','[]',unixepoch())").execute(&mut *conn).await?;
        drop(conn);
        let result = inspect(
            database.pool(),
            &Url::parse("https://manager.example")?,
            AuditSinkStatus::Disabled,
        )
        .await?;
        assert_eq!(
            result["unsigned_manager_writes"],
            json!([{"kind":"config_job_stages","id":1}])
        );
        Ok(())
    }

    #[tokio::test]
    async fn tampered_signature_is_reported_by_grant_id() {
        let (_dir, database) = db().await;
        let (grant_id, _, _, _, mut signature, _) = signed_grant(&database).await;
        let last = signature.len() - 1;
        signature[last] ^= 1;
        sqlx::query("UPDATE armed_grants SET assertion_signature=? WHERE id=?")
            .bind(signature)
            .bind(grant_id)
            .execute(database.pool())
            .await
            .unwrap();
        let result = inspect(
            database.pool(),
            &Url::parse("https://manager.example").unwrap(),
            AuditSinkStatus::Disabled,
        )
        .await
        .unwrap();
        assert_eq!(result["verified"], false);
        assert_eq!(result["invalid_grants"][0]["id"], grant_id);
    }

    #[tokio::test]
    async fn unsigned_rollout_and_stage_are_reported() {
        let (_dir, database) = db().await;
        let rollout_id = rollout(&database, "running").await;
        let mut conn = database.pool().acquire().await.unwrap();
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("INSERT INTO config_job_stages(job_id,state,stage_targets_json,updated_at) VALUES(999,'complete','[]',unixepoch())").execute(&mut *conn).await.unwrap();
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&mut *conn)
            .await
            .unwrap();
        let origin = Url::parse("https://manager.example").unwrap();
        let first = inspect(database.pool(), &origin, AuditSinkStatus::Disabled)
            .await
            .unwrap();
        assert_eq!(first["verified"], false);
        let writes = first["unsigned_manager_writes"].as_array().unwrap();
        assert!(
            writes
                .iter()
                .any(|item| item["kind"] == "firmware_rollouts" && item["id"] == rollout_id)
        );
        assert!(
            writes
                .iter()
                .any(|item| item["kind"] == "config_job_stages" && item["id"] == 999)
        );
        for _ in 0..2 {
            let detail = first.to_string();
            let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_events WHERE action='security.unsigned_write_detected' AND target='manager-writes' AND detail_json=?)").bind(&detail).fetch_one(database.pool()).await.unwrap();
            if !exists {
                sqlx::query("INSERT INTO audit_events(actor,request_id,action,target,detail_json) VALUES('alex.smith','test','security.unsigned_write_detected','manager-writes',?)").bind(detail).execute(database.pool()).await.unwrap();
            }
        }
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action='security.unsigned_write_detected'",
        )
        .fetch_one(database.pool())
        .await
        .unwrap();
        assert_eq!(count, 1);
    }
}
