use std::{
    future::{Future, poll_fn},
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::RwLock,
    time::{Sleep, sleep},
};
use tokio_util::io::ReaderStream;

pub(crate) type SharedWritePermit = Arc<tokio::sync::OwnedRwLockReadGuard<()>>;

/// Deferred exclusive write-gate handle passed to post-auth restore activation.
#[derive(Clone)]
pub(crate) struct ExclusiveWriteGate(Arc<RwLock<()>>);

impl ExclusiveWriteGate {
    pub(crate) async fn acquire(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        wait_for_permit(Arc::clone(&self.0).write_owned(), true).await
    }
}

const BODY_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn has_upload_deadline(request: &Request) -> bool {
    crate::recovery::web::is_backup_upload(request)
        || (request.method() == Method::POST && request.uri().path() == "/api/upload-firmware")
}

pub(super) async fn admit(
    State(gate): State<Arc<RwLock<()>>>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.method().is_safe() {
        return next.run(request).await;
    }
    let activation = request.method() == Method::POST
        && request.uri().path() == crate::recovery::web::ACTIVATE_PATH;
    let permit = if activation {
        // Defer exclusive locking until after CSRF, admin auth, and input validation.
        request
            .extensions_mut()
            .insert(ExclusiveWriteGate(Arc::clone(&gate)));
        None
    } else {
        let shared = Arc::new(wait_for_permit(gate.read_owned(), false).await);
        request.extensions_mut().insert(Arc::clone(&shared));
        Some(shared)
    };

    let expired = Arc::new(AtomicBool::new(false));
    if !request.body().is_end_stream() && !has_upload_deadline(&request) {
        let body = std::mem::take(request.body_mut());
        let reader = DeadlineBody {
            body,
            remaining: Bytes::new(),
            deadline: Box::pin(sleep(BODY_TIMEOUT)),
            expired: Arc::clone(&expired),
        };
        *request.body_mut() = Body::from_stream(ReaderStream::new(reader));
    }

    // The task keeps admission until the handler finishes, even if the client disconnects.
    match tokio::spawn(async move {
        let _permit = permit;
        let mut response = next.run(request).await;
        if expired.load(Ordering::Relaxed) {
            *response.status_mut() = StatusCode::REQUEST_TIMEOUT;
        }
        response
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

async fn wait_for_permit<T>(permit: impl Future<Output = T>, exclusive: bool) -> T {
    let mut permit = std::pin::pin!(permit);
    let mut queued = false;
    poll_fn(|cx| {
        let result = permit.as_mut().poll(cx);
        if result.is_pending() && !queued {
            tracing::info!(exclusive, "http.write_gate_waiting");
            queued = true;
        }
        result
    })
    .await
}

struct DeadlineBody {
    body: Body,
    remaining: Bytes,
    deadline: Pin<Box<Sleep>>,
    expired: Arc<AtomicBool>,
}

impl AsyncRead for DeadlineBody {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.deadline.as_mut().poll(cx).is_ready() {
            self.expired.store(true, Ordering::Relaxed);
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        while self.remaining.is_empty() {
            match std::task::ready!(Pin::new(&mut self.body).poll_frame(cx)) {
                Some(Ok(frame)) => self.remaining = frame.into_data().unwrap_or_default(),
                Some(Err(error)) => return Poll::Ready(Err(io::Error::other(error))),
                None => return Poll::Ready(Ok(())),
            }
        }
        let length = buffer.remaining().min(self.remaining.len());
        buffer.put_slice(&self.remaining.split_to(length));
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_upload_uses_its_own_body_deadline() -> Result<(), axum::http::Error> {
        for (method, path, exempt) in [
            (Method::POST, "/api/upload-firmware", true),
            (Method::POST, "/api/backups", true),
            (Method::PUT, "/api/upload-firmware", false),
            (Method::POST, "/api/upload-firmware/other", false),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "multipart/form-data")
                .body(Body::from("data"))?;
            assert_eq!(has_upload_deadline(&request), exempt);
        }
        Ok(())
    }

    #[tokio::test]
    async fn unauthenticated_restore_request_does_not_block_shared_writes() {
        use axum::{Router, routing::post};

        let gate = Arc::new(RwLock::new(()));
        let app = Router::new()
            .route(
                crate::recovery::web::ACTIVATE_PATH,
                post(|| async { StatusCode::UNAUTHORIZED }),
            )
            .layer(axum::middleware::from_fn_with_state(gate.clone(), admit));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Hold a shared read permit simulating an active request; an unauthenticated
        // restore request must return immediately without queueing for write_owned().
        let _active = gate.clone().read_owned().await;
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(format!(
                    "http://{addr}{}",
                    crate::recovery::web::ACTIVATE_PATH
                ))
                .send(),
        )
        .await
        .expect("unauthenticated restore must not block on exclusive write gate")
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        server.abort();
    }
}
