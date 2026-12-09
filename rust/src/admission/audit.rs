use serde_json::json;
use sqlx::SqliteConnection;

#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Accepted,
    Refused,
    NoWrite,
    Cleared,
}

impl Outcome {
    const fn detail(self) -> &'static str {
        match self {
            Self::Accepted => r#"{"result":"accepted"}"#,
            Self::Refused => r#"{"result":"refused"}"#,
            Self::NoWrite => r#"{"result":"result","write_performed":false}"#,
            Self::Cleared => r#"{"result":"cleared"}"#,
        }
    }
}

pub(crate) async fn record(
    conn: &mut SqliteConnection,
    actor: &str,
    request_id: &str,
    action: &str,
    target_id: Option<i64>,
    outcome: Outcome,
) -> sqlx::Result<()> {
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
         VALUES (?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(actor)
    .bind(request_id)
    .bind(action)
    .bind(target_id.map(|id| id.to_string()))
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

pub(crate) async fn record_attempt(
    conn: &mut SqliteConnection,
    job_id: i64,
    target_id: i64,
    result: Option<(i64, &'static str, bool)>,
) -> sqlx::Result<i64> {
    let detail = match result {
        None => json!({"result": "started", "target_id": target_id}),
        Some((attempt_id, outcome, no_write)) => {
            let mut detail = json!({
                "result": "result", "attempt_id": attempt_id, "target_id": target_id, "outcome": outcome
            });
            if no_write {
                detail["write_performed"] = json!(false);
            }
            detail
        }
    };
    sqlx::query_scalar(
        "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
         SELECT actor, request_id, 'write', job_id, ? FROM config_job_admission
         WHERE job_id = ? RETURNING id",
    )
    .bind(detail.to_string())
    .bind(job_id)
    .fetch_one(conn)
    .await
}
