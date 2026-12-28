use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Json,
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request, State, rejection::JsonRejection},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use tokio::{fs::File, io::AsyncWriteExt, task::spawn_blocking, time::timeout};
use zeroize::Zeroizing;

use crate::{
    auth::AdminSession,
    bootstrap::write_gate::ExclusiveWriteGate,
    recovery::restore::{RestoreError, UPLOAD_PREFIX},
};

use super::{
    Admin, ApiError, BACKUPS_PATH, Export, Input, SecretStore, StoreError, input,
    operation_id_or_generate,
};

const MAX_UPLOAD: usize = 64 * 1024 * 1024;

#[derive(Deserialize)]
pub(super) struct ValidateBackup {
    backup_id: i64,
    recovery_key: Option<Zeroizing<String>>,
}

pub(super) async fn validate(
    State(store): State<SecretStore>,
    body: Input<ValidateBackup>,
) -> Result<impl IntoResponse, Response> {
    let request = input(body).map_err(IntoResponse::into_response)?;
    let _permit = store
        .backup_permit
        .try_acquire()
        .map_err(|_| backup_busy())?;
    let generation = store
        .validate_backup(request.backup_id, request.recovery_key)
        .await
        .map_err(|error| {
            tracing::info!(backup_id = request.backup_id, "recovery.restore_rejected");
            match error {
                RestoreError::Store(error) => store_response(error),
                error => message(StatusCode::BAD_REQUEST, &error.to_string()),
            }
        })?;
    Ok(Json(json!({
        "status": "validated",
        "backup_id": request.backup_id,
        "generation": generation,
    })))
}

#[derive(Deserialize)]
pub(super) struct ActivateBackup {
    backup_id: i64,
    operation_id: Option<i64>,
    recovery_key: Option<Zeroizing<String>>,
}

pub(super) async fn activate(
    State(store): State<SecretStore>,
    Extension(admin): Extension<Admin>,
    Extension(session): Extension<AdminSession>,
    gate: Option<Extension<ExclusiveWriteGate>>,
    body: Input<ActivateBackup>,
) -> Result<impl IntoResponse, Response> {
    let request = input(body).map_err(IntoResponse::into_response)?;
    let operation_id =
        operation_id_or_generate(request.operation_id).map_err(IntoResponse::into_response)?;
    let _exclusive = match gate {
        Some(Extension(gate)) => Some(gate.acquire().await),
        None => None,
    };
    session
        .revalidate(&store.database)
        .await
        .map_err(IntoResponse::into_response)?;
    let result = match store
        .activate(
            request.backup_id,
            operation_id,
            request.recovery_key,
            &admin,
        )
        .await
    {
        Ok(result) => result,
        Err(error @ (RestoreError::MissingKey | RestoreError::InvalidBackup)) => {
            store
                .record_restore_rejection(&admin, request.backup_id)
                .await
                .map_err(store_response)?;
            return Err(message(StatusCode::BAD_REQUEST, &error.to_string()));
        }
        Err(RestoreError::Store(error)) => return Err(store_response(error)),
        Err(error @ (RestoreError::OperationConflict | RestoreError::ActiveAttempt)) => {
            return Err(message(StatusCode::CONFLICT, &error.to_string()));
        }
    };
    let mut response = json!(result);
    response["status"] = json!("complete");
    Ok(Json(response))
}

pub(crate) fn is_backup_upload(request: &Request) -> bool {
    request.method() == Method::POST
        && request.uri().path() == BACKUPS_PATH
        && request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|media| media.trim().eq_ignore_ascii_case("multipart/form-data"))
}

pub(super) async fn backup(
    State(store): State<SecretStore>,
    Extension(admin): Extension<Admin>,
    mut request: Request,
) -> Result<impl IntoResponse, Response> {
    let backup_id = if is_backup_upload(&request) {
        if request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .is_some_and(|length| length > MAX_UPLOAD)
        {
            return Err(upload_error(StatusCode::PAYLOAD_TOO_LARGE));
        }
        DefaultBodyLimit::max(MAX_UPLOAD).apply(&mut request);
        let multipart = Multipart::from_request(request, &store)
            .await
            .map_err(|_| invalid_upload())?;
        timeout(Duration::from_secs(60), upload(&store, multipart))
            .await
            .map_err(|_| message(StatusCode::REQUEST_TIMEOUT, "Upload the backup again."))??
    } else {
        let body = Json::from_request(request, &store).await;
        if matches!(body, Err(JsonRejection::MissingJsonContentType(_))) {
            return Err(message(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Send JSON or a multipart backup.",
            ));
        }
        let export: Export = input(body).map_err(IntoResponse::into_response)?;
        let operation_id =
            operation_id_or_generate(export.operation_id).map_err(IntoResponse::into_response)?;
        store
            .export(operation_id, admin)
            .await
            .map_err(store_response)?
    };
    Ok((StatusCode::CREATED, Json(json!({ "backup_id": backup_id }))))
}

async fn upload(store: &SecretStore, mut multipart: Multipart) -> Result<i64, Response> {
    let _permit = store
        .backup_permit
        .try_acquire()
        .map_err(|_| backup_busy())?;
    let mut field = multipart
        .next_field()
        .await
        .map_err(|error| upload_error(error.status()))?
        .filter(|field| field.name() == Some("backup") && field.file_name().is_some())
        .ok_or_else(invalid_upload)?;
    let directory = store.backup_dir.clone();
    let (file, path) = spawn_blocking(move || {
        tempfile::Builder::new()
            .prefix(UPLOAD_PREFIX)
            .tempfile_in(directory)
    })
    .await
    .map_err(|error| store_response(error.into()))?
    .map_err(|error| store_response(error.into()))?
    .into_parts();
    let mut file = File::from_std(file);
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|error| upload_error(error.status()))?
    {
        file.write_all(&chunk)
            .await
            .map_err(|error| store_response(error.into()))?;
    }
    drop(field);
    file.flush()
        .await
        .map_err(|error| store_response(error.into()))?;
    if multipart
        .next_field()
        .await
        .map_err(|error| upload_error(error.status()))?
        .is_some()
    {
        return Err(invalid_upload());
    }
    let id = operation_id_or_generate(None).map_err(IntoResponse::into_response)?;
    *store.upload.lock().await = Some((id, Arc::new(path)));
    Ok(id)
}

fn store_response(error: StoreError) -> Response {
    ApiError::from(error).into_response()
}

fn backup_busy() -> Response {
    message(
        StatusCode::CONFLICT,
        "Wait for the current backup upload or validation.",
    )
}

fn upload_error(status: StatusCode) -> Response {
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        return message(status, "The upload exceeds 64 MiB.");
    }
    invalid_upload()
}

fn invalid_upload() -> Response {
    message(StatusCode::BAD_REQUEST, "Upload one backup file.")
}

fn message(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "message": message }))).into_response()
}
