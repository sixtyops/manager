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
    ubiquiti,
};

use super::{
    Attempt, Context, Dispatch,
    driver::{WritePhase, write_gate_allows},
    stage::StagingState,
};

#[derive(Clone, Copy)]
pub(super) enum Protocol {
    #[cfg(feature = "bench")]
    Chr(Option<[u8; 32]>),
    Tachyon,
    Wave,
    Cambium(cambium::firmware::Path),
}

pub(in crate::firmware) fn family_for<'a>(vendor: &'a str, model: &str) -> &'a str {
    crate::devices::registry::find_model(vendor, model).map_or(vendor, |spec| spec.family)
}

pub(in crate::firmware) fn protocol_allowed(
    vendor: &str,
    versions: Versions<'_>,
    bench: bool,
) -> bool {
    if vendor == "mikrotik" {
        return false;
    }
    Protocol::proven(vendor, versions).is_some() && (bench || model_proven(vendor, versions.model))
}

/// The registry `supports_firmware` flag is the one production model allowlist.
pub(super) fn model_proven(vendor: &str, model: &str) -> bool {
    crate::devices::registry::find_model(vendor, model).is_some_and(|spec| spec.supports_firmware)
}

impl Protocol {
    pub(super) fn proven(vendor: &str, versions: Versions<'_>) -> Option<Self> {
        #[cfg(feature = "bench")]
        if vendor == "mikrotik" && crate::mikrotik::firmware::supports(versions) {
            return Some(Self::Chr(None));
        }
        if vendor == "tachyon" {
            return Some(Self::Tachyon);
        }
        crate::devices::registry::find_model(vendor, versions.model)?;
        let running = version::NativeVersion::parse(vendor, versions.starting)?;
        let target = version::NativeVersion::parse(vendor, versions.target)?;
        if running == target {
            return None;
        }
        match vendor {
            "ubiquiti"
                if [running, target]
                    .iter()
                    .all(|v| matches!(v.release[0], 3 | 4)) =>
            {
                Some(Self::Wave)
            }
            "cambium" => cambium::firmware::protocol_path(versions.starting).map(Self::Cambium),
            _ => None,
        }
    }
}

impl Context {
    pub(super) fn protocol(
        &self,
        identity: &Identity,
        target: &str,
        digest: &str,
        bench: bool,
    ) -> Result<Protocol, (axum::http::StatusCode, axum::Json<Value>)> {
        Protocol::proven(
            &self.vendor,
            Versions {
                model: &identity.model,
                starting: &identity.firmware,
                target,
                digest,
            },
        )
        .filter(|_| {
            #[cfg(feature = "bench")]
            if self.vendor == "mikrotik" {
                return !bench && Some(self.address) == crate::mikrotik::firmware::endpoint();
            }
            bench || model_proven(&self.vendor, &identity.model)
        })
        .ok_or_else(|| {
            (
                axum::http::StatusCode::CONFLICT,
                axum::Json(
                    serde_json::json!({"detail":"This firmware combination has no bench proof."}),
                ),
            )
        })
    }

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
            #[cfg(feature = "bench")]
            "mikrotik" => {
                crate::mikrotik::poll(crate::transport::Transport::Ssh, target, &credential)
                    .await
                    .map(|read| (read, None))
            }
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
                        ..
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
        crate::snapshots::native_export(&self.vendor, &export.ok_or(ReadError::InvalidResponse)?)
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
                    versions,
                    proof,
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
        let transfer = matches!(step, Step::Upload { .. } | Step::Activate)
            || self.context.vendor == "mikrotik" && matches!(step, Step::Reboot);
        let target = self.context.target(if transfer {
            super::STAGE_TIMEOUT
        } else {
            super::DEVICE_TIMEOUT
        });
        let credential = self.context.credential();
        let gate = async {
            #[cfg(feature = "bench")]
            if matches!(self.protocol, Protocol::Chr(_)) && !self.chr_binding_valid(attempt).await {
                return false;
            }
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
                cambium::firmware::run(target, &credential, versions(attempt), approval, step, gate)
                    .await
            }
            #[cfg(feature = "bench")]
            Protocol::Chr(Some(digest)) => {
                crate::mikrotik::firmware::run(
                    target,
                    &credential,
                    versions(attempt),
                    step,
                    digest,
                    gate,
                )
                .await
            }
            #[cfg(feature = "bench")]
            Protocol::Chr(None) => Err(ReadError::IdentityMismatch),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_model_proof_is_specific_to_the_vendor_and_model() {
        assert!(model_proven("ubiquiti", "Wave-AP-Micro"));
        assert!(model_proven("cambium", "ePMP AC"));
        assert!(!model_proven("ubiquiti", "Wave-Nano"));
        assert!(!model_proven("cambium", "ePMP AX"));
        assert!(!model_proven("cambium", "Wave-AP-Micro"));
        assert!(!model_proven("ubiquiti", "unknown"));
        assert!(!model_proven("tachyon", "TNA-999"));
    }

    #[test]
    fn tns_100_dispatch_needs_the_bench_until_promoted() {
        let versions = Versions {
            model: "TNS-100",
            starting: "1.12.8.54729",
            target: "1.12.9.54736",
            digest: "",
        };
        assert!(!model_proven("tachyon", "TNS-100"));
        assert!(!protocol_allowed("tachyon", versions, false));
        assert!(protocol_allowed("tachyon", versions, true));
        // Production radio regression: proven radios keep production dispatch.
        let radio = Versions {
            model: "TNA-301",
            ..versions
        };
        assert!(protocol_allowed("tachyon", radio, false));
    }

    #[test]
    fn model_proof_matches_the_registry_for_every_model() {
        for spec in crate::devices::registry::SUPPORTED_MODELS {
            assert_eq!(
                model_proven(spec.vendor.as_str(), spec.model),
                spec.supports_firmware,
                "{} {}",
                spec.vendor,
                spec.model
            );
        }
    }

    #[test]
    fn native_protocol_selection_uses_runtime_versions_and_known_models() {
        for (vendor, model, running, target, bench_allowed, prod_allowed) in [
            ("ubiquiti", "Wave-AP-Micro", "4.1.0", "4.1.2", true, true),
            ("cambium", "ePMP AC", "4.6.2STA", "4.8.0", true, true),
            ("cambium", "ePMP AX", "5.12.0", "5.13.0-RC28", true, false),
            ("cambium", "unknown", "4.8.0", "5.7.2", false, false),
            (
                "ubiquiti",
                "Wave-AP-Micro",
                "4.1.0",
                "invalid",
                false,
                false,
            ),
        ] {
            let versions = Versions {
                model,
                starting: running,
                target,
                digest: "",
            };
            assert_eq!(
                protocol_allowed(vendor, versions, true),
                bench_allowed,
                "{model}"
            );
            assert_eq!(
                protocol_allowed(vendor, versions, false),
                prod_allowed,
                "{model}"
            );
        }
    }
}
