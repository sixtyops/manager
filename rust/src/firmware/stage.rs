//! Part 2b: bounded upload streaming, exact-match gate, intent-before-dispatch.
//!
//! States and write boundary: an `Eligible` attempt transitions to `Staging`
//! (the durable intent) before any device dispatch, then to `Staged` only when
//! the dispatch reply or a staging read-back confirms the image is staged.
//! Activation, reboot and verify are part 3 and are not reachable here.
//!
//! Failure rules: checksum mismatch or oversize rejects before intent is
//! recorded and before dispatch. Unknown or mismatched model/image/version
//! holds via the part 1 eligibility check and never dispatches. A known
//! dispatch failure moves `Staging -> Failed`. A lost reply never retries
//! blindly: staging state is read back first, and only an explicit
//! not-staged read-back allows one re-dispatch; anything unreadable holds.

use std::path::Path;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tempfile::TempPath;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    attempt::{Attempt, AttemptError, State},
    eligibility::{Approval, Candidate, check_eligibility, read_artifact},
};
use crate::{firmware::Match, read_contract::ReadOutcome};

const CHUNK: usize = 64 * 1024;

#[derive(Debug, Error)]
pub(super) enum StageError {
    #[error("upload exceeds the size limit")]
    TooLarge,
    #[error("upload checksum does not match the approved checksum")]
    ChecksumMismatch,
    #[error("image does not exactly match the approved model, image and version")]
    Blocked(super::eligibility::HoldReason),
    #[error("attempt state is not eligible")]
    NotEligible,
    #[error("dispatch failed")]
    Dispatch,
    #[error("staging state could not be confirmed after a lost reply")]
    Held,
    #[error(transparent)]
    Attempt(#[from] AttemptError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DispatchReply {
    Accepted,
    /// The write may have landed; the reply was not received.
    LostReply,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StagingState {
    Staged,
    NotStaged,
    Unreadable,
}

/// The B5c executor contract for one stage step: dispatch only against a
/// recorded intent, and expose a staging read-back for lost-reply recovery.
/// Implementations must not stage anything for an attempt they were not
/// handed after the `Staging` transition committed.
pub(super) trait StageDispatch {
    async fn dispatch_stage(
        &self,
        attempt: &Attempt,
        artifact: &Path,
    ) -> Result<DispatchReply, StageError>;
    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, StageError>;
}

/// Stream an upload to a private temp file, enforcing the byte bound while
/// hashing. Rejects oversize and checksum mismatch; nothing is dispatched.
pub(super) async fn receive_upload<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    approved_sha256: &str,
    max_bytes: u64,
) -> Result<(TempPath, String, u64), StageError> {
    let temporary = tempfile::Builder::new()
        .prefix("firmware-stage-")
        .tempfile()?;
    let path = temporary.into_temp_path();
    let mut output =
        tokio::fs::File::from_std(std::fs::OpenOptions::new().write(true).open(&path)?);
    let mut hash = Sha256::new();
    let mut total = 0u64;
    let mut chunk = vec![0u8; CHUNK];
    loop {
        let count = reader.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(u64::try_from(count).unwrap_or(u64::MAX))
            .ok_or(StageError::TooLarge)?;
        if total > max_bytes {
            return Err(StageError::TooLarge);
        }
        hash.update(&chunk[..count]);
        output.write_all(&chunk[..count]).await?;
    }
    output.flush().await?;
    let digest = super::hex_digest(hash);
    if digest != approved_sha256 {
        return Err(StageError::ChecksumMismatch);
    }
    Ok((path, digest, total))
}

/// Stage one eligible attempt. `artifact` is bounded and checksum-verified
/// again on disk; intent is recorded before dispatch; a lost reply reads
/// staging state before any retry.
#[expect(
    clippy::too_many_lines,
    reason = "Keep stage intent and lost-reply recovery in one auditable flow"
)]
pub(super) async fn stage_attempt<D: StageDispatch>(
    db: &SqlitePool,
    attempt: &mut Attempt,
    read: Option<&ReadOutcome>,
    now: jiff::Timestamp,
    artifact: &Path,
    max_bytes: u64,
    dispatch: &D,
) -> Result<(), StageError> {
    if attempt.state != State::Eligible {
        return Err(StageError::NotEligible);
    }
    let approved = sqlx::query_scalar::<_, String>(
        "SELECT a.filename FROM firmware_artifacts a JOIN firmware_approvals p USING (sha256)
         WHERE a.sha256 = ? AND p.vendor = 'tachyon' AND p.model = ?
           AND p.running_version = ? AND p.target_version = ?",
    )
    .bind(&attempt.artifact_sha256)
    .bind(&attempt.model)
    .bind(&attempt.starting_version)
    .bind(&attempt.target_version)
    .fetch_optional(db)
    .await
    .map_err(AttemptError::from)?;
    let Some(approved) = approved else {
        return Err(StageError::Blocked(
            super::eligibility::HoldReason::ApprovalMismatch,
        ));
    };
    let filename = approved;
    let candidate_match = Match {
        sha256: attempt.artifact_sha256.clone(),
        vendor: "tachyon".into(),
        model: attempt.model.clone(),
        running_version: attempt.starting_version.clone(),
        target_version: attempt.target_version.clone(),
    };
    if !super::policy::compatible(&candidate_match, &filename) {
        return Err(StageError::Blocked(
            super::eligibility::HoldReason::ApprovalMismatch,
        ));
    }
    let approval = Approval {
        vendor: "tachyon".into(),
        model: attempt.model.clone(),
        sha256: attempt.artifact_sha256.clone(),
        target_version: attempt.target_version.clone(),
        starting_version: attempt.starting_version.clone(),
    };
    let candidate = Candidate {
        vendor: "tachyon".into(),
        model: attempt.model.clone(),
        sha256: attempt.artifact_sha256.clone(),
        target_version: attempt.target_version.clone(),
        starting_version: attempt.starting_version.clone(),
    };
    check_eligibility(&approval, &candidate, read, now).map_err(StageError::Blocked)?;
    // Bound and checksum the exact bytes that will be dispatched.
    let verified = read_artifact(artifact, &attempt.artifact_sha256, max_bytes)
        .await
        .map_err(|error| match error {
            super::eligibility::ArtifactError::TooLarge => StageError::TooLarge,
            super::eligibility::ArtifactError::Checksum => StageError::ChecksumMismatch,
            super::eligibility::ArtifactError::Io(inner) => StageError::Io(inner),
        })?;
    // Intent first: the durable `Staging` transition is the write boundary.
    attempt
        .transition(db, State::Staging, Some("stage_intent"))
        .await?;
    match dispatch.dispatch_stage(attempt, verified.path()).await {
        Ok(DispatchReply::Accepted) => {
            attempt
                .transition(db, State::Staged, Some("staged"))
                .await?;
        }
        Ok(DispatchReply::LostReply) => match dispatch.read_staging(attempt).await {
            Ok(StagingState::Staged) => {
                attempt
                    .transition(db, State::Staged, Some("staged"))
                    .await?;
            }
            Ok(StagingState::NotStaged) => {
                // Read-back happened before this single retry.
                match dispatch.dispatch_stage(attempt, verified.path()).await {
                    Ok(DispatchReply::Accepted) => {
                        attempt
                            .transition(db, State::Staged, Some("staged"))
                            .await?;
                    }
                    Ok(DispatchReply::LostReply) => {
                        attempt
                            .transition(db, State::Held, Some("stage_reply_lost"))
                            .await?;
                        return Err(StageError::Held);
                    }
                    Err(_) => {
                        attempt
                            .transition(db, State::Failed, Some("stage_failed"))
                            .await?;
                        return Err(StageError::Dispatch);
                    }
                }
            }
            _ => {
                attempt
                    .transition(db, State::Held, Some("stage_unreadable"))
                    .await?;
                return Err(StageError::Held);
            }
        },
        Err(_) => {
            attempt
                .transition(db, State::Failed, Some("stage_failed"))
                .await?;
            return Err(StageError::Dispatch);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_contract::{Identity, Role};
    use std::{path::PathBuf, sync::Mutex};

    fn digest(bytes: &[u8]) -> String {
        let mut hash = Sha256::new();
        hash.update(bytes);
        super::super::hex_digest(hash)
    }

    struct Fake {
        calls: Mutex<Vec<&'static str>>,
        reply: DispatchReply,
        readback: StagingState,
        fail: bool,
    }
    impl Fake {
        fn new(reply: DispatchReply, readback: StagingState) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                reply,
                readback,
                fail: false,
            }
        }
        fn calls(&self) -> Vec<&'static str> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }
    impl StageDispatch for Fake {
        async fn dispatch_stage(
            &self,
            _a: &Attempt,
            _p: &Path,
        ) -> Result<DispatchReply, StageError> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("dispatch");
            tokio::task::yield_now().await;
            if self.fail {
                return Err(StageError::Dispatch);
            }
            Ok(self.reply.clone())
        }
        async fn read_staging(&self, _a: &Attempt) -> Result<StagingState, StageError> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("read_staging");
            tokio::task::yield_now().await;
            Ok(self.readback.clone())
        }
    }

    struct Checking {
        db: SqlitePool,
    }

    impl StageDispatch for Checking {
        async fn dispatch_stage(
            &self,
            attempt: &Attempt,
            _path: &Path,
        ) -> Result<DispatchReply, StageError> {
            let state: String =
                sqlx::query_scalar("SELECT state FROM firmware_attempts WHERE id=?")
                    .bind(attempt.id)
                    .fetch_one(&self.db)
                    .await
                    .expect("state");
            assert_eq!(state, "staging");
            Ok(DispatchReply::Accepted)
        }

        async fn read_staging(&self, _attempt: &Attempt) -> Result<StagingState, StageError> {
            tokio::task::yield_now().await;
            Ok(StagingState::Staged)
        }
    }

    async fn setup(bytes: &[u8], model: &str) -> (SqlitePool, Attempt, PathBuf) {
        let db = SqlitePool::connect("sqlite::memory:").await.expect("db");
        sqlx::query("CREATE TABLE firmware_artifacts (id INTEGER PRIMARY KEY, sha256 TEXT NOT NULL UNIQUE, filename TEXT NOT NULL, size INTEGER NOT NULL)")
            .execute(&db).await.expect("artifacts");
        sqlx::query("CREATE TABLE firmware_approvals (sha256 TEXT NOT NULL, vendor TEXT NOT NULL, model TEXT NOT NULL, running_version TEXT NOT NULL, target_version TEXT NOT NULL)")
            .execute(&db).await.expect("approvals");
        sqlx::query("CREATE TABLE firmware_attempts (id INTEGER PRIMARY KEY, device_id INTEGER NOT NULL, artifact_sha256 TEXT NOT NULL, model TEXT NOT NULL, starting_version TEXT NOT NULL, target_version TEXT NOT NULL, state TEXT NOT NULL, outcome TEXT, created_at TEXT NOT NULL DEFAULT '', updated_at TEXT NOT NULL DEFAULT '')")
            .execute(&db).await.expect("attempts");
        let sha = digest(bytes);
        sqlx::query("INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, 'tna-30x-1.15.1-r55177.bin', ?)")
            .bind(&sha).bind(i64::try_from(bytes.len()).unwrap_or(0)).execute(&db).await.expect("artifact row");
        sqlx::query("INSERT INTO firmware_approvals (sha256, vendor, model, running_version, target_version) VALUES (?, 'tachyon', ?, '1.12.3.55002', '1.15.1.55177')")
            .bind(&sha).bind(model).execute(&db).await.expect("approval row");
        sqlx::query("INSERT INTO firmware_attempts (device_id, artifact_sha256, model, starting_version, target_version, state) VALUES (1, ?, ?, '1.12.3.55002', '1.15.1.55177', 'eligible')")
            .bind(&sha).bind(model).execute(&db).await.expect("attempt row");
        let attempt = Attempt::load(&db, 1).await.expect("load");
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("image.bin");
        std::fs::write(&path, bytes).expect("write");
        // Leak the tempdir handle intentionally: the path must outlive setup.
        std::mem::forget(dir);
        (db, attempt, path)
    }

    fn fresh_read(model: &str) -> ReadOutcome {
        ReadOutcome::Verified {
            identity: Identity {
                model: model.into(),
                serial: "s".into(),
                role: Role::Ap,
                firmware: "1.12.3.55002".into(),
                interface_macs: Vec::new(),
                peers: None,
            },
            observed_at: jiff::Timestamp::now(),
        }
    }

    #[tokio::test]
    async fn checksum_mismatch_rejected_before_dispatch() {
        let (db, mut attempt, path) = setup(b"image-bytes", "TNA-301").await;
        let fake = Fake::new(DispatchReply::Accepted, StagingState::Staged);
        // Corrupt the on-disk bytes after setup: stored digest no longer matches.
        std::fs::write(&path, b"tampered-bytes").expect("tamper");
        let err = stage_attempt(
            &db,
            &mut attempt,
            Some(&fresh_read("TNA-301")),
            jiff::Timestamp::now(),
            &path,
            1 << 20,
            &fake,
        )
        .await;
        assert!(matches!(err, Err(StageError::ChecksumMismatch)));
        assert_eq!(fake.calls(), Vec::<&str>::new());
        assert_eq!(
            Attempt::load(&db, 1).await.expect("load").state,
            State::Eligible
        );
    }

    #[tokio::test]
    async fn oversize_upload_rejected() {
        let err = receive_upload(&b"0123456789"[..], &digest(b"0123456789"), 4).await;
        assert!(matches!(err, Err(StageError::TooLarge)));
    }

    #[tokio::test]
    async fn unknown_model_blocked_before_dispatch() {
        let (db, mut attempt, path) = setup(b"image-bytes", "TNA-301").await;
        let fake = Fake::new(DispatchReply::Accepted, StagingState::Staged);
        let err = stage_attempt(
            &db,
            &mut attempt,
            Some(&fresh_read("UNKNOWN-999")),
            jiff::Timestamp::now(),
            &path,
            1 << 20,
            &fake,
        )
        .await;
        assert!(err.is_err());
        assert_eq!(fake.calls(), Vec::<&str>::new());
        assert_eq!(
            Attempt::load(&db, 1).await.expect("load").state,
            State::Eligible
        );
    }

    #[tokio::test]
    async fn intent_recorded_before_dispatch() {
        let (db, mut attempt, path) = setup(b"image-bytes", "TNA-301").await;
        stage_attempt(
            &db,
            &mut attempt,
            Some(&fresh_read("TNA-301")),
            jiff::Timestamp::now(),
            &path,
            1 << 20,
            &Checking { db: db.clone() },
        )
        .await
        .expect("staged");
        assert_eq!(attempt.state, State::Staged);
    }

    #[tokio::test]
    async fn lost_reply_reads_staging_before_any_retry() {
        let (db, mut attempt, path) = setup(b"image-bytes", "TNA-301").await;
        let fake = Fake::new(DispatchReply::LostReply, StagingState::Staged);
        stage_attempt(
            &db,
            &mut attempt,
            Some(&fresh_read("TNA-301")),
            jiff::Timestamp::now(),
            &path,
            1 << 20,
            &fake,
        )
        .await
        .expect("staged via readback");
        assert_eq!(fake.calls(), ["dispatch", "read_staging"]);
        assert_eq!(attempt.state, State::Staged);
    }
}
