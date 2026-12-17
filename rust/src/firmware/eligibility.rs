//! Read-only firmware eligibility and bounded artifact access.

use std::{io, path::Path, time::Duration};

use axum::{Form, Json, extract::State};
use jiff::Timestamp;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::{Builder, TempPath};
use thiserror::Error;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
};

use crate::read_contract::ReadOutcome;

use super::{
    Artifact, Error as FirmwareError, Match, Store, check_blob, dispatch, policy, protocol,
};

/// A B4a identity read is usable for eligibility for at most this long.
const DEVICE_READ_MAX_AGE: Duration = Duration::from_mins(5);
const ARTIFACT_CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Approval {
    pub vendor: String,
    pub model: String,
    pub sha256: String,
    pub target_version: String,
    pub starting_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub vendor: String,
    pub model: String,
    pub sha256: String,
    pub target_version: String,
    pub starting_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HoldReason {
    ApprovalMismatch,
    MissingRead,
    StaleRead,
    UnknownModel,
    ModelMismatch,
    StartingVersionMismatch,
    VendorMismatch,
    UnsupportedVendor,
}

pub(super) fn has_attempt_driver(vendor: &str) -> bool {
    matches!(vendor, "tachyon" | "ubiquiti" | "cambium")
}

#[derive(Debug, Error)]
pub(super) enum ArtifactError {
    #[error("artifact is missing or unreadable")]
    Io(#[from] io::Error),
    #[error("artifact exceeds the configured size limit")]
    TooLarge,
    #[error("artifact checksum does not match approval")]
    Checksum,
}

/// A private temporary file whose contents match the approved digest.
pub(super) struct VerifiedArtifact {
    path: TempPath,
}

impl VerifiedArtifact {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

/// Check the exact approved tuple and the B4a authenticated observation.
pub(super) fn check_eligibility(
    approval: &Approval,
    candidate: &Candidate,
    read: Option<&ReadOutcome>,
    now: Timestamp,
) -> Result<(), HoldReason> {
    if approval.vendor != candidate.vendor {
        return Err(HoldReason::VendorMismatch);
    }
    let supported = has_attempt_driver(&candidate.vendor);
    #[cfg(feature = "bench")]
    let supported = supported
        || (candidate.vendor == "mikrotik"
            && crate::mikrotik::firmware::supports(super::protocol::Versions {
                model: &candidate.model,
                starting: &candidate.starting_version,
                target: &candidate.target_version,
                digest: &candidate.sha256,
            }));
    if !supported {
        return Err(HoldReason::UnsupportedVendor);
    }
    let expected = Approval {
        vendor: candidate.vendor.clone(),
        model: candidate.model.clone(),
        sha256: candidate.sha256.clone(),
        target_version: candidate.target_version.clone(),
        starting_version: candidate.starting_version.clone(),
    };
    if approval != &expected {
        return Err(HoldReason::ApprovalMismatch);
    }
    let Some(ReadOutcome::Verified {
        identity,
        observed_at,
    }) = read
    else {
        return Err(HoldReason::MissingRead);
    };
    let age = now.duration_since(*observed_at);
    if age.is_negative() || age.as_secs() > DEVICE_READ_MAX_AGE.as_secs().cast_signed() {
        return Err(HoldReason::StaleRead);
    }
    if identity.model.trim().is_empty() || identity.firmware.trim().is_empty() {
        return Err(HoldReason::UnknownModel);
    }
    if identity.model != approval.model {
        return Err(HoldReason::ModelMismatch);
    }
    if identity.firmware != approval.starting_version {
        return Err(HoldReason::StartingVersionMismatch);
    }
    Ok(())
}

/// Stream and hash an artifact into a private file before making it available.
pub(super) async fn read_artifact(
    path: &Path,
    approved_sha256: &str,
    max_bytes: u64,
) -> Result<VerifiedArtifact, ArtifactError> {
    let mut file = File::open(path).await?;
    let temporary = Builder::new().prefix("firmware-verified-").tempfile()?;
    let temporary_path = temporary.into_temp_path();
    let output = std::fs::OpenOptions::new()
        .write(true)
        .open(&temporary_path)?;
    let mut output = File::from_std(output);
    let mut total = 0u64;
    let mut chunk = vec![0; ARTIFACT_CHUNK];
    let mut hash = Sha256::new();
    loop {
        let count = file.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        let new_len = total.saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
        if new_len > max_bytes {
            return Err(ArtifactError::TooLarge);
        }
        hash.update(&chunk[..count]);
        output.write_all(&chunk[..count]).await?;
        total = new_len;
    }
    if hex_digest(hash.finalize().as_slice()) != approved_sha256 {
        return Err(ArtifactError::Checksum);
    }
    output.flush().await?;
    drop(output);
    Ok(VerifiedArtifact {
        path: temporary_path,
    })
}

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]])
        .map(char::from)
        .collect()
}

pub(super) async fn preview(
    State(store): State<Store>,
    Form(input): Form<Match>,
) -> Result<Json<Value>, FirmwareError> {
    let image: Option<Artifact> = match (
        policy::canonical_for(&input.vendor, &input.running_version),
        policy::canonical_for(&input.vendor, &input.target_version),
    ) {
        (Some(running_version), Some(target_version)) => {
            sqlx::query_as(
                "SELECT a.filename, a.size FROM firmware_artifacts a JOIN firmware_approvals p USING (sha256)
                 WHERE a.sha256 = ? AND p.vendor = ? AND p.model = ?
                   AND p.running_version = ? AND p.target_version = ?",
            )
            .bind(&input.sha256)
            .bind(&input.vendor)
            .bind(&input.model)
            .bind(running_version)
            .bind(target_version)
            .fetch_optional(&store.database)
            .await?
        }
        _ => None,
    };
    let approved = protocol::Versions {
        model: &input.model,
        starting: &input.running_version,
        target: &input.target_version,
        digest: &input.sha256,
    };
    let allowed = dispatch::protocol_allowed(&input.vendor, approved, store.dev_firmware_bench);
    #[cfg(feature = "bench")]
    let allowed = allowed
        || (input.vendor == "mikrotik"
            && !store.dev_firmware_bench
            && crate::mikrotik::firmware::endpoint().is_some()
            && crate::mikrotik::firmware::supports(approved));
    let eligible = match image {
        // The approval row only exists after an explicit admin approval,
        // so an approved downgrade is eligible here.
        Some(image)
            if policy::compatible_with_downgrade(&input, &image.filename, true) && allowed =>
        {
            let _permit = store
                .io_permit
                .try_acquire()
                .map_err(|_| FirmwareError::Busy)?;
            check_blob(&store, &input.sha256, image.size).await?
        }
        _ => false,
    };
    Ok(Json(json!({ "eligible": eligible })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_contract::{Identity, ReadOutcome, Role};

    fn tuple() -> (Approval, Candidate) {
        let fields = Candidate {
            vendor: "tachyon".into(),
            model: "TNA-301".into(),
            sha256: "abc".into(),
            target_version: "1.2.3.4".into(),
            starting_version: "1.2.3.3".into(),
        };
        let approval = Approval {
            vendor: fields.vendor.clone(),
            model: fields.model.clone(),
            sha256: fields.sha256.clone(),
            target_version: fields.target_version.clone(),
            starting_version: fields.starting_version.clone(),
        };
        (approval, fields)
    }

    fn read(model: &str, firmware: &str, observed_at: Timestamp) -> ReadOutcome {
        ReadOutcome::Verified {
            identity: Identity {
                model: model.into(),
                serial: "serial".into(),
                role: Role::Ap,
                firmware: firmware.into(),
                interface_macs: Vec::new(),
                peers: None,
            },
            observed_at,
        }
    }

    #[test]
    fn exact_tuple_with_fresh_read_is_eligible() {
        let (approval, candidate) = tuple();
        let now = Timestamp::now();
        assert_eq!(
            check_eligibility(
                &approval,
                &candidate,
                Some(&read("TNA-301", "1.2.3.3", now)),
                now
            ),
            Ok(())
        );
    }

    #[test]
    fn vendor_mismatch_holds_for_approval_or_candidate() {
        let (mut approval, mut candidate) = tuple();
        let now = Timestamp::now();
        approval.vendor = "other".into();
        assert_eq!(
            check_eligibility(&approval, &candidate, None, now),
            Err(HoldReason::VendorMismatch)
        );
        let (approval, _) = tuple();
        candidate.vendor = "other".into();
        assert_eq!(
            check_eligibility(&approval, &candidate, None, now),
            Err(HoldReason::VendorMismatch)
        );
    }

    #[test]
    fn release_approval_alone_cannot_admit_unproven_models() {
        let now = Timestamp::now();
        for (vendor, model, starting, target) in [
            ("ubiquiti", "Wave-AP", "4.1.0", "4.1.2"),
            ("cambium", "ePMP AX", "5.12.0", "5.13.0-RC28"),
        ] {
            let (mut approval, mut candidate) = tuple();
            approval.vendor = vendor.into();
            candidate.vendor = vendor.into();
            approval.model = model.into();
            candidate.model = model.into();
            approval.starting_version = starting.into();
            candidate.starting_version = starting.into();
            approval.target_version = target.into();
            candidate.target_version = target.into();
            let observed = read(model, &candidate.starting_version, now);
            assert_eq!(
                check_eligibility(&approval, &candidate, Some(&observed), now),
                Ok(())
            );
            assert!(!crate::firmware::dispatch::protocol_allowed(
                vendor,
                crate::firmware::protocol::Versions {
                    model,
                    starting: &candidate.starting_version,
                    target: &candidate.target_version,
                    digest: &candidate.sha256,
                },
                false,
            ));
        }
    }

    #[test]
    fn tuple_mismatches_hold() {
        let (approval, mut candidate) = tuple();
        for mutate in 0..4 {
            match mutate {
                0 => candidate.model = "TNA-303X".into(),
                1 => candidate.sha256 = "wrong".into(),
                2 => candidate.target_version = "wrong".into(),
                _ => candidate.starting_version = "wrong".into(),
            }
            assert_eq!(
                check_eligibility(&approval, &candidate, None, Timestamp::now()),
                Err(HoldReason::ApprovalMismatch)
            );
            let (_, reset) = tuple();
            candidate = reset;
        }
    }

    #[test]
    fn missing_stale_and_mismatched_reads_hold() {
        let (approval, candidate) = tuple();
        let now = Timestamp::now();
        assert_eq!(
            check_eligibility(&approval, &candidate, None, now),
            Err(HoldReason::MissingRead)
        );
        assert_eq!(
            check_eligibility(&approval, &candidate, Some(&read("", "1.2.3.3", now)), now),
            Err(HoldReason::UnknownModel)
        );
        assert_eq!(
            check_eligibility(
                &approval,
                &candidate,
                Some(&read("TNA-303X", "1.2.3.3", now)),
                now
            ),
            Err(HoldReason::ModelMismatch)
        );
        let old = now.checked_sub(Duration::from_hours(1)).unwrap_or(now);
        assert_eq!(
            check_eligibility(
                &approval,
                &candidate,
                Some(&read("TNA-301", "1.2.3.3", old)),
                now
            ),
            Err(HoldReason::StaleRead)
        );
        assert_eq!(
            check_eligibility(
                &approval,
                &candidate,
                Some(&read("TNA-301", "old", now)),
                now
            ),
            Err(HoldReason::StartingVersionMismatch)
        );
    }

    #[tokio::test]
    async fn artifact_reader_checks_size_checksum_and_changed_bytes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"approved bytes").unwrap();
        let checksum = hex_digest(&Sha256::digest(b"approved bytes"));
        let verified = read_artifact(file.path(), &checksum, 100).await.unwrap();
        assert_eq!(std::fs::read(verified.path()).unwrap(), b"approved bytes");
        let verified_path = verified.path().to_path_buf();
        drop(verified);
        assert!(!verified_path.exists());
        assert!(matches!(
            read_artifact(file.path(), &checksum, 2).await,
            Err(ArtifactError::TooLarge)
        ));
        assert!(matches!(
            read_artifact(file.path(), "wrong", 100).await,
            Err(ArtifactError::Checksum)
        ));
        std::fs::write(file.path(), b"changed bytes").unwrap();
        assert!(matches!(
            read_artifact(file.path(), &checksum, 100).await,
            Err(ArtifactError::Checksum)
        ));
        assert!(matches!(
            read_artifact(Path::new("missing-artifact"), &checksum, 100).await,
            Err(ArtifactError::Io(_))
        ));
    }
}
