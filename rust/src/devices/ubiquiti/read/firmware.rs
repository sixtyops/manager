use reqwest::header::HeaderValue;
use reqwest::{Response, StatusCode};
use serde_json::Value;
use tokio::time::{Instant, sleep};

use crate::{
    firmware::protocol::{Step, Versions, upload_form, version},
    read_contract::{Credential, Identity, ReadError, Target, tls},
};

use super::{
    Reader, Result, TOKEN, WaveReadError, WaveReadOutcome, check_http_status, check_json_status,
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
    let (client, verifier) = tls::firmware_client(target.approved_pin)?;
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

fn warn_upgrade(step: &str, http_status: u16, upgrade_status: &str) {
    tracing::warn!(
        step,
        http_status,
        upgrade_status,
        "ubiquiti.firmware_rejected"
    );
}

fn diagnostic_token(bytes: &[u8]) -> &'static str {
    let Ok(Value::Object(object)) = serde_json::from_slice(bytes) else {
        return "invalid_json";
    };
    match object.get("status") {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::String(token)) => match token.as_str() {
            "" => "empty",
            "idle" => "idle",
            "none" => "none",
            "ready" => "ready",
            "in_progress" => "in_progress",
            "running" => "running",
            "uploading" => "uploading",
            "finished" => "finished",
            "failed" => "failed",
            "error" => "error",
            _ => "unexpected",
        },
        Some(_) => "invalid_type",
    }
}

async fn upgrade_json(reader: &Reader<'_>, response: Response, step: &str) -> Result<Vec<u8>> {
    let http_status = response.status();
    let code = http_status.as_u16();
    check_http_status(http_status, true)
        .inspect_err(|_| warn_upgrade(step, code, "unavailable"))?;
    let bytes = Reader::body(response, reader.work_deadline)
        .await
        .inspect_err(|_| warn_upgrade(step, code, "unavailable"))?;
    check_json_status(&bytes, true)
        .inspect_err(|_| warn_upgrade(step, code, diagnostic_token(&bytes)))?;
    Ok(bytes)
}

async fn status(
    reader: &Reader<'_>,
    token: &HeaderValue,
) -> Result<(u16, &'static str, UpgradeStatus)> {
    let request = reader
        .client
        .get(reader.url("/system/upgrade"))
        .header(TOKEN, token.clone());
    let response = reader
        .send(request)
        .await
        .inspect_err(|_| warn_upgrade("status", 0, "unavailable"))?;
    let http_status = response.status().as_u16();
    if response.status() == StatusCode::NOT_FOUND {
        return Ok((http_status, "not_found", UpgradeStatus::Idle));
    }
    let bytes = upgrade_json(reader, response, "status").await?;
    let status_token = diagnostic_token(&bytes);
    let state = UpgradeStatus::parse(&bytes).map_err(|_| {
        warn_upgrade("status", http_status, status_token);
        ReadError::InvalidResponse
    })?;
    Ok((http_status, status_token, state))
}

async fn ready(reader: &Reader<'_>, token: &HeaderValue, versions: Versions<'_>) -> Result<()> {
    let target = wave_firmware::Target {
        model: versions.model,
        sha256: versions.digest,
        target_version: versions.target,
        starting_version: versions.starting,
    };
    loop {
        let (http_status, status_token, mut state) = status(reader, token).await?;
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
                    .map_err(|_| {
                        warn_upgrade("wait_for_image", http_status, status_token);
                        ReadError::Deadline
                    })?;
            }
            _ => {
                warn_upgrade("wait_for_image", http_status, status_token);
                return Err(ReadError::InvalidResponse.into());
            }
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
            let (http_status, status_token, state) = status(reader, token).await?;
            if state != UpgradeStatus::Idle {
                warn_upgrade("before_upload", http_status, status_token);
                return Err(ReadError::InvalidResponse.into());
            }
            let form = upload_form(artifact, filename, "file")
                .await
                .inspect_err(|_| warn_upgrade("upload", 0, "unavailable"))?;
            reader
                .client
                .post(reader.url("/system/upgrade/direct"))
                .multipart(form)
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
    let request = write.header(TOKEN, token.clone());
    if matches!(step, Step::Upload { .. }) {
        let response = reader
            .send(request)
            .await
            .inspect_err(|_| warn_upgrade("upload", 0, "unavailable"))?;
        upgrade_json(reader, response, "upload").await?;
        return ready(reader, token, versions).await;
    }
    let response = reader.send(request).await?;
    Reader::json(response, true, reader.work_deadline).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::diagnostic_token;

    #[test]
    fn upgrade_diagnostics_only_return_allowlisted_tokens() {
        assert_eq!(
            diagnostic_token(br#"{"status":"ready","token":"secret-marker"}"#),
            "ready"
        );
        assert_eq!(
            diagnostic_token(br#"{"status":"secret-marker"}"#),
            "unexpected"
        );
        assert_eq!(
            diagnostic_token(br#"{"status":{"token":"secret-marker"}}"#),
            "invalid_type"
        );
        assert_eq!(diagnostic_token(b"secret-marker"), "invalid_json");
    }
}
