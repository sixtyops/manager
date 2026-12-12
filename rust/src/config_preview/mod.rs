pub(crate) mod approval;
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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{
    Admin,
    standards::{
        self,
        capability::{ChangeClass, schema::Draft},
        scope::Scope,
    },
};

use self::plan::Impact;

pub(crate) fn router(state: approval::Service, admission: crate::admission::Service) -> Router {
    Router::new()
        .route("/api/config-jobs/preview", post(preview))
        .route(
            "/api/config-jobs/approve",
            post(approval::approve).layer(Extension(admission)),
        )
        .with_state(state)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    scope: Scope,
    apply_method: String,
    #[serde(flatten)]
    payload: Payload,
}

#[derive(Deserialize, Serialize)]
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
    #[error("The preview could not be encoded.")]
    Encoding(#[from] serde_json::Error),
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
    State(state): State<approval::Service>,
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
    let fields = match request.fields() {
        Ok(fields) => fields,
        Err(message) => return Ok(invalid(request_id, &message)),
    };
    let store = &state.store;
    let _slot = store.slot_readers.read().await;
    let mut tx = store.database.begin().await?;
    let now = Timestamp::now();
    let window = window::read(&mut tx, now).await?;
    let epoch = approval::restore_epoch(&mut tx).await?;
    let plan = plan::read(
        store,
        &mut tx,
        &request.scope,
        &request.apply_method,
        fields,
        now,
    )
    .await?;
    tx.commit().await?;

    let class = plan.class();
    let (status, reason) = if plan.targets.is_empty() {
        ("held", "no_matching_targets")
    } else if class == ChangeClass::Unknown {
        ("held", "capability_gaps")
    } else {
        ("eligible", "capability_evidence")
    };
    let proof = state.proof(admin.username(), &request, &plan, &window, epoch)?;
    let plan_digest = approval::digest(&serde_json::to_value(&request)?);
    let mut plan_digest_hex = String::with_capacity(plan_digest.len() * 2);
    for byte in plan_digest {
        use std::fmt::Write as _;
        let _ = write!(&mut plan_digest_hex, "{byte:02x}");
    }
    Ok(complete(
        request_id,
        class,
        StatusCode::OK,
        json!({
            "state": status, "schema_errors": [], "capability_gaps": plan.gaps,
            "targets": plan.targets, "blast_radius": plan.impact, "window": window.0,
            "change_class": class, "reason": reason, "proof": proof, "plan_digest": plan_digest_hex,
        }),
    ))
}

impl Request {
    fn fields(&self) -> Result<&serde_json::Map<String, Value>, String> {
        if self.scope.validate().is_err() {
            return Err("Check the preview scope.".into());
        }
        if self.apply_method.is_empty()
            || self.apply_method.len() > 64
            || !self
                .apply_method
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
        {
            return Err("Check the apply method.".into());
        }
        let fields = match &self.payload {
            Payload::Standard(fields) => Draft::standard(fields).map(|_| fields.as_object()),
            Payload::Template(template) => {
                Draft::template(template).map(|_| template["fields"].as_object())
            }
        };
        fields
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Submit a nonempty fields object.".into())
    }
}
