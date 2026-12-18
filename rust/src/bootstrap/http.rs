use std::{
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes, HttpBody},
    extract::ConnectInfo,
};
use hyper::{
    body::{Frame, Incoming, SizeHint},
    rt::{Read, ReadBufCursor, Write},
    server::conn::http1,
    service::{Service, service_fn},
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use tokio::{
    net::TcpStream,
    sync::{OwnedSemaphorePermit, watch},
    time::{Sleep, sleep},
};

use super::write_gate;

const HTTP_BODY_READ_TIMEOUT: Duration = Duration::from_secs(60);
const HTTP_UPLOAD_READ_TIMEOUT: Duration = Duration::from_secs(330);
const HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn serve_connection(
    stream: TcpStream,
    permit: OwnedSemaphorePermit,
    peer_permit: OwnedSemaphorePermit,
    app: Router,
    peer: SocketAddr,
    mut drain: watch::Receiver<bool>,
) {
    let socket = HttpSocket {
        io: TokioIo::new(stream),
        _permit: permit,
        _peer_permit: peer_permit,
    };
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(HTTP_HEADER_READ_TIMEOUT);
    let service = service_fn(move |mut request: hyper::Request<Incoming>| {
        request.extensions_mut().insert(ConnectInfo(peer));
        let (parts, body) = request.into_parts();
        let mut request = hyper::Request::from_parts(parts, Body::new(body));
        if !request.body().is_end_stream() {
            let duration = if write_gate::has_upload_deadline(&request) {
                HTTP_UPLOAD_READ_TIMEOUT
            } else {
                HTTP_BODY_READ_TIMEOUT
            };
            let body = std::mem::take(request.body_mut());
            *request.body_mut() = Body::new(RequestBody {
                body,
                deadline: Box::pin(sleep(duration)),
                peer,
            });
        }
        TowerToHyperService::new(app.clone()).call(request)
    });
    let connection = http.serve_connection(socket, service).with_upgrades();
    tokio::pin!(connection);
    let result = tokio::select! {
        result = &mut connection => result,
        _ = drain.changed() => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = result {
        tracing::debug!(%error, "http.connection_closed");
    }
}

struct RequestBody {
    body: Body,
    deadline: Pin<Box<Sleep>>,
    peer: SocketAddr,
}

impl HttpBody for RequestBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.body.is_end_stream() {
            return Poll::Ready(None);
        }
        if self.deadline.as_mut().poll(cx).is_ready() {
            tracing::warn!(peer = %self.peer, "http.body_read_timeout");
            self.body = Body::empty();
            return Poll::Ready(Some(Err(axum::Error::new(io::Error::from(
                io::ErrorKind::TimedOut,
            )))));
        }
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

struct HttpSocket {
    io: TokioIo<TcpStream>,
    _permit: OwnedSemaphorePermit,
    _peer_permit: OwnedSemaphorePermit,
}

impl Read for HttpSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl Write for HttpSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn request_body_deadline_releases_stalled_reader() {
        let body = Body::from_stream(futures_util::stream::pending::<Result<Bytes, io::Error>>());
        let body = Body::new(RequestBody {
            body,
            deadline: Box::pin(sleep(Duration::from_millis(20))),
            peer: SocketAddr::from(([127, 0, 0, 1], 1234)),
        });
        let result = timeout(Duration::from_secs(1), axum::body::to_bytes(body, 1024))
            .await
            .unwrap();
        assert!(result.is_err());
    }
}
