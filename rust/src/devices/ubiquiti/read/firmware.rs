use reqwest::header::HeaderValue;
use tokio::time::{Instant, sleep};

use crate::{
    firmware::protocol::{Step, Versions, upload_form, version},
    read_contract::{Credential, Identity, ReadError, Target, tls},
};

use super::{
    Reader, Result, TOKEN, WaveReadError, WaveReadOutcome,
    firmware_policy::{self as wave_firmware, UpgradeStatus},
};

pub(crate) async fn run(
    target: Target<'_>,
    credential: &Credential<'_>,
    versions: Versions<'_>,
    step: Step<'_>,
    gate: impl Future<Output = bool> + Send,
) -> std::result::Result<Identity, ReadError> {
    let remaining = target.deadline.saturating_duration_since(Instant::now());
    let (client, verifier) = tls::client(target.approved_pin)?;
    let reader = Reader {
        client,
        base: format!("https://{}/api/v1.0", target.address),
        verifier: &verifier,
        work_deadline: target.deadline - super::LOGOUT_BUDGET.min(remaining / 4),
        deadline: target.deadline,
    };
    reader
        .verify_public(target.expected)
        .await
        .map_err(read_error)?;
    let outcome = reader
        .session(
            credential,
            target.expected,
            Some(Work {
                versions,
                step,
                gate,
            }),
        )
        .await
        .map_err(read_error)?;
    match outcome {
        WaveReadOutcome::Verified { identity, .. } => Ok(identity),
        WaveReadOutcome::TrustPending(_) => Err(ReadError::IdentityMismatch),
    }
}

fn read_error(error: WaveReadError) -> ReadError {
    match error {
        WaveReadError::Read(error) => error,
        _ => ReadError::Authentication,
    }
}

pub(super) struct Work<'a, G> {
    pub(super) versions: Versions<'a>,
    pub(super) step: Step<'a>,
    gate: G,
}

impl<G: Future<Output = bool> + Send> Work<'_, G> {
    pub(super) async fn run(self, reader: &Reader<'_>, token: &HeaderValue) -> Result<()> {
        execute(reader, token, self.versions, self.step, self.gate).await
    }
}

async fn status(reader: &Reader<'_>, token: &HeaderValue) -> Result<UpgradeStatus> {
    let (_, bytes) = reader
        .get::<serde_json::Value>("/system/upgrade", Some(token))
        .await?;
    UpgradeStatus::parse(&bytes).map_err(|_| ReadError::InvalidResponse.into())
}

async fn ready(reader: &Reader<'_>, token: &HeaderValue, versions: Versions<'_>) -> Result<()> {
    let target = wave_firmware::Target {
        model: versions.model,
        sha256: versions.digest,
        target_version: versions.target,
        starting_version: versions.starting,
    };
    loop {
        let mut state = status(reader, token).await?;
        if let UpgradeStatus::Finished {
            version: Some(reported),
        } = &mut state
            && version::matches("ubiquiti", versions.target, reported)
        {
            versions.target.clone_into(reported);
        }
        match wave_firmware::after_status(&state, &target) {
            wave_firmware::Step::Reboot(_) => return Ok(()),
            wave_firmware::Step::PollStatus(_) => {
                let interval = if reader.base.starts_with("https://127.") {
                    std::time::Duration::from_millis(50)
                } else {
                    wave_firmware::POLL_INTERVAL
                };
                tokio::time::timeout_at(reader.work_deadline, sleep(interval))
                    .await
                    .map_err(|_| ReadError::Deadline)?;
            }
            _ => return Err(ReadError::InvalidResponse.into()),
        }
    }
}

async fn execute(
    reader: &Reader<'_>,
    token: &HeaderValue,
    versions: Versions<'_>,
    step: Step<'_>,
    gate: impl Future<Output = bool> + Send,
) -> Result<()> {
    let write = match step {
        Step::Upload { artifact, filename } => {
            if status(reader, token).await? != UpgradeStatus::Idle {
                return Err(ReadError::InvalidResponse.into());
            }
            reader
                .client
                .post(reader.url("/system/upgrade/direct"))
                .multipart(upload_form(artifact, filename, "file").await?)
        }
        Step::Activate => return ready(reader, token, versions).await,
        Step::Reboot => {
            ready(reader, token, versions).await?;
            reader
                .client
                .post(reader.url("/system/reboot"))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(r#"{"timeout":0}"#)
        }
        Step::Verify => return Ok(()),
    };
    if !gate.await {
        return Err(ReadError::InvalidResponse.into());
    }
    let response = reader.send(write.header(TOKEN, token.clone())).await?;
    Reader::json(response, true, reader.work_deadline).await?;
    if matches!(step, Step::Upload { .. }) {
        ready(reader, token, versions).await?;
    }
    Ok(())
}
