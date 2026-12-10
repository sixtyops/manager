//! Credential rotation driver (slice B8h part 1).
//!
//! Stages a pending secret version, adds it to the device, proves a fresh
//! login with it, verifies the secret version, and only then retires the
//! old credential. Unknown outcomes never allow retirement or replay.
//! Device IO binding to the executor lives in [`executor`] (part 2).

use std::fmt;

use crate::recovery::SecretStore;

pub(crate) mod executor;
pub(crate) mod tachyon_users;

/// Outcome reported by a device call. `Unknown` means the call may or may
/// not have taken effect on the device, so it must never be treated as
/// success and never blindly replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallOutcome {
    Ok,
    Failed,
    Unknown,
}

/// Minimal device surface needed for rotation. Implemented by an in-memory
/// fake in tests; the real executor binding arrives in part 2.
pub trait CredentialDevice: Send + Sync {
    async fn add_credential(&self, device_id: &str, secret: &[u8]) -> CallOutcome;
    async fn prove_fresh_login(&self, device_id: &str, secret: &[u8]) -> CallOutcome;
    async fn retire_old(&self, device_id: &str) -> CallOutcome;
}

/// Error from staging or verifying a secret version. Carries no secret data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretVersionError {
    Unavailable,
}

impl fmt::Display for SecretVersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => write!(f, "secret version store unavailable"),
        }
    }
}

/// Staging and verification of secret versions. The real store delegates to
/// `stage_secret_in` / `verify_secret_in` (via `stage_secret` /
/// `verify_secret`, which wrap them in an immediate transaction): staging
/// creates a `pending` version and verification promotes it to `verified`
/// and retires earlier versions.
pub trait SecretVersionStore: Send + Sync {
    async fn stage_secret_version(
        &self,
        secret_id: &str,
        value: &[u8],
    ) -> Result<i64, SecretVersionError>;
    async fn verify_secret_version(
        &self,
        secret_id: &str,
        version: i64,
    ) -> Result<(), SecretVersionError>;
}

impl SecretVersionStore for SecretStore {
    async fn stage_secret_version(
        &self,
        secret_id: &str,
        value: &[u8],
    ) -> Result<i64, SecretVersionError> {
        self.stage_secret(secret_id, value)
            .await
            .map_err(|_| SecretVersionError::Unavailable)
    }

    async fn verify_secret_version(
        &self,
        secret_id: &str,
        version: i64,
    ) -> Result<(), SecretVersionError> {
        self.verify_secret(secret_id, version)
            .await
            .map_err(|_| SecretVersionError::Unavailable)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationState {
    Current,
    Pending,
    Verified,
    Retired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldReason {
    StageFailed,
    AddFailed,
    FreshLoginFailed,
    ProofUnknown,
    VerifyFailed,
    RetireFailed,
    RetireUnknown,
}

impl fmt::Display for HeldReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::StageFailed => "stage_failed",
            Self::AddFailed => "add_failed",
            Self::FreshLoginFailed => "fresh_login_failed",
            Self::ProofUnknown => "proof_unknown",
            Self::VerifyFailed => "verify_failed",
            Self::RetireFailed => "retire_failed",
            Self::RetireUnknown => "retire_unknown",
        };
        f.write_str(text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannedStep {
    StagePendingVersion,
    AddCredential,
    ProveFreshLogin,
    VerifySecretVersion,
    RetireOld,
}

pub fn planned_steps() -> Vec<PlannedStep> {
    vec![
        PlannedStep::StagePendingVersion,
        PlannedStep::AddCredential,
        PlannedStep::ProveFreshLogin,
        PlannedStep::VerifySecretVersion,
        PlannedStep::RetireOld,
    ]
}

#[derive(Debug)]
pub enum RotationOutcome {
    Completed {
        device_id: String,
        secret_version: i64,
        state: RotationState,
    },
    Held {
        device_id: String,
        secret_version: Option<i64>,
        state: RotationState,
        reason: HeldReason,
    },
    DryRun {
        device_id: String,
        planned_steps: Vec<PlannedStep>,
    },
}

pub struct RotationRequest<'a> {
    pub device_id: &'a str,
    pub secret_id: &'a str,
    pub new_secret: &'a [u8],
    pub dry_run: bool,
}

fn held(
    request: &RotationRequest<'_>,
    secret_version: Option<i64>,
    state: RotationState,
    reason: HeldReason,
) -> RotationOutcome {
    // Only device_id and reason are logged. Secret bytes are never logged,
    // formatted, or included in any Debug output on this path.
    tracing::warn!(
        event = "credential.rotation_held",
        device_id = %request.device_id,
        reason = %reason,
        "credential rotation held"
    );
    RotationOutcome::Held {
        device_id: request.device_id.to_owned(),
        secret_version,
        state,
        reason,
    }
}

/// Run one rotation. Retirement happens only after a successful fresh-login
/// proof and secret verification. An `Unknown` add outcome is resolved by a
/// single `prove_fresh_login` call before any retry; the add is never
/// replayed, and a still-unknown proof holds the rotation.
pub async fn rotate_credential<D, S>(
    device: &D,
    store: &S,
    request: &RotationRequest<'_>,
) -> RotationOutcome
where
    D: CredentialDevice,
    S: SecretVersionStore,
{
    if request.dry_run {
        return RotationOutcome::DryRun {
            device_id: request.device_id.to_owned(),
            planned_steps: planned_steps(),
        };
    }

    let Ok(version) = store
        .stage_secret_version(request.secret_id, request.new_secret)
        .await
    else {
        return held(
            request,
            None,
            RotationState::Current,
            HeldReason::StageFailed,
        );
    };

    // Add the new credential. On Unknown, prove once with a fresh login
    // before any retry instead of replaying the add.
    match device
        .add_credential(request.device_id, request.new_secret)
        .await
    {
        CallOutcome::Failed => {
            return held(
                request,
                Some(version),
                RotationState::Pending,
                HeldReason::AddFailed,
            );
        }
        CallOutcome::Ok | CallOutcome::Unknown => {}
    }
    match device
        .prove_fresh_login(request.device_id, request.new_secret)
        .await
    {
        CallOutcome::Ok => {}
        CallOutcome::Failed => {
            return held(
                request,
                Some(version),
                RotationState::Pending,
                HeldReason::FreshLoginFailed,
            );
        }
        CallOutcome::Unknown => {
            return held(
                request,
                Some(version),
                RotationState::Pending,
                HeldReason::ProofUnknown,
            );
        }
    }

    if store
        .verify_secret_version(request.secret_id, version)
        .await
        .is_err()
    {
        return held(
            request,
            Some(version),
            RotationState::Pending,
            HeldReason::VerifyFailed,
        );
    }

    match device.retire_old(request.device_id).await {
        CallOutcome::Ok => RotationOutcome::Completed {
            device_id: request.device_id.to_owned(),
            secret_version: version,
            state: RotationState::Retired,
        },
        CallOutcome::Failed => held(
            request,
            Some(version),
            RotationState::Verified,
            HeldReason::RetireFailed,
        ),
        CallOutcome::Unknown => held(
            request,
            Some(version),
            RotationState::Verified,
            HeldReason::RetireUnknown,
        ),
    }
}

#[cfg(test)]
#[expect(
    clippy::unused_async_trait_impl,
    reason = "Fakes satisfy the production async interfaces without blocking"
)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    type Order = std::sync::Arc<Mutex<Vec<&'static str>>>;

    fn order() -> Order {
        std::sync::Arc::new(Mutex::new(Vec::new()))
    }

    #[derive(Debug)]
    struct FakeDevice {
        order: Order,
        add: CallOutcome,
        prove: CallOutcome,
        retire: CallOutcome,
    }

    impl FakeDevice {
        fn new(order: Order, add: CallOutcome, prove: CallOutcome) -> Self {
            Self {
                order,
                add,
                prove,
                retire: CallOutcome::Ok,
            }
        }
    }

    impl CredentialDevice for FakeDevice {
        async fn add_credential(&self, _device_id: &str, _secret: &[u8]) -> CallOutcome {
            self.order.lock().unwrap().push("add");
            self.add
        }

        async fn prove_fresh_login(&self, _device_id: &str, _secret: &[u8]) -> CallOutcome {
            self.order.lock().unwrap().push("prove");
            self.prove
        }

        async fn retire_old(&self, _device_id: &str) -> CallOutcome {
            self.order.lock().unwrap().push("retire");
            self.retire
        }
    }

    #[derive(Debug)]
    struct FakeStore {
        order: Order,
        staged_version: Mutex<Option<i64>>,
        verified_version: Mutex<Option<i64>>,
        write_calls: Mutex<usize>,
    }

    impl FakeStore {
        fn new(order: Order) -> Self {
            Self {
                order,
                staged_version: Mutex::new(None),
                verified_version: Mutex::new(None),
                write_calls: Mutex::new(0),
            }
        }
    }

    impl SecretVersionStore for FakeStore {
        async fn stage_secret_version(
            &self,
            _secret_id: &str,
            _value: &[u8],
        ) -> Result<i64, SecretVersionError> {
            self.order.lock().unwrap().push("stage");
            *self.write_calls.lock().unwrap() += 1;
            *self.staged_version.lock().unwrap() = Some(1);
            Ok(1)
        }

        async fn verify_secret_version(
            &self,
            _secret_id: &str,
            version: i64,
        ) -> Result<(), SecretVersionError> {
            self.order.lock().unwrap().push("verify");
            *self.write_calls.lock().unwrap() += 1;
            if *self.staged_version.lock().unwrap() != Some(version) {
                return Err(SecretVersionError::Unavailable);
            }
            *self.verified_version.lock().unwrap() = Some(version);
            Ok(())
        }
    }

    fn request(dry_run: bool) -> RotationRequest<'static> {
        RotationRequest {
            device_id: "device-a",
            secret_id: "device-a-credential",
            new_secret: b"fake-new-secret-for-test",
            dry_run,
        }
    }

    #[tokio::test]
    async fn normal_path_retires_old_only_after_proof() {
        let shared = order();
        let device = FakeDevice::new(shared.clone(), CallOutcome::Ok, CallOutcome::Ok);
        let store = FakeStore::new(shared.clone());

        let outcome = rotate_credential(&device, &store, &request(false)).await;

        match outcome {
            RotationOutcome::Completed {
                secret_version,
                state,
                ..
            } => {
                assert_eq!(secret_version, 1);
                assert_eq!(state, RotationState::Retired);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert_eq!(
            *shared.lock().unwrap(),
            vec!["stage", "add", "prove", "verify", "retire"]
        );
        assert_eq!(*store.verified_version.lock().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn failed_proof_keeps_old_and_does_not_retire() {
        let shared = order();
        let device = FakeDevice::new(shared.clone(), CallOutcome::Ok, CallOutcome::Failed);
        let store = FakeStore::new(shared.clone());

        let outcome = rotate_credential(&device, &store, &request(false)).await;

        match outcome {
            RotationOutcome::Held { state, reason, .. } => {
                assert_eq!(state, RotationState::Pending);
                assert_eq!(reason, HeldReason::FreshLoginFailed);
            }
            other => panic!("expected Held, got {other:?}"),
        }
        assert_eq!(*shared.lock().unwrap(), vec!["stage", "add", "prove"]);
        assert_eq!(*store.verified_version.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn unknown_add_then_proof_ok_proceeds_without_replaying_add() {
        let shared = order();
        let device = FakeDevice::new(shared.clone(), CallOutcome::Unknown, CallOutcome::Ok);
        let store = FakeStore::new(shared.clone());

        let outcome = rotate_credential(&device, &store, &request(false)).await;

        assert!(matches!(outcome, RotationOutcome::Completed { .. }));
        assert_eq!(
            *shared.lock().unwrap(),
            vec!["stage", "add", "prove", "verify", "retire"]
        );
    }

    #[tokio::test]
    async fn unknown_add_then_unknown_proof_holds() {
        let shared = order();
        let device = FakeDevice::new(shared.clone(), CallOutcome::Unknown, CallOutcome::Unknown);
        let store = FakeStore::new(shared.clone());

        let outcome = rotate_credential(&device, &store, &request(false)).await;

        match outcome {
            RotationOutcome::Held { state, reason, .. } => {
                assert_eq!(state, RotationState::Pending);
                assert_eq!(reason, HeldReason::ProofUnknown);
            }
            other => panic!("expected Held, got {other:?}"),
        }
        assert_eq!(*shared.lock().unwrap(), vec!["stage", "add", "prove"]);
        assert_eq!(*store.verified_version.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn dry_run_makes_no_device_calls_and_no_secret_writes() {
        let shared = order();
        let device = FakeDevice::new(shared.clone(), CallOutcome::Ok, CallOutcome::Ok);
        let store = FakeStore::new(shared.clone());

        let outcome = rotate_credential(&device, &store, &request(true)).await;

        match outcome {
            RotationOutcome::DryRun {
                planned_steps: steps,
                ..
            } => {
                assert_eq!(steps, planned_steps());
            }
            other => panic!("expected DryRun, got {other:?}"),
        }
        assert!(shared.lock().unwrap().is_empty());
        assert_eq!(*store.write_calls.lock().unwrap(), 0);
        assert_eq!(*store.staged_version.lock().unwrap(), None);
    }
}
