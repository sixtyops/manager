mod plan;
mod window;

#[cfg(test)]
mod tests;

use axum::{
    Extension, Json, Router,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    auth::{
        Admin,
        standards::{
            self,
            capability::{ChangeClass, schema::Draft},
            scope::Scope,
        },
    },
    recovery::SecretStore,
};

use self::plan::Impact;

pub(crate) fn router(store: SecretStore) -> Router {
    Router::new()
        .route("/api/config-jobs/preview", post(preview))
        .with_state(store)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    scope: Scope,
    apply_method: String,
    #[serde(flatten)]
    payload: Payload,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Payload {
    Standard(Value),
    Template(Value),
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("The preview database is unavailable.")]
    Database(#[from] sqlx::Error),
    #[error("The standards could not be read.")]
    Standards(#[from] standards::Error),
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        tracing::error!("preview.unavailable");
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": self.to_string()})),
        )
            .into_response()
    }
}

fn complete(request_id: &str, class: ChangeClass, status: StatusCode, response: Value) -> Response {
    tracing::info!(request_id, ?class, "preview.completed");
    (status, Json(response)).into_response()
}

fn invalid(request_id: &str, message: &str) -> Response {
    complete(
        request_id,
        ChangeClass::Unknown,
        StatusCode::BAD_REQUEST,
        json!({
            "state": "invalid", "schema_errors": [message], "capability_gaps": [],
            "targets": [], "blast_radius": Impact::default(), "window": null,
            "change_class": ChangeClass::Unknown, "reason": "invalid_draft",
        }),
    )
}

async fn preview(
    State(store): State<SecretStore>,
    Extension(admin): Extension<Admin>,
    body: Result<Json<Request>, JsonRejection>,
) -> Result<Response, Error> {
    let request_id = admin.request_id();
    let Ok(Json(request)) = body else {
        return Ok(invalid(
            request_id,
            "Submit a scope, an apply method, and a standard or template.",
        ));
    };
    if request.scope.validate().is_err() {
        return Ok(invalid(request_id, "Check the preview scope."));
    }
    if request.apply_method.is_empty()
        || request.apply_method.len() > 64
        || !request
            .apply_method
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
    {
        return Ok(invalid(request_id, "Check the apply method."));
    }
    let fields = match &request.payload {
        Payload::Standard(fields) => Draft::standard(fields).map(|_| fields.as_object()),
        Payload::Template(template) => {
            Draft::template(template).map(|_| template["fields"].as_object())
        }
    };
    let fields = match fields {
        Ok(Some(fields)) => fields,
        Ok(None) => return Ok(invalid(request_id, "Submit a nonempty fields object.")),
        Err(error) => return Ok(invalid(request_id, &error.to_string())),
    };
    let _slot = store.slot_readers.read().await;
    let mut tx = store.database.begin().await?;
    let now = Timestamp::now();
    let window = window::read(&mut tx, now).await?;
    let (targets, capability_gaps, blast_radius, class) = plan::read(
        &store,
        &mut tx,
        &request.scope,
        &request.apply_method,
        fields,
        now,
    )
    .await?;
    tx.commit().await?;

    let (state, reason) = if targets.is_empty() {
        ("held", "no_matching_targets")
    } else if class == ChangeClass::Unknown {
        ("held", "capability_gaps")
    } else {
        ("eligible", "capability_evidence")
    };
    Ok(complete(
        request_id,
        class,
        StatusCode::OK,
        json!({
            "state": state, "schema_errors": [], "capability_gaps": capability_gaps,
            "targets": targets, "blast_radius": blast_radius, "window": window,
            "change_class": class, "reason": reason,
        }),
    ))
}
