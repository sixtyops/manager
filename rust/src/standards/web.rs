use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::json;

use super::{
    super::{Submission, Web, require_admin, require_session, session},
    Change, Create, Edit, Error, Remove, View, mutate, read,
};

pub(in super::super) fn router(web: Web) -> Router {
    Router::new()
        .route("/api/standards", get(resolve))
        .route_layer(middleware::from_fn_with_state(web.clone(), require_session))
        .merge(
            Router::new()
                .route("/api/standards", post(create))
                .route("/api/standards/assignments/{id}", put(edit).delete(remove))
                .route_layer(middleware::from_fn_with_state(web.clone(), require_admin)),
        )
        .merge(super::groups::router(&web))
        .with_state(web)
}

#[derive(Deserialize)]
struct Selector {
    scope: String,
}

async fn resolve(State(web): State<Web>, Form(query): Form<Selector>) -> Result<Json<View>, Error> {
    Ok(Json(read(&web.auth.db, &query.scope).await?))
}

async fn create(
    State(web): State<Web>,
    headers: HeaderMap,
    body: Submission<Create>,
) -> Result<(StatusCode, Json<View>), Error> {
    let (view, inserted) = mutate(
        &web.auth.db,
        session(&headers, web.secure),
        Change::Create(body.input),
    )
    .await?;
    let status = if inserted {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}

async fn edit(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Submission<Edit>,
) -> Result<Json<View>, Error> {
    let (view, _) = mutate(
        &web.auth.db,
        session(&headers, web.secure),
        Change::Edit(id, body.input),
    )
    .await?;
    Ok(Json(view))
}

async fn remove(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Submission<Remove>,
) -> Result<StatusCode, Error> {
    mutate(
        &web.auth.db,
        session(&headers, web.secure),
        Change::Remove(id, body.input),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::Input => StatusCode::BAD_REQUEST,
            Self::Missing | Self::GroupMissing => StatusCode::NOT_FOUND,
            Self::Conflict => StatusCode::CONFLICT,
            Self::Database(_) | Self::Value(_) => {
                tracing::error!("standards.unavailable");
                StatusCode::SERVICE_UNAVAILABLE
            }
        };
        (status, Json(json!({ "detail": self.to_string() }))).into_response()
    }
}
