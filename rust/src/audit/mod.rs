//! Audit records and public audit pages.

use axum::{Form, Json, Router, extract::State, routing::get};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{SqliteConnection, SqlitePool};

use crate::auth::AuthError;

#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Accepted,
    Refused,
    NoWrite,
    Started,
    Cleared,
}

impl Outcome {
    const fn detail(self) -> &'static str {
        match self {
            Self::Accepted => r#"{"result":"accepted"}"#,
            Self::Refused => r#"{"result":"refused"}"#,
            Self::NoWrite => r#"{"result":"result","write_performed":false}"#,
            Self::Started => r#"{"result":"started"}"#,
            Self::Cleared => r#"{"result":"cleared"}"#,
        }
    }
}

pub(crate) async fn record(
    conn: &mut SqliteConnection,
    actor: &str,
    request_id: &str,
    action: &str,
    job_id: Option<i64>,
    outcome: Outcome,
) -> sqlx::Result<()> {
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
         VALUES (?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(actor)
    .bind(request_id)
    .bind(action)
    .bind(job_id.map(|id| id.to_string()))
    .bind(outcome.detail())
    .fetch_one(conn)
    .await?;
    Ok(())
}

pub(crate) async fn refuse_pending(conn: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
         SELECT a.actor, a.request_id, 'write', j.id, outcomes.detail
         FROM queue_jobs j JOIN config_job_admission a ON a.job_id = j.id
         CROSS JOIN (SELECT ? AS detail UNION ALL SELECT ?) outcomes
         WHERE j.state IN ('queued', 'claimed')",
    )
    .bind(Outcome::Refused.detail())
    .bind(Outcome::NoWrite.detail())
    .execute(conn)
    .await?;
    Ok(())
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
         END IS TRUE AS no_write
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
