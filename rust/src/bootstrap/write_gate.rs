use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tokio::sync::RwLock;

pub(super) async fn admit(
    State(gate): State<Arc<RwLock<()>>>,
    request: Request,
    next: Next,
) -> Response {
    if request.method().is_safe() {
        return next.run(request).await;
    }
    let activation = request.method() == Method::POST
        && request.uri().path() == crate::recovery::web::ACTIVATE_PATH;
    let permit = if activation {
        (Some(gate.write_owned().await), None)
    } else {
        (None, Some(gate.read_owned().await))
    };

    // The task keeps admission until the handler finishes, even if the client disconnects.
    match tokio::spawn(async move {
        let _permit = permit;
        next.run(request).await
    })
    .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "http.write_task_failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
