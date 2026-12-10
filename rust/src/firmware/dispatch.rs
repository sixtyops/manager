//! Part 4a: a real `StageDispatch` on the B5c executor.
//!
//! The upload is sent only after the executor grants a `DispatchPermit`
//! for the firmware attempt's target. Granting runs the executor's own
//! lease, restore-fence and AP-reservation checks in one transaction, so a
//! failed fence check returns an error before any bytes are sent. The
//! permit's audit attempt is the handle recorded in the outcome, which
//! ties intent and audit to the permit. A lost reply records no outcome:
//! `read_staging` decides, through the executor, whether it landed.

use std::{future::Future, path::Path};

use super::{
    attempt::{Attempt, State},
    stage::{DispatchReply, StageDispatch, StageError, StagingState},
};
use crate::{
    queue::{AttemptOutcome, ClaimAudit, ClockReading, DispatchFence, Lease, Queue, QueueError},
    recovery::SecretStore,
};

/// The permit binding handed back across the executor port. The real
/// `DispatchPermit` stays inside the queue-backed executor; only its job,
/// target and audit attempt IDs cross this boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StagePermit {
    pub(super) job: i64,
    pub(super) target: i64,
    pub(super) attempt: i64,
}

/// The executor port a stage step may use. Implementations must grant the
/// permit (with its fence and reservation checks) before sending, and must
/// send only through the executor, never directly to a device.
pub(super) trait StageExecutor {
    /// Grant a permit for the attempt's target under the given fence.
    fn grant<'a>(
        &'a self,
        attempt: &'a Attempt,
        fence: &'a DispatchFence<'a>,
    ) -> impl Future<Output = Result<StagePermit, QueueError>> + Send + 'a;
    /// Send the staged upload under a granted permit.
    fn send<'a>(
        &'a self,
        permit: &'a StagePermit,
        attempt: &'a Attempt,
        artifact: &'a Path,
    ) -> impl Future<Output = Result<DispatchReply, QueueError>> + Send + 'a;
    /// Read staging state back through the executor.
    fn read_staging<'a>(
        &'a self,
        attempt: &'a Attempt,
    ) -> impl Future<Output = Result<StagingState, QueueError>> + Send + 'a;
    /// Record the known outcome of the permitted attempt.
    fn record<'a>(
        &'a self,
        permit: &'a StagePermit,
        outcome: AttemptOutcome,
    ) -> impl Future<Output = Result<(), QueueError>> + Send + 'a;
}

/// The executor-internal Tachyon device step. It is only ever invoked by
/// the queue-backed executor after a permit has been granted, so no device
/// call can happen outside the executor's checks.
pub(super) trait StageDevice {
    fn send_stage(
        &self,
        permit: &StagePermit,
        attempt: &Attempt,
        artifact: &Path,
    ) -> impl Future<Output = Result<DispatchReply, StageError>> + Send;
    fn read_staged(
        &self,
        attempt: &Attempt,
    ) -> impl Future<Output = Result<StagingState, StageError>> + Send;
}

/// B5c executor backed by the real queue: permits and outcomes go through
/// `Queue::grant_permit` and `Queue::record_outcome`, keeping the lease,
/// restore fence and AP reservation checks the executor already has.
pub(super) struct QueueStageExecutor<'a, A, D> {
    queue: &'a Queue<A>,
    store: &'a SecretStore,
    lease: &'a Lease,
    device: D,
    clock: fn() -> ClockReading,
}

impl<'a, A, D> QueueStageExecutor<'a, A, D> {
    pub(super) fn new(
        queue: &'a Queue<A>,
        store: &'a SecretStore,
        lease: &'a Lease,
        device: D,
        clock: fn() -> ClockReading,
    ) -> Self {
        Self {
            queue,
            store,
            lease,
            device,
            clock,
        }
    }
}

impl<A: ClaimAudit + Sync, D: StageDevice + Sync> StageExecutor for QueueStageExecutor<'_, A, D> {
    async fn grant(
        &self,
        attempt: &Attempt,
        fence: &DispatchFence<'_>,
    ) -> Result<StagePermit, QueueError> {
        let permit = self
            .queue
            .grant_permit(self.store, self.lease, attempt.device_id, fence, self.clock)
            .await?;
        Ok(StagePermit {
            job: permit.job_id(),
            target: permit.target_id(),
            attempt: permit.attempt_id(),
        })
    }

    async fn send(
        &self,
        permit: &StagePermit,
        attempt: &Attempt,
        artifact: &Path,
    ) -> Result<DispatchReply, QueueError> {
        self.device
            .send_stage(permit, attempt, artifact)
            .await
            .map_err(|_| QueueError::TransitionRejected)
    }

    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, QueueError> {
        self.device
            .read_staged(attempt)
            .await
            .map_err(|_| QueueError::TransitionRejected)
    }

    async fn record(
        &self,
        permit: &StagePermit,
        outcome: AttemptOutcome,
    ) -> Result<(), QueueError> {
        self.queue
            .record_outcome(
                self.lease,
                (permit.target, permit.attempt),
                outcome,
                self.clock,
            )
            .await
    }
}

/// `StageDispatch` on an executor port, bound to one approved intent: the
/// AP reservation, intent digest and restore epoch observed before
/// dispatch. The fence is rechecked inside the permit grant.
pub(super) struct ExecutorStageDispatch<E> {
    executor: E,
    ap_id: i64,
    intent_digest: Vec<u8>,
    restore_epoch: i64,
}

impl<E> ExecutorStageDispatch<E> {
    pub(super) fn new(executor: E, ap_id: i64, intent_digest: Vec<u8>, restore_epoch: i64) -> Self {
        Self {
            executor,
            ap_id,
            intent_digest,
            restore_epoch,
        }
    }
}

impl<E: StageExecutor> StageDispatch for ExecutorStageDispatch<E> {
    async fn dispatch_stage(
        &self,
        attempt: &Attempt,
        artifact: &Path,
    ) -> Result<DispatchReply, StageError> {
        // Intent first: only an attempt already in `Staging` was handed to
        // dispatch after its durable transition committed.
        if attempt.state != State::Staging {
            return Err(StageError::Dispatch);
        }
        let fence = DispatchFence {
            ap_id: self.ap_id,
            intent_digest: &self.intent_digest,
            restore_epoch: self.restore_epoch,
        };
        // A failed permit or fence check sends zero bytes.
        let permit = self
            .executor
            .grant(attempt, &fence)
            .await
            .map_err(|_| StageError::Dispatch)?;
        if permit.target != attempt.device_id {
            let _ = self
                .executor
                .record(&permit, AttemptOutcome::NoEffect)
                .await;
            return Err(StageError::Dispatch);
        }
        match self.executor.send(&permit, attempt, artifact).await {
            Ok(DispatchReply::Accepted) => {
                self.executor
                    .record(&permit, AttemptOutcome::Succeeded)
                    .await
                    .map_err(|_| StageError::Dispatch)?;
                Ok(DispatchReply::Accepted)
            }
            // The write may have landed. Record nothing; the staging
            // read-back in `read_staging` decides what happened.
            Ok(DispatchReply::LostReply) => Ok(DispatchReply::LostReply),
            Err(_) => {
                let _ = self.executor.record(&permit, AttemptOutcome::Failed).await;
                Err(StageError::Dispatch)
            }
        }
    }

    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, StageError> {
        // Any read error is unreadable, never a claim of `NotStaged`.
        Ok(match self.executor.read_staging(attempt).await {
            Ok(state) => state,
            Err(_) => StagingState::Unreadable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeExecutor {
        grant_ok: bool,
        wrong_target: bool,
        reply: DispatchReply,
        send_err: bool,
        read_result: Result<StagingState, QueueError>,
        sends: Mutex<usize>,
        records: Mutex<Vec<&'static str>>,
    }

    impl FakeExecutor {
        fn new(reply: DispatchReply, read_result: Result<StagingState, QueueError>) -> Self {
            Self {
                grant_ok: true,
                wrong_target: false,
                reply,
                send_err: false,
                read_result,
                sends: Mutex::new(0),
                records: Mutex::new(Vec::new()),
            }
        }
        fn sends(&self) -> usize {
            *self
                .sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
        fn records(&self) -> Vec<&'static str> {
            self.records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl StageExecutor for FakeExecutor {
        async fn grant(
            &self,
            attempt: &Attempt,
            _fence: &DispatchFence<'_>,
        ) -> Result<StagePermit, QueueError> {
            tokio::task::yield_now().await;
            if !self.grant_ok {
                return Err(QueueError::TransitionRejected);
            }
            Ok(StagePermit {
                job: 3,
                target: if self.wrong_target {
                    attempt.device_id + 1
                } else {
                    attempt.device_id
                },
                attempt: 11,
            })
        }
        async fn send(
            &self,
            _permit: &StagePermit,
            _attempt: &Attempt,
            _artifact: &Path,
        ) -> Result<DispatchReply, QueueError> {
            tokio::task::yield_now().await;
            *self
                .sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            if self.send_err {
                return Err(QueueError::TransitionRejected);
            }
            Ok(self.reply.clone())
        }
        async fn read_staging(&self, _attempt: &Attempt) -> Result<StagingState, QueueError> {
            tokio::task::yield_now().await;
            match &self.read_result {
                Ok(state) => Ok(state.clone()),
                Err(_) => Err(QueueError::TransitionRejected),
            }
        }
        async fn record(
            &self,
            _permit: &StagePermit,
            outcome: AttemptOutcome,
        ) -> Result<(), QueueError> {
            tokio::task::yield_now().await;
            self.records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(match outcome {
                    AttemptOutcome::Succeeded => "succeeded",
                    AttemptOutcome::Failed => "failed",
                    AttemptOutcome::NoEffect => "no_effect",
                });
            Ok(())
        }
    }

    fn attempt() -> Attempt {
        Attempt {
            id: 5,
            device_id: 7,
            artifact_sha256: "digest".into(),
            model: "TNA-301".into(),
            starting_version: "1".into(),
            target_version: "2".into(),
            state: State::Staging,
        }
    }

    fn dispatch(executor: FakeExecutor) -> ExecutorStageDispatch<FakeExecutor> {
        ExecutorStageDispatch::new(executor, 9, vec![1, 2, 3], 4)
    }

    #[tokio::test]
    async fn permit_ok_sends_once_and_records_success() {
        let d = dispatch(FakeExecutor::new(
            DispatchReply::Accepted,
            Ok(StagingState::Staged),
        ));
        let reply = d
            .dispatch_stage(&attempt(), Path::new("image.bin"))
            .await
            .expect("accepted");
        assert_eq!(reply, DispatchReply::Accepted);
        assert_eq!(d.executor.sends(), 1);
        assert_eq!(d.executor.records(), ["succeeded"]);
    }

    #[tokio::test]
    async fn fence_failure_sends_zero_bytes() {
        let mut fake = FakeExecutor::new(DispatchReply::Accepted, Ok(StagingState::Staged));
        fake.grant_ok = false;
        let d = dispatch(fake);
        let err = d.dispatch_stage(&attempt(), Path::new("image.bin")).await;
        assert!(matches!(err, Err(StageError::Dispatch)));
        assert_eq!(d.executor.sends(), 0);
        assert_eq!(d.executor.records(), Vec::<&str>::new());
    }

    #[tokio::test]
    async fn permit_for_wrong_target_sends_zero_bytes() {
        let mut fake = FakeExecutor::new(DispatchReply::Accepted, Ok(StagingState::Staged));
        fake.wrong_target = true;
        let d = dispatch(fake);
        let err = d.dispatch_stage(&attempt(), Path::new("image.bin")).await;
        assert!(matches!(err, Err(StageError::Dispatch)));
        assert_eq!(d.executor.sends(), 0);
        assert_eq!(d.executor.records(), ["no_effect"]);
    }

    #[tokio::test]
    async fn lost_reply_records_nothing_and_read_staging_decides() {
        let d = dispatch(FakeExecutor::new(
            DispatchReply::LostReply,
            Ok(StagingState::Staged),
        ));
        let reply = d
            .dispatch_stage(&attempt(), Path::new("image.bin"))
            .await
            .expect("lost reply");
        assert_eq!(reply, DispatchReply::LostReply);
        assert_eq!(d.executor.sends(), 1);
        assert_eq!(d.executor.records(), Vec::<&str>::new());
        assert_eq!(
            d.read_staging(&attempt()).await.expect("read"),
            StagingState::Staged
        );
    }

    #[tokio::test]
    async fn read_error_is_unreadable_never_not_staged() {
        let d = dispatch(FakeExecutor::new(
            DispatchReply::LostReply,
            Err(QueueError::TransitionRejected),
        ));
        assert_eq!(
            d.read_staging(&attempt()).await.expect("read"),
            StagingState::Unreadable
        );
    }
}
