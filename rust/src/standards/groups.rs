use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode},
    middleware,
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{SqliteConnection, SqlitePool};

use super::{
    super::{Submission, Web, require_admin, require_session, session},
    Audit, Error, Remove, authenticate,
};

pub(super) fn router(web: &Web) -> Router<Web> {
    Router::new()
        .route("/api/standards/ap-groups", get(list))
        .route("/api/standards/ap-groups/{id}", get(show))
        .route_layer(middleware::from_fn_with_state(web.clone(), require_session))
        .merge(
            Router::new()
                .route("/api/standards/ap-groups", post(create))
                .route("/api/standards/ap-groups/{id}", put(rename).delete(remove))
                .route(
                    "/api/standards/ap-groups/{id}/members/{ap}",
                    put(change_member).delete(change_member),
                )
                .route_layer(middleware::from_fn_with_state(web.clone(), require_admin)),
        )
}

#[derive(Serialize, sqlx::FromRow)]
struct Group {
    id: i64,
    name: String,
    revision: i64,
}

#[derive(Serialize)]
struct Detail {
    #[serde(flatten)]
    group: Group,
    ap_ids: Vec<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    name: String,
    revision: i64,
}

enum Change<'a> {
    Create(&'a str),
    Rename(i64, Rename),
    Remove(i64, i64),
    Member {
        group: i64,
        ap: i64,
        revision: i64,
        add: bool,
    },
}

async fn list(State(web): State<Web>) -> Result<Json<Vec<Group>>, Error> {
    Ok(Json(
        sqlx::query_as("SELECT id, name, revision FROM ap_groups ORDER BY id")
            .fetch_all(&web.auth.db)
            .await?,
    ))
}

async fn show(State(web): State<Web>, Path(id): Path<i64>) -> Result<Json<Detail>, Error> {
    let mut tx = web.auth.db.begin().await?;
    let group = sqlx::query_as("SELECT id, name, revision FROM ap_groups WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::GroupMissing)?;
    let ap_ids = sqlx::query_scalar(
        "SELECT ap_id FROM ap_group_memberships WHERE group_id = ? ORDER BY ap_id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(Detail { group, ap_ids }))
}

async fn create(
    State(web): State<Web>,
    headers: HeaderMap,
    body: Submission<Create>,
) -> Result<(StatusCode, Json<Group>), Error> {
    let group = mutate(
        &web.auth.db,
        session(&headers, web.secure),
        Change::Create(&body.input.name),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(group)))
}

async fn rename(
    State(web): State<Web>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: Submission<Rename>,
) -> Result<Json<Group>, Error> {
    Ok(Json(
        mutate(
            &web.auth.db,
            session(&headers, web.secure),
            Change::Rename(id, body.input),
        )
        .await?,
    ))
}

async fn remove(
    State(web): State<Web>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: Submission<Remove>,
) -> Result<StatusCode, Error> {
    mutate(
        &web.auth.db,
        session(&headers, web.secure),
        Change::Remove(id, body.input.revision),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn change_member(
    State(web): State<Web>,
    Path((group, ap)): Path<(i64, i64)>,
    method: Method,
    headers: HeaderMap,
    body: Submission<Remove>,
) -> Result<Json<Group>, Error> {
    let change = Change::Member {
        group,
        ap,
        revision: body.input.revision,
        add: method == Method::PUT,
    };
    Ok(Json(
        mutate(&web.auth.db, session(&headers, web.secure), change).await?,
    ))
}

fn name(value: &str) -> Result<&str, Error> {
    if value.is_empty() || value.trim() != value || value.contains('\0') {
        return Err(Error::Input);
    }
    Ok(value)
}

async fn mutate(db: &SqlitePool, token: Option<&str>, change: Change<'_>) -> Result<Group, Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let actor = authenticate(&mut tx, token, true).await?.username;
    let (group, action, ap): (Group, _, _) = match change {
        Change::Create(value) => {
            let group = sqlx::query_as(
                "INSERT INTO ap_groups (name) VALUES (?) RETURNING id, name, revision",
            )
            .bind(name(value)?)
            .fetch_one(&mut *tx)
            .await?;
            (group, "ap_group.created", None)
        }
        Change::Rename(id, input) => {
            let group = update(&mut tx, id, input.revision, Some(name(&input.name)?)).await?;
            (group, "ap_group.renamed", None)
        }
        Change::Remove(id, revision) => {
            let group = sqlx::query_as(
                "DELETE FROM ap_groups WHERE id = ? AND revision = ? RETURNING id, name, revision",
            )
            .bind(id)
            .bind(revision)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Conflict)?;
            (group, "ap_group.removed", None)
        }
        Change::Member {
            group,
            ap,
            revision,
            add,
        } => {
            let group = update(&mut tx, group, revision, None).await?;
            let (query, action) = if add {
                (
                    "INSERT INTO ap_group_memberships (group_id, ap_id) VALUES (?, ?)",
                    "ap_group.member_added",
                )
            } else {
                (
                    "DELETE FROM ap_group_memberships WHERE group_id = ? AND ap_id = ?",
                    "ap_group.member_removed",
                )
            };
            if sqlx::query(query)
                .bind(group.id)
                .bind(ap)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                == 0
            {
                return Err(Error::Conflict);
            }
            (group, action, Some(ap))
        }
    };

    sqlx::query(
        "INSERT INTO audit_events (actor, request_id, action, target, detail_json)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(actor)
    .bind(Audit::new()?.0)
    .bind(action)
    .bind(group.id.to_string())
    .bind(json!({ "revision": group.revision, "ap_id": ap }).to_string())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(group)
}

async fn update(
    conn: &mut SqliteConnection,
    id: i64,
    revision: i64,
    name: Option<&str>,
) -> Result<Group, Error> {
    sqlx::query_as(
        "UPDATE ap_groups SET name = coalesce(?, name), revision = revision + 1
         WHERE id = ? AND revision = ? RETURNING id, name, revision",
    )
    .bind(name)
    .bind(id)
    .bind(revision)
    .fetch_optional(conn)
    .await?
    .ok_or(Error::Conflict)
}

#[cfg(test)]
mod tests {
    use super::{super::tests::admin_session, *};
    use crate::bootstrap::storage::Database;

    #[tokio::test]
    async fn audit_insert_failure_rolls_back_ap_group_membership_and_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let database = Database::open(&dir.path().join("data/manager.db")).await?;
        let db = database.pool();
        let token = admin_session(db).await?;

        sqlx::raw_sql(
            "INSERT INTO sites (id, name) VALUES (1, 'Test site');
             INSERT INTO secret_versions (secret_id, version, state, generation, ciphertext)
             VALUES ('ap-fixture', 1, 'verified', 1, '');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES (1, '192.0.2.31', 1, 'acme', 'ap-1', 'ap', 'ap-fixture', 1);",
        )
        .execute(db)
        .await?;

        let ap = 1;
        let group = mutate(db, Some(&token), Change::Create("North")).await?;
        let id = group.id;
        let added = mutate(
            db,
            Some(&token),
            Change::Member {
                group: id,
                ap,
                revision: group.revision,
                add: true,
            },
        )
        .await?;
        let renamed = mutate(
            db,
            Some(&token),
            Change::Rename(
                id,
                Rename {
                    name: "West".into(),
                    revision: added.revision,
                },
            ),
        )
        .await?;

        sqlx::query(
            "CREATE TRIGGER reject_member_removal_audit BEFORE INSERT ON audit_events
             WHEN NEW.action = 'ap_group.member_removed'
             BEGIN SELECT RAISE(ABORT, 'injected AP group audit failure'); END",
        )
        .execute(db)
        .await?;
        let remove_member = || Change::Member {
            group: id,
            ap,
            revision: renamed.revision,
            add: false,
        };
        let result = mutate(db, Some(&token), remove_member()).await;
        assert!(matches!(
            result,
            Err(Error::Database(sqlx::Error::Database(ref error)))
                if error.message() == "injected AP group audit failure"
        ));
        let revision: i64 = sqlx::query_scalar("SELECT revision FROM ap_groups WHERE id = ?")
            .bind(id)
            .fetch_one(db)
            .await?;
        let membership: i64 =
            sqlx::query_scalar("SELECT group_id FROM ap_group_memberships WHERE ap_id = ?")
                .bind(ap)
                .fetch_one(db)
                .await?;
        assert_eq!(revision, renamed.revision);
        assert_eq!(membership, id);

        sqlx::query("DROP TRIGGER reject_member_removal_audit")
            .execute(db)
            .await?;
        let removed = mutate(db, Some(&token), remove_member()).await?;
        mutate(db, Some(&token), Change::Remove(id, removed.revision)).await?;

        let events: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT actor, action, detail_json FROM audit_events WHERE target = ? ORDER BY id",
        )
        .bind(id.to_string())
        .fetch_all(db)
        .await?;
        let expected = [
            ("ap_group.created", 1, None),
            ("ap_group.member_added", 2, Some(ap)),
            ("ap_group.renamed", 3, None),
            ("ap_group.member_removed", 4, Some(ap)),
            ("ap_group.removed", 4, None),
        ];
        assert_eq!(events.len(), expected.len());
        for ((actor, action, detail), (kind, revision, ap_id)) in events.into_iter().zip(expected) {
            assert_eq!(actor, "admin");
            assert_eq!(action, kind);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&detail)?,
                json!({ "revision": revision, "ap_id": ap_id })
            );
        }
        Ok(())
    }
}
