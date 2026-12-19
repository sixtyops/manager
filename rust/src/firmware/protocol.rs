use std::path::Path;

pub(crate) mod version;

use reqwest::multipart::{Form, Part};
use tokio::fs::File;
use tokio_util::io::ReaderStream;

use crate::read_contract::ReadError;

#[derive(Clone, Copy)]
pub(crate) struct Versions<'a> {
    pub model: &'a str,
    pub starting: &'a str,
    pub target: &'a str,
    pub digest: &'a str,
}

#[derive(Clone, Copy)]
pub(crate) enum Step<'a> {
    Upload {
        artifact: &'a Path,
        filename: &'a str,
    },
    Activate,
    Reboot,
    Verify,
}

pub(crate) async fn upload_form(
    path: &Path,
    filename: &str,
    field: &'static str,
) -> Result<Form, ReadError> {
    let file = File::open(path).await.map_err(|_| ReadError::Transport)?;
    let size = file
        .metadata()
        .await
        .map_err(|_| ReadError::Transport)?
        .len();
    let stream = reqwest::Body::wrap_stream(ReaderStream::new(file));
    let part = Part::stream_with_length(stream, size).file_name(filename.to_owned());
    Ok(Form::new().part(field, part))
}
