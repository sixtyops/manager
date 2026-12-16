use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use jiff::Timestamp;
use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::{
    cambium,
    firmware::protocol::{Step, Versions, version},
    read_contract::{Identity, ReadError, ReadOutcome, Target},
    ubiquiti::{self, firmware_policy as wave_firmware},
};

use super::{
    Attempt, Context, Dispatch,
    driver::{WritePhase, write_gate_allows},
    stage::StagingState,
};

#[derive(Clone, Copy)]
pub(super) enum Protocol {
    Tachyon,
    Wave,
    Cambium(cambium::firmware::BenchApproval),
}

pub(in crate::firmware) fn family_for<'a>(vendor: &'a str, model: &str) -> &'a str {
    crate::devices::registry::find_model(vendor, model).map_or(vendor, |spec| spec.family)
}

pub(in crate::firmware) fn has_proof(vendor: &str, versions: Versions<'_>) -> bool {
    Protocol::proven(vendor, versions).is_some()
}

impl Protocol {
    pub(super) fn require_proof(
        vendor: &str,
        identity: &Identity,
        target: &str,
        digest: &str,
    ) -> Result<Self, (axum::http::StatusCode, axum::Json<Value>)> {
        Self::proven(
            vendor,
            Versions {
                model: &identity.model,
                starting: &identity.firmware,
                target,
                digest,
            },
        )
        .ok_or_else(|| {
            (
                axum::http::StatusCode::CONFLICT,
                axum::Json(
                    serde_json::json!({"detail":"This firmware combination has no bench proof."}),
                ),
            )
        })
    }

    pub(super) fn proven(vendor: &str, versions: Versions<'_>) -> Option<Self> {
        match vendor {
            "tachyon" => Some(Self::Tachyon),
            "ubiquiti" => wave_firmware::check_evidence(
                wave_firmware::BENCH_EVIDENCE,
                &wave_firmware::Target {
                    model: versions.model,
                    sha256: versions.digest,
                    target_version: versions.target,
                    starting_version: versions.starting,
                },
            )
            .ok()
            .map(|()| Self::Wave),
            "cambium" => cambium::firmware::proof(versions)
                .copied()
                .map(Self::Cambium),
            _ => None,
        }
    }
}

impl Context {
    pub(super) fn target(&self, timeout: Duration) -> Target<'_> {
        Target {
            address: self.address,
            approved_pin: Some(self.pin),
            expected: &self.expected,
            deadline: Instant::now() + timeout,
        }
    }

    pub(super) async fn read_vendor(
        &self,
        timeout: Duration,
    ) -> Result<(ReadOutcome, Option<Vec<u8>>), ReadError> {
        let target = self.target(timeout);
        let credential = self.credential();
        match self.vendor.as_str() {
            "tachyon" => crate::tachyon::poll(target, &credential)
                .await
                .map(|read| (read, None)),
            "ubiquiti" => {
                match ubiquiti::poll(target, &credential)
                    .await
                    .map_err(|err| match err {
                        ubiquiti::WaveReadError::Read(error) => error,
                        _ => ReadError::Authentication,
                    })? {
                    ubiquiti::WaveReadOutcome::Verified {
                        identity,
                        observed_at,
                        native_export,
                    } => Ok((
                        ReadOutcome::Verified {
                            identity,
                            observed_at,
                        },
                        Some(native_export),
                    )),
                    ubiquiti::WaveReadOutcome::TrustPending(pin) => {
                        Ok((ReadOutcome::TrustPending(pin), None))
                    }
                }
            }
            "cambium" => cambium::poll(target, &credential)
                .await
                .map(|read| {
                    (
                        read.outcome,
                        read.native_export.map(|export| export.to_vec()),
                    )
                })
                .map_err(|err| match err {
                    cambium::PollError::Read(error) => error,
                    cambium::PollError::IncompleteExport => ReadError::InvalidResponse,
                    _ => ReadError::Authentication,
                }),
            _ => Err(ReadError::IdentityMismatch),
        }
    }

    pub(super) async fn snapshot(&self) -> Result<Map<String, Value>, ReadError> {
        if self.vendor == "tachyon" {
            return self.connect().await?.0.read_config().await;
        }
        let (read, export) = self.read_vendor(super::DEVICE_TIMEOUT).await?;
        let ReadOutcome::Verified { .. } = read else {
            return Err(ReadError::IdentityMismatch);
        };
        serde_json::from_slice(&export.ok_or(ReadError::InvalidResponse)?)
            .map_err(|_| ReadError::InvalidResponse)
    }

    pub(super) async fn recover_vendor(
        &self,
        versions: Versions<'_>,
    ) -> Result<Identity, ReadError> {
        let target = self.target(super::DEVICE_TIMEOUT);
        let credential = self.credential();
        let mut identity = match Protocol::proven(&self.vendor, versions) {
            Some(Protocol::Wave) => self.read_vendor_identity().await?,
            Some(Protocol::Cambium(proof)) => {
                cambium::firmware::run(
                    target,
                    &credential,
                    &proof,
                    Step::Verify,
                    std::future::ready(false),
                )
                .await?
            }
            _ => return Err(ReadError::IdentityMismatch),
        };
        if !version::matches(&self.vendor, versions.target, &identity.firmware) {
            return Err(ReadError::InvalidResponse);
        }
        versions.target.clone_into(&mut identity.firmware);
        Ok(identity)
    }

    pub(super) async fn read_vendor_identity(&self) -> Result<Identity, ReadError> {
        match self.read_vendor(super::DEVICE_TIMEOUT).await?.0 {
            ReadOutcome::Verified { identity, .. } => Ok(identity),
            ReadOutcome::TrustPending(_) => Err(ReadError::IdentityMismatch),
        }
    }
}

impl Dispatch {
    pub(super) async fn native_step(
        &self,
        attempt: &Attempt,
        step: Step<'_>,
        phase: WritePhase,
        sent: &AtomicBool,
    ) -> Result<Identity, ReadError> {
        let target = self
            .context
            .target(if matches!(step, Step::Upload { .. } | Step::Activate) {
                super::STAGE_TIMEOUT
            } else {
                super::DEVICE_TIMEOUT
            });
        let credential = self.context.credential();
        let gate = async {
            let allowed = write_gate_allows(
                &self.database,
                &self.gate,
                Timestamp::now().as_millisecond(),
                phase,
            )
            .await;
            if allowed {
                sent.store(true, Ordering::Relaxed);
            }
            allowed
        };
        match self.protocol {
            Protocol::Wave => {
                ubiquiti::firmware::run(target, &credential, versions(attempt), step, gate).await
            }
            Protocol::Cambium(approval) => {
                cambium::firmware::run(target, &credential, &approval, step, gate).await
            }
            Protocol::Tachyon => Err(ReadError::IdentityMismatch),
        }
    }
}

pub(super) fn versions(attempt: &Attempt) -> Versions<'_> {
    Versions {
        model: &attempt.model,
        starting: &attempt.starting_version,
        target: &attempt.target_version,
        digest: &attempt.artifact_sha256,
    }
}

impl Dispatch {
    pub(super) async fn read_staging_state(&self, target_version: &str) -> StagingState {
        if !matches!(self.protocol, Protocol::Tachyon) {
            return StagingState::Unreadable;
        }
        let Ok((session, _)) = self.context.connect().await else {
            return StagingState::Unreadable;
        };
        let Ok(banks) = session.bootbank().await else {
            return StagingState::Unreadable;
        };
        if banks.active.firmux == target_version || banks.backup.firmux == target_version {
            StagingState::Staged
        } else {
            StagingState::NotStaged
        }
    }
}
