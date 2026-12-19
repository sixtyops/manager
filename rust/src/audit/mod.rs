//! Read-only audit pages with an allowlist of public fields.

use axum::{Form, Json, Router, extract::State, routing::get};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::auth::AuthError;

/// Whether an external audit sink has validated startup configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AuditSinkStatus {
    Disabled,
    Configured,
}

impl AuditSinkStatus {
    pub(crate) fn is_configured(self) -> bool {
        self == Self::Configured
    }
}

#[derive(Deserialize)]
struct Page {
    limit: Option<u32>,
    offset: Option<u32>,
    action: Option<String>,
    username: Option<String>,
}

#[derive(sqlx::FromRow)]
struct AuditRow {
    id: i64,
    at: i64,
    actor: Option<String>,
    action: String,
    result: Option<String>,
    no_write: bool,
    job_id: Option<i64>,
    attempt_id: Option<i64>,
    target_id: Option<i64>,
    target_device_id: Option<String>,
}

async fn page(pool: &SqlitePool, input: Page, key: &'static str) -> Result<Json<Value>, AuthError> {
    let mut tx = pool.begin().await?;
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE (?1 IS NULL OR action = ?1)
         AND (?2 IS NULL OR actor = ?2 COLLATE NOCASE)",
    )
    .bind(&input.action)
    .bind(&input.username)
    .fetch_one(&mut *tx)
    .await?;
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT id, at, actor, action,
         CASE WHEN action = 'session.rejected' THEN 'refused'
              WHEN json_valid(detail_json) THEN
                  CASE json_extract(detail_json, '$.result')
                      WHEN 'accepted' THEN 'accepted'
                      WHEN 'refused' THEN 'refused'
                      WHEN 'result' THEN 'result'
                      WHEN 'started' THEN 'started'
                      WHEN 'cleared' THEN 'cleared'
                  END
         END AS result,
         CASE WHEN json_valid(detail_json)
              THEN json_type(detail_json, '$.write_performed') = 'false'
         END IS TRUE AS no_write,
         CASE WHEN action = 'write' AND json_valid(detail_json)
               AND json_type(detail_json, '$.target_id') = 'integer'
              THEN CAST(target AS INTEGER) END AS job_id,
         CASE WHEN action = 'write' AND json_valid(detail_json)
               AND json_type(detail_json, '$.target_id') = 'integer'
              THEN CASE json_extract(detail_json, '$.result')
                   WHEN 'started' THEN id
                   WHEN 'result' THEN json_extract(detail_json, '$.attempt_id')
                   END
         END AS attempt_id,
         CASE WHEN action = 'write' AND json_valid(detail_json)
               AND json_type(detail_json, '$.target_id') = 'integer'
              THEN json_extract(detail_json, '$.target_id') END AS target_id,
         CASE WHEN action = 'write' AND json_valid(detail_json)
              THEN json_extract(detail_json, '$.target_device_id') END AS target_device_id
         FROM audit_events WHERE (?1 IS NULL OR action = ?1)
         AND (?2 IS NULL OR actor = ?2 COLLATE NOCASE)
         ORDER BY id DESC LIMIT ?3 OFFSET ?4",
    )
    .bind(input.action)
    .bind(input.username)
    .bind(input.limit.unwrap_or(100).clamp(1, 100))
    .bind(input.offset.unwrap_or(0))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let entries: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let target_type = match row.action.split('.').next() {
                Some("settings") => Some("settings"),
                Some("device") => Some("device"),
                Some("site") => Some("site"),
                Some("user") => Some("user"),
                Some("write" | "lease") => Some("config_job"),
                Some("stop") => Some("config_stop"),
                _ => None,
            };
            let mut entry = json!({
                "id": row.id,
                "timestamp": row.at,
                "actor": row.actor,
                "username": row.actor,
                "action": row.action,
                "result": row.result,
                "target_type": target_type,
            });
            if row.action == "write" && row.result.as_deref() == Some("result") && row.no_write {
                entry["write_performed"] = json!(false);
            }
            if let (Some(job), Some(attempt)) = (row.job_id, row.attempt_id) {
                entry["job_id"] = json!(job);
                entry["attempt_id"] = json!(attempt);
            }
            if let Some(target) = row.target_id {
                entry["target_id"] = json!(target);
            }
            if let Some(target) = row.target_device_id {
                entry["target_device_id"] = json!(target);
            }
            entry
        })
        .collect();
    Ok(Json(json!({ key: entries, "total": total })))
}

/// Mount these routes under the administrator middleware.
pub(crate) fn router(pool: SqlitePool) -> Router {
    Router::new()
        .route(
            "/api/audit",
            get(async |State(pool): State<SqlitePool>, Form(input)| {
                page(&pool, input, "items").await
            }),
        )
        .route(
            "/api/audit-log",
            get(async |State(pool): State<SqlitePool>, Form(input)| {
                page(&pool, input, "entries").await
            }),
        )
        .with_state(pool)
}

#[cfg(test)]
mod tests;
