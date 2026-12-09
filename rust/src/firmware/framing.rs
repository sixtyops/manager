use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request},
    http::header,
};
use futures_util::{StreamExt, stream::unfold};

use super::{Error, MAX_BODY};

const FRAMING_BUDGET: usize = 4096;

pub(super) struct Framing(Arc<AtomicUsize>);

impl Framing {
    pub(super) async fn multipart(mut request: Request) -> Result<(Self, Multipart), Error> {
        if request
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value.len() > FRAMING_BUDGET)
        {
            return Err(Error::InvalidUpload);
        }
        let budget = Arc::new(AtomicUsize::new(FRAMING_BUDGET));
        let input = std::mem::take(request.body_mut()).into_data_stream();
        *request.body_mut() = Body::from_stream(unfold(
            (input, Bytes::new(), Arc::clone(&budget)),
            |(mut input, mut pending, budget)| async move {
                // Multer drains ready chunks before parsing. Yield between slices to bound read-ahead.
                tokio::task::yield_now().await;
                while pending.is_empty() {
                    match input.next().await? {
                        Ok(chunk) => pending = chunk,
                        Err(error) => return Some((Err(error), (input, pending, budget))),
                    }
                }
                let remaining = budget.load(Relaxed);
                let length = FRAMING_BUDGET.min(remaining).min(pending.len());
                let result = if length == 0 {
                    Err(axum::Error::new(Error::InvalidUpload))
                } else {
                    if remaining != usize::MAX {
                        budget.store(remaining - length, Relaxed);
                    }
                    Ok(pending.split_to(length))
                };
                Some((result, (input, pending, budget)))
            },
        ));
        DefaultBodyLimit::max(MAX_BODY).apply(&mut request);
        let body = Multipart::from_request(request, &())
            .await
            .map_err(|_| Error::InvalidUpload)?;
        Ok((Self(budget), body))
    }

    pub(super) fn read_headers(&self) {
        self.0.store(FRAMING_BUDGET, Relaxed);
    }

    pub(super) fn stream_field(&self) {
        self.0.store(usize::MAX, Relaxed);
    }
}
