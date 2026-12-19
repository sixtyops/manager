use std::{future::poll_fn, task::Poll};

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request},
    http::header,
};
use futures_util::{StreamExt, stream::unfold};
use memchr::memmem::{self, Finder};
use tokio_util::bytes::BytesMut;

use super::{Error, MAX_BODY};

const FRAMING_BUDGET: usize = 4096;

#[derive(Clone, Copy)]
enum Phase {
    Opening,
    Headers,
    Field,
    Done,
}

struct Framing {
    phase: Phase,
    delimiter: Finder<'static>,
    buffered: BytesMut,
}

pub(super) async fn multipart(mut request: Request) -> Result<Multipart, Error> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .filter(|value| value.len() <= FRAMING_BUDGET)
        .and_then(|value| value.to_str().ok())
        .ok_or(Error::InvalidUpload)?;
    let boundary = multer::parse_boundary(content_type).map_err(|_| Error::InvalidUpload)?;
    let framing = Framing {
        phase: Phase::Opening,
        delimiter: Finder::new(format!("\r\n--{boundary}").as_bytes()).into_owned(),
        buffered: BytesMut::new(),
    };
    let input = std::mem::take(request.body_mut()).into_data_stream();
    *request.body_mut() = Body::from_stream(unfold(
        (input, Bytes::new(), framing, false),
        |(mut input, mut pending, mut framing, mut pause)| async move {
            // Multer drains ready slices before parsing. Give it a turn after each slice.
            poll_fn(|cx| {
                if std::mem::take(&mut pause) {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            let result = loop {
                match framing.next_slice() {
                    Ok(Some(slice)) => break Ok(slice),
                    Ok(None) if matches!(framing.phase, Phase::Done) => return None,
                    Ok(None) => {}
                    Err(error) => break Err(axum::Error::new(error)),
                }
                while pending.is_empty() {
                    match input.next().await {
                        Some(Ok(chunk)) => pending = chunk,
                        Some(Err(error)) => {
                            return Some((Err(error), (input, pending, framing, false)));
                        }
                        None => {
                            return Some((
                                Err(axum::Error::new(Error::InvalidUpload)),
                                (input, pending, framing, false),
                            ));
                        }
                    }
                }
                let limit = match framing.phase {
                    Phase::Field => FRAMING_BUDGET,
                    _ => FRAMING_BUDGET - framing.buffered.len(),
                };
                let length = limit.min(pending.len());
                framing
                    .buffered
                    .extend_from_slice(&pending.split_to(length));
            };
            Some((result, (input, pending, framing, true)))
        },
    ));
    DefaultBodyLimit::max(MAX_BODY).apply(&mut request);
    Multipart::from_request(request, &())
        .await
        .map_err(|_| Error::InvalidUpload)
}

impl Framing {
    fn next_slice(&mut self) -> Result<Option<Bytes>, Error> {
        if matches!(self.phase, Phase::Field) {
            if let Some(start) = self.delimiter.find(&self.buffered) {
                self.phase = Phase::Headers;
                if start != 0 {
                    return Ok(Some(self.buffered.split_to(start).freeze()));
                }
            } else {
                // Retain a delimiter that may continue in the next input chunk.
                let length = self
                    .buffered
                    .len()
                    .saturating_sub(self.delimiter.needle().len() - 1);
                return Ok((length != 0).then(|| self.buffered.split_to(length).freeze()));
            }
        }

        let length = match self.phase {
            Phase::Opening => {
                let marker = &self.delimiter.needle()[2..];
                memmem::find(&self.buffered, marker)
                    .map(|start| start + marker.len())
                    .and_then(|start| self.header_end(start))
            }
            Phase::Headers => self.header_end(self.delimiter.needle().len()),
            Phase::Field | Phase::Done => return Ok(None),
        };
        match length {
            Some(length) => Ok(Some(self.buffered.split_to(length).freeze())),
            None if self.buffered.len() >= FRAMING_BUDGET => Err(Error::InvalidUpload),
            None => Ok(None),
        }
    }

    fn header_end(&mut self, start: usize) -> Option<usize> {
        let suffix = self
            .buffered
            .get(start..self.buffered.len().min(FRAMING_BUDGET))?;
        if suffix.starts_with(b"--") {
            self.phase = Phase::Done;
            return Some(start + 2);
        }
        let end = memmem::find(suffix, b"\r\n\r\n")? + start + 4;
        self.phase = Phase::Field;
        Some(end)
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, extract::Request, http::header};
    use futures_util::stream;
    use sha2::{Digest, Sha256};

    use super::{FRAMING_BUDGET, multipart};
    use crate::firmware::{Error, hex_digest, receive};

    async fn upload(file_first: bool, chunk_size: usize) {
        let mut image = vec![b'x'; 64 * 1024];
        image[100..109].copy_from_slice(b"\r\n--uploa");
        let mut hash = Sha256::new();
        hash.update(&image);
        let digest = hex_digest(hash);
        let mut file = b"--upload\r\nContent-Disposition: form-data; name=\"file\"; filename=\"image.bin\"\r\n\r\n".to_vec();
        file.extend_from_slice(&image);
        file.extend_from_slice(b"\r\n");
        let checksum = format!(
            "--upload\r\nContent-Disposition: form-data; name=\"sha256\"\r\n\r\n{digest}\r\n"
        );
        let mut body = if file_first {
            [file.as_slice(), checksum.as_bytes()].concat()
        } else {
            [checksum.as_bytes(), file.as_slice()].concat()
        };
        body.extend_from_slice(b"--upload--\r\n");
        let request = request(&body, chunk_size);
        let dir = tempfile::tempdir().unwrap();
        let multipart = multipart(request).await.unwrap();
        let (path, _, received_digest, _) = receive(multipart, dir.path()).await.unwrap();
        assert_eq!(received_digest, digest);
        let path: &std::path::Path = path.as_ref();
        assert_eq!(tokio::fs::read(path).await.unwrap(), image);
    }

    fn request(body: &[u8], chunk_size: usize) -> Request {
        let chunks = body
            .chunks(chunk_size)
            .map(axum::body::Bytes::copy_from_slice)
            .collect::<Vec<_>>();
        let mut request = Request::new(Body::from_stream(stream::iter(
            chunks.into_iter().map(Ok::<_, std::io::Error>),
        )));
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=upload".parse().unwrap(),
        );
        request
    }

    #[tokio::test]
    async fn large_upload_file_first() {
        upload(true, 24 * 1024).await;
    }

    #[tokio::test]
    async fn large_upload_checksum_first() {
        upload(false, 24 * 1024).await;
    }

    #[tokio::test]
    async fn upload_with_boundaries_split_across_chunks() {
        upload(true, 1).await;
        upload(false, 1).await;
    }

    #[tokio::test]
    async fn rejects_oversized_framing_for_either_field() {
        let file = b"--upload\r\nContent-Disposition: form-data; name=\"file\"; filename=\"image.bin\"\r\n\r\nimage\r\n";
        let digest = hex_digest(Sha256::new_with_prefix(b"image"));
        let dir = tempfile::tempdir().unwrap();
        for file_first in [false, true] {
            for oversized in [false, true] {
                let header =
                    "--upload\r\nContent-Disposition: form-data; name=\"sha256\"\r\nX-Padding: ";
                let leading_crlf = usize::from(file_first) * 2;
                let padding =
                    FRAMING_BUDGET - header.len() - 4 - leading_crlf + usize::from(oversized);
                let checksum = format!("{header}{}\r\n\r\n{digest}\r\n", "x".repeat(padding));
                let fields = if file_first {
                    [file.as_slice(), checksum.as_bytes()]
                } else {
                    [checksum.as_bytes(), file.as_slice()]
                };
                let body = [fields[0], fields[1], b"--upload--\r\n"].concat();
                let multipart = multipart(request(&body, 16 * 1024)).await.unwrap();
                let result = receive(multipart, dir.path()).await;
                if oversized {
                    assert!(matches!(result, Err(Error::InvalidUpload)));
                } else {
                    assert!(result.is_ok(), "{result:?}");
                }
            }
        }
    }
}
