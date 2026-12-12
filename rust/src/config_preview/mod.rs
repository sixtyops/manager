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

use crate::auth::standards::presets::{
    self, Evidence, Preset, PresetState, Target as PresetTarget,
};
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
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    standard: Option<Value>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    template: Option<Value>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    preset: Option<PresetInput>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PresetInput {
    preset: Preset,
    direction: String,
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
        &fields,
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
    let preset_previews = request.preset.as_ref().map_or_else(Vec::new, |input| {
        plan.targets.iter().map(|target| {
            let preset_target = PresetTarget {
                vendor: target.vendor.clone(), model: target.model.clone(),
                firmware: target.firmware.clone().unwrap_or_default(), role: target.role.clone(),
                apply_method: target.apply_method.clone(),
            };
            let evidence = |_: crate::auth::standards::presets::AssociationMode, _: &PresetTarget| {
                let reasons = plan.gaps.iter().find(|gap| gap["device_id"] == target.device_id)
                    .and_then(|gap| gap["reasons"].as_array());
                if reasons.is_some_and(|items| items.iter().any(|item| item == "unsupported_association_mode")) {
                    Evidence::Unsupported
                } else if target.class == ChangeClass::Unknown || target.firmware.is_none() || reasons.is_some_and(|items| items.iter().any(|item|
                    item == "unknown_association_mode" || item == "missing_profile" || item == "invalid_profile")) {
                    Evidence::Unknown
                } else { Evidence::Proven }
            };
            let result = presets::preview(&input.preset, &input.direction, &preset_target, None, evidence);
            match result {
                Ok(result) => {
                    let rendered = result.state == PresetState::Rendered;
                    json!({"device_id": target.device_id, "vendor": target.vendor,
                        "model": target.model, "firmware": target.firmware, "state": result.state,
                        "gaps": result.gaps,
                        "rendered_ap_names": rendered.then(|| input.preset.ap_names_by_direction.get(&input.direction)).flatten(),
                        "rendered_association": result.rendered_association})
                },
                Err(_) => json!({"device_id": target.device_id, "state": PresetState::Unknown}),
            }
        }).collect()
    });
    Ok(complete(
        request_id,
        class,
        StatusCode::OK,
        json!({
            "state": status, "schema_errors": [], "capability_gaps": plan.gaps,
            "targets": plan.targets, "blast_radius": plan.impact, "window": window.0,
            "change_class": class, "reason": reason, "proof": proof,
            "preset_previews": preset_previews,
        }),
    ))
}

impl Request {
    fn fields(&self) -> Result<serde_json::Map<String, Value>, String> {
        let payload_count = usize::from(self.standard.is_some())
            + usize::from(self.template.is_some())
            + usize::from(self.preset.is_some());
        if payload_count != 1 {
            return Err("Submit one standard, template, or preset.".into());
        }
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
        let fields = if let Some(input) = &self.preset {
            let association = input
                .preset
                .render(&input.direction)
                .map_err(|error| error.to_string())?;
            let fields = json!({"association": association});
            Draft::standard(&fields).map(|_| Some(fields))
        } else if let Some(fields) = &self.standard {
            Draft::standard(fields).map(|_| Some(fields.clone()))
        } else if let Some(template) = &self.template {
            Draft::template(template).map(|_| Some(template["fields"].clone()))
        } else {
            return Err("Submit a standard, template, or preset.".into());
        };
        fields
            .map_err(|error| error.to_string())?
            .filter(|value| value.as_object().is_some_and(|object| !object.is_empty()))
            .and_then(|value| value.as_object().cloned())
            .ok_or_else(|| "Submit a nonempty fields object.".into())
    }
}
