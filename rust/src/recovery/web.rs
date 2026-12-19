mod restore;

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path, State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::io::ReaderStream;
use zeroize::Zeroizing;

use crate::auth::{Admin, AuthError};

use super::{RecoveryStatus, SecretStore, StoreError};
use restore::backup as export;
pub(crate) use restore::is_backup_upload;

const BACKUPS_PATH: &str = "/api/backups";
pub(crate) const ACTIVATE_PATH: &str = "/api/recovery/restore";

pub(crate) fn router(store: SecretStore) -> Router {
    Router::new()
        .route("/api/recovery/status", get(status))
        .route("/api/recovery/setup", post(setup))
        .route("/api/recovery/verify", post(verify))
        .route("/api/recovery/rotate", post(rotate))
        .route("/api/recovery/restore/validate", post(restore::validate))
        .route(ACTIVATE_PATH, post(restore::activate))
        .route("/api/secrets", post(stage_secret))
        .route(BACKUPS_PATH, post(export))
        .route("/api/backups/{id}/download", get(download))
        .with_state(store)
}

#[derive(Deserialize)]
struct Setup {
    #[serde(default)]
    reset_unverified: bool,
}

#[derive(Serialize)]
struct SetupResult {
    recovery_key: Zeroizing<String>,
}

#[derive(Deserialize)]
struct Verify {
    recovery_key: Zeroizing<String>,
}

#[derive(Deserialize)]
struct Secret {
    name: String,
    value: Zeroizing<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rotate {
    operation_id: Option<i64>,
}

#[derive(Deserialize)]
struct Export {
    operation_id: Option<i64>,
}

type Input<T> = Result<Json<T>, JsonRejection>;

fn input<T>(body: Input<T>) -> Result<T, ApiError> {
    body.map(|Json(value)| value)
        .map_err(|_| AuthError::Input.into())
}

async fn status(State(store): State<SecretStore>) -> Result<impl IntoResponse, ApiError> {
    let status = match store.status().await? {
        RecoveryStatus::Unconfigured => "unconfigured",
        RecoveryStatus::Unverified => "unverified",
        RecoveryStatus::Verified => "verified",
    };
    let mut result = json!({
        "status": status,
        "rotated_since_last_backup": store.rotated_since_last_backup().await?,
    });
    if let Some(id) = store.current_rotation_id().await? {
        result["rotation_operation_id"] = json!(id);
    }
    if let Some(restore) = store.last_restore().await? {
        result["last_restore"] = json!(restore);
    }
    Ok(Json(result))
}

async fn setup(
    State(store): State<SecretStore>,
    body: Input<Setup>,
) -> Result<impl IntoResponse, ApiError> {
    let key = store.setup(input(body)?.reset_unverified).await?;
    Ok((StatusCode::CREATED, Json(SetupResult { recovery_key: key })))
}

async fn verify(
    State(store): State<SecretStore>,
    Extension(admin): Extension<Admin>,
    body: Input<Verify>,
) -> Result<impl IntoResponse, ApiError> {
    store.verify(&input(body)?.recovery_key, &admin).await?;
    Ok(Json(json!({ "status": "verified" })))
}

async fn rotate(
    State(store): State<SecretStore>,
    Extension(admin): Extension<Admin>,
    body: Input<Rotate>,
) -> Result<impl IntoResponse, ApiError> {
    let operation_id = operation_id_or_generate(input(body)?.operation_id)?;
    Ok(Json(store.rotate_recovery(operation_id, &admin).await?))
}

async fn stage_secret(
    State(store): State<SecretStore>,
    body: Input<Secret>,
) -> Result<impl IntoResponse, ApiError> {
    let secret = input(body)?;
    if secret.name.is_empty()
        || secret.name.len() > 128
        || !secret
            .name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(AuthError::Input.into());
    }
    let version = store
        .stage_secret(&secret.name, secret.value.as_bytes())
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "secret_id": secret.name, "version": version })),
    ))
}

fn operation_id_or_generate(provided: Option<i64>) -> Result<i64, AuthError> {
    if let Some(id) = provided {
        return Ok(id);
    }
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|_| AuthError::Crypto)?;
    Ok((i64::from_ne_bytes(bytes) & ((1 << 52) - 1)) + 1)
}

async fn download(
    State(store): State<SecretStore>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, ApiError> {
    let file = store.open_export(id).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/vnd.sqlite3"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"manager.db\"",
            ),
        ],
        Body::from_stream(ReaderStream::new(file)),
    ))
}

#[derive(thiserror::Error, Debug)]
enum ApiError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::Store(StoreError::Unverified | StoreError::AlreadyConfigured) => {
                StatusCode::CONFLICT
            }
            Self::Store(StoreError::Authentication | StoreError::InvalidOperation) => {
                StatusCode::BAD_REQUEST
            }
            Self::Store(StoreError::Unavailable) => StatusCode::NOT_FOUND,
            Self::Store(_) => StatusCode::SERVICE_UNAVAILABLE,
        };
        (status, Json(json!({ "detail": self.to_string() }))).into_response()
    }
}
