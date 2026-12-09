mod scope;
mod web;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{SqliteConnection, SqlitePool};
use thiserror::Error;

use crate::auth::{Audit, AuthError, authenticate};

use self::scope::Scope;
pub(super) use web::router;

#[derive(Debug, Error)]
enum Error {
    #[error("Check the submitted standards fields.")]
    Input,
    #[error("The device does not exist.")]
    Missing,
    #[error("The assignment conflicts with a saved value, revision, or reference.")]
    Conflict,
    #[error("The standards database is unavailable.")]
    Database(#[source] sqlx::Error),
    #[error("A stored standards value is invalid.")]
    Value(#[from] serde_json::Error),
    #[error(transparent)]
    Auth(#[from] AuthError),
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        if error
            .as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_foreign_key_violation)
        {
            return Self::Conflict;
        }
        Self::Database(error)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    scope: Scope,
    fields: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    revision: i64,
    value: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretRef {
    id: String,
    version: i64,
}

type StoredValue = (Option<String>, Option<String>, Option<i64>);

fn encode(value: &Value) -> Result<StoredValue, Error> {
    if let Some(reference) = value.get("secret") {
        if value.as_object().is_none_or(|object| object.len() != 1) {
            return Err(Error::Input);
        }
        let reference = SecretRef::deserialize(reference).map_err(|_| Error::Input)?;
        if reference.id.is_empty() || reference.version <= 0 {
            return Err(Error::Input);
        }
        return Ok((None, Some(reference.id), Some(reference.version)));
    }
    Ok((Some(value.to_string()), None, None))
}

#[derive(sqlx::FromRow)]
struct Assignment {
    id: i64,
    field: String,
    scope_level: String,
    scope_id: String,
    revision: i64,
    value_json: Option<String>,
    secret_id: Option<String>,
    secret_version: Option<i64>,
}

#[derive(Serialize)]
struct Revision {
    id: i64,
    revision: i64,
}

#[derive(Default, Serialize)]
struct View {
    fields: BTreeMap<String, Value>,
    assignments: BTreeMap<String, Revision>,
    source_level: BTreeMap<String, String>,
    source_id: BTreeMap<String, String>,
    revision: BTreeMap<String, i64>,
}

impl View {
    fn with_assignments<'a>(rows: impl IntoIterator<Item = &'a Assignment>) -> Result<Self, Error> {
        let mut view = Self::default();
        for row in rows {
            let value = match &row.value_json {
                Some(value) => serde_json::from_str(value)?,
                None => json!({ "redacted": true }),
            };
            view.fields.insert(row.field.clone(), value);
            view.assignments.insert(
                row.field.clone(),
                Revision {
                    id: row.id,
                    revision: row.revision,
                },
            );
            view.source_level
                .insert(row.field.clone(), row.scope_level.clone());
            view.source_id
                .insert(row.field.clone(), row.scope_id.clone());
            view.revision.insert(row.field.clone(), row.revision);
        }
        Ok(view)
    }
}

enum Change {
    Create(Create),
    Edit(i64, Edit),
    Remove(i64, Remove),
}

async fn read(db: &SqlitePool, selector: &str) -> Result<View, Error> {
    let mut tx = db.begin().await?;
    let rows = scope::read(&mut tx, selector).await?;
    tx.commit().await?;
    View::with_assignments(&rows)
}

async fn mutate(
    db: &SqlitePool,
    token: Option<&str>,
    change: Change,
) -> Result<(View, bool), Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let actor = authenticate(&mut tx, token, true).await?.username;
    let request_id = Audit::new()?.0;
    let action = if matches!(change, Change::Remove(..)) {
        "standard.removed"
    } else {
        "standard.saved"
    };
    let mut rows = Vec::new();
    match change {
        Change::Create(create) => {
            create.scope.validate()?;
            if create.fields.is_empty() {
                return Err(Error::Input);
            }
            for (field, value) in create.fields {
                if field.is_empty() || field.trim() != field {
                    return Err(Error::Input);
                }
                rows.push(save(&mut tx, &actor, &create.scope, &field, encode(&value)?).await?);
            }
        }
        Change::Edit(id, edit) => {
            let (value, secret_id, secret_version) = encode(&edit.value)?;
            let row = sqlx::query_as(
                "UPDATE standard_assignments SET value_json = ?, secret_id = ?, secret_version = ?,
                 revision = revision + 1, actor = ?, at = unixepoch()
                 WHERE id = ? AND revision = ? RETURNING *",
            )
            .bind(value)
            .bind(secret_id)
            .bind(secret_version)
            .bind(&actor)
            .bind(id)
            .bind(edit.revision)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Conflict)?;
            rows.push((row, true));
        }
        Change::Remove(id, remove) => {
            let row = sqlx::query_as(
                "DELETE FROM standard_assignments WHERE id = ? AND revision = ? RETURNING *",
            )
            .bind(id)
            .bind(remove.revision)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Conflict)?;
            rows.push((row, true));
        }
    }

    let response = View::with_assignments(rows.iter().map(|(row, _)| row))?;
    let changes = rows
        .iter()
        .filter_map(|(row, changed)| changed.then_some(row));
    for row in changes.clone() {
        let detail = json!({
            "scope_level": row.scope_level, "scope_id": row.scope_id,
            "field": row.field, "revision": row.revision,
        });
        sqlx::query(
            "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&actor)
        .bind(&request_id)
        .bind(action)
        .bind(row.id.to_string())
        .bind(detail.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let wrote_rows = changes.clone().next().is_some();
    for row in changes {
        tracing::info!(%action, %request_id, %actor,
            scope_level = %row.scope_level, scope_id = %row.scope_id,
            field = %row.field, revision = row.revision, "standards.changed");
    }
    Ok((response, wrote_rows))
}

async fn save(
    conn: &mut SqliteConnection,
    actor: &str,
    scope: &Scope,
    field: &str,
    (value, secret_id, secret_version): StoredValue,
) -> Result<(Assignment, bool), Error> {
    let existing: Option<Assignment> = sqlx::query_as(
        "SELECT * FROM standard_assignments WHERE scope_level = ? AND scope_id = ? AND field = ?",
    )
    .bind(&scope.level)
    .bind(&scope.id)
    .bind(field)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(row) = existing {
        if row.value_json == value
            && row.secret_id == secret_id
            && row.secret_version == secret_version
        {
            return Ok((row, false));
        }
        return Err(Error::Conflict);
    }

    let row = sqlx::query_as(
        "INSERT INTO standard_assignments
         (scope_level, scope_id, field, value_json, secret_id, secret_version, actor)
         VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING *",
    )
    .bind(&scope.level)
    .bind(&scope.id)
    .bind(field)
    .bind(value)
    .bind(secret_id)
    .bind(secret_version)
    .bind(actor)
    .fetch_one(conn)
    .await?;
    Ok((row, true))
}
