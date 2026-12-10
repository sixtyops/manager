pub mod capability;
pub(crate) mod drift;
mod groups;
pub mod presets;
pub(crate) mod scope;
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
pub(crate) enum Error {
    #[error("Check the submitted standards fields.")]
    Input,
    #[error("The device does not exist.")]
    Missing,
    #[error("The AP group does not exist.")]
    GroupMissing,
    #[error("The change conflicts with a saved value, revision, or reference.")]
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
            .is_some_and(|error| error.is_foreign_key_violation() || error.is_unique_violation())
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
pub(crate) struct Assignment {
    id: i64,
    pub(crate) field: String,
    pub(crate) scope_level: String,
    scope_id: String,
    revision: i64,
    value_json: Option<String>,
    secret_id: Option<String>,
    secret_version: Option<i64>,
}

pub(crate) async fn scheduler_ntp_intent_matches(
    conn: &mut SqliteConnection,
    device_id: i64,
    revision: i64,
    assignment_id: i64,
    expected: &Value,
) -> Result<bool, Error> {
    let rows = scope::read(conn, &format!("device:{device_id}")).await?;
    let Some(assignment) = rows.iter().rev().find(|row| row.field == "ntp") else {
        return Ok(false);
    };
    Ok(assignment.identity() == (assignment_id, revision)
        && assignment.preview_value()? == *expected)
}

pub(crate) async fn scheduler_firmware_fresh_until(
    conn: &mut SqliteConnection,
    device_id: i64,
    firmware: &str,
    now: jiff::Timestamp,
) -> Result<Option<i64>, sqlx::Error> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT d.last_seen_at, s.expires_at FROM devices d
         JOIN inventory_device_state s ON s.id = d.id
         WHERE d.id = ? AND d.vendor = 'tachyon' COLLATE NOCASE
           AND d.role = 'ap' AND d.firmware_version = ?
           AND d.last_seen_at > ? AND d.last_seen_at <= ? AND s.expires_at > ?",
    )
    .bind(device_id)
    .bind(firmware)
    .bind(now.as_second() - 180)
    .bind(now.as_second())
    .bind(now.as_second())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|(seen, _)| (seen + 180) * 1_000))
}

impl Assignment {
    pub(crate) fn identity(&self) -> (i64, i64) {
        (self.id, self.revision)
    }

    pub(crate) fn preview_value(&self) -> Result<Value, Error> {
        match &self.value_json {
            Some(value) => Ok(serde_json::from_str(value)?),
            None => {
                Ok(json!({ "secret": { "id": self.secret_id, "version": self.secret_version } }))
            }
        }
    }
}

#[cfg(test)]
mod scheduler_intent_tests {
    use super::*;
    use crate::bootstrap::storage::MIGRATIONS;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn fixture() -> (tempfile::NamedTempFile, SqlitePool) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(file.path())
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        MIGRATIONS.run(&pool).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO sites (id, name) VALUES (1, 'test');
             INSERT INTO secret_versions VALUES ('fixture', 1, 'verified', 1, 'fixture');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (7, '192.0.2.7', 1, 'tachyon', 'TNA-301', 'ap', 'fixture', 1);
             INSERT INTO standard_assignments
                (id, scope_level, scope_id, field, value_json, revision, actor)
             VALUES (3, 'global', 'all', 'ntp', '\"192.0.2.10\"', 4, 'operator');",
        )
        .execute(&pool)
        .await
        .unwrap();
        (file, pool)
    }

    #[tokio::test]
    async fn scheduler_intent_matches_only_the_current_effective_assignment() {
        let (_file, pool) = fixture().await;
        let mut conn = pool.acquire().await.unwrap();
        let matches =
            scheduler_ntp_intent_matches(&mut conn, 7, 4, 3, &serde_json::json!("192.0.2.10"))
                .await
                .unwrap();
        assert!(matches);
        for (revision, assignment, desired) in [
            (5, 3, serde_json::json!("192.0.2.10")),
            (4, 9, serde_json::json!("192.0.2.10")),
            (4, 3, serde_json::json!("192.0.2.11")),
        ] {
            assert!(
                !scheduler_ntp_intent_matches(&mut conn, 7, revision, assignment, &desired)
                    .await
                    .unwrap()
            );
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::password, bootstrap::storage::Database};

    pub(super) async fn admin_session(db: &SqlitePool) -> Result<String, AuthError> {
        let token = password::random_id()?;
        let user: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role)
             VALUES ('admin', '', 'admin') RETURNING id",
        )
        .fetch_one(db)
        .await?;
        sqlx::query("INSERT INTO sessions VALUES (?, ?, unixepoch() + 600, NULL)")
            .bind(password::digest(&token).as_slice())
            .bind(user)
            .execute(db)
            .await?;
        Ok(token)
    }

    fn create_global(fields: BTreeMap<String, Value>) -> Change {
        Change::Create(Create {
            scope: Scope {
                level: "global".into(),
                id: "all".into(),
            },
            fields,
        })
    }

    #[tokio::test]
    async fn changes_audit_only_committed_revisions_without_values_or_references()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let database = Database::open(&dir.path().join("data/manager.db")).await?;
        let db = database.pool();
        let session = admin_session(db).await?;
        let token = Some(session.as_str());

        let ntp = BTreeMap::from([("ntp".into(), json!("192.0.2.20"))]);
        let (view, _) = mutate(db, token, create_global(ntp.clone())).await?;
        let ntp_id = view.assignments["ntp"].id;
        assert!(!mutate(db, token, create_global(ntp)).await?.1);
        mutate(
            db,
            token,
            Change::Edit(
                ntp_id,
                Edit {
                    revision: 1,
                    value: json!("192.0.2.21"),
                },
            ),
        )
        .await?;
        mutate(db, token, Change::Remove(ntp_id, Remove { revision: 2 })).await?;

        sqlx::query(
            "INSERT INTO secret_versions (secret_id, version, state, generation, ciphertext)
             VALUES ('audit-test-reference', 1, 'pending', 1, '')",
        )
        .execute(db)
        .await?;
        let reference = json!({"secret": {"id": "audit-test-reference", "version": 1}});
        let (view, _) = mutate(
            db,
            token,
            create_global(BTreeMap::from([("snmp".into(), reference)])),
        )
        .await?;
        let snmp_id = view.assignments["snmp"].id;

        let events: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT action, actor, target, detail_json FROM audit_events ORDER BY id",
        )
        .fetch_all(db)
        .await?;
        let expected = [
            ("standard.saved", ntp_id, "ntp", 1),
            ("standard.saved", ntp_id, "ntp", 2),
            ("standard.removed", ntp_id, "ntp", 2),
            ("standard.saved", snmp_id, "snmp", 1),
        ];
        assert_eq!(events.len(), expected.len());
        for ((action, actor, target, detail), (kind, id, field, revision)) in
            events.into_iter().zip(expected)
        {
            assert_eq!(action, kind);
            assert_eq!(actor, "admin");
            assert_eq!(target, id.to_string());
            let detail: Value = serde_json::from_str(&detail)?;
            assert!(
                detail
                    == json!({
                        "scope_level": "global", "scope_id": "all",
                        "field": field, "revision": revision,
                    }),
                "Unexpected standards audit detail"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn second_audit_insert_failure_rolls_back_every_field_and_audit_row()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let database = Database::open(&dir.path().join("data/manager.db")).await?;
        let db = database.pool();
        let token = admin_session(db).await?;
        sqlx::query(
            "CREATE TRIGGER reject_second_audit BEFORE INSERT ON audit_events
             WHEN json_extract(NEW.detail_json, '$.field') = 'ntp'
             BEGIN SELECT RAISE(ABORT, 'injected standards audit failure'); END",
        )
        .execute(db)
        .await?;
        let change = create_global(BTreeMap::from([
            ("enabled".into(), json!(true)),
            ("ntp".into(), json!("192.0.2.20")),
        ]));
        let result = mutate(db, Some(&token), change).await;
        assert!(matches!(
            result,
            Err(Error::Database(sqlx::Error::Database(ref error)))
                if error.message() == "injected standards audit failure"
        ));
        assert!(read(db, "global:all").await?.fields.is_empty());
        let audit_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
            .fetch_one(db)
            .await?;
        assert_eq!(audit_count, 0);
        Ok(())
    }
}
