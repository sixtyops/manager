//! Parts 4a/4b: real `StageDispatch`/`ActivateDispatch` on the B5c executor.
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
    activate::{ActivateDispatch, ActivateError, RunningVersion},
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

/// Part 4b: permit binding for activation/reboot, mirroring [`StagePermit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ActivatePermit {
    pub(super) job: i64,
    pub(super) target: i64,
    pub(super) attempt: i64,
}

/// The executor port an activate step may use: grant (with checks) before
/// sending, send only through the executor, record known outcomes only.
pub(super) trait ActivateExecutor {
    fn grant<'a>(
        &'a self,
        attempt: &'a Attempt,
        fence: &'a DispatchFence<'a>,
    ) -> impl Future<Output = Result<ActivatePermit, QueueError>> + Send + 'a;
    fn send_activation<'a>(
        &'a self,
        permit: &'a ActivatePermit,
        attempt: &'a Attempt,
    ) -> impl Future<Output = Result<DispatchReply, QueueError>> + Send + 'a;
    fn send_reboot<'a>(
        &'a self,
        permit: &'a ActivatePermit,
        attempt: &'a Attempt,
    ) -> impl Future<Output = Result<DispatchReply, QueueError>> + Send + 'a;
    fn read_staging<'a>(
        &'a self,
        attempt: &'a Attempt,
    ) -> impl Future<Output = Result<StagingState, QueueError>> + Send + 'a;
    fn wait_reconnect<'a>(
        &'a self,
        attempt: &'a Attempt,
    ) -> impl Future<Output = Result<(), QueueError>> + Send + 'a;
    fn read_running_version<'a>(
        &'a self,
        attempt: &'a Attempt,
    ) -> impl Future<Output = Result<RunningVersion, QueueError>> + Send + 'a;
    fn record<'a>(
        &'a self,
        permit: &'a ActivatePermit,
        outcome: AttemptOutcome,
    ) -> impl Future<Output = Result<(), QueueError>> + Send + 'a;
}

/// Executor-internal Tachyon activation step, only invoked after a grant.
pub(super) trait ActivateDevice {
    fn send_activation(
        &self,
        permit: &ActivatePermit,
        attempt: &Attempt,
    ) -> impl Future<Output = Result<DispatchReply, ActivateError>> + Send;
    fn send_reboot(
        &self,
        permit: &ActivatePermit,
        attempt: &Attempt,
    ) -> impl Future<Output = Result<DispatchReply, ActivateError>> + Send;
    fn read_staged(
        &self,
        attempt: &Attempt,
    ) -> impl Future<Output = Result<StagingState, ActivateError>> + Send;
    fn wait_reconnected(
        &self,
        attempt: &Attempt,
    ) -> impl Future<Output = Result<(), ActivateError>> + Send;
    fn read_running(
        &self,
        attempt: &Attempt,
    ) -> impl Future<Output = Result<RunningVersion, ActivateError>> + Send;
}

/// B5c executor backed by the real queue for activation, as in 4a.
pub(super) struct QueueActivateExecutor<'a, A, D> {
    queue: &'a Queue<A>,
    store: &'a SecretStore,
    lease: &'a Lease,
    device: D,
    clock: fn() -> ClockReading,
}

impl<'a, A, D> QueueActivateExecutor<'a, A, D> {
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

impl<A: ClaimAudit + Sync, D: ActivateDevice + Sync> ActivateExecutor
    for QueueActivateExecutor<'_, A, D>
{
    async fn grant(
        &self,
        attempt: &Attempt,
        fence: &DispatchFence<'_>,
    ) -> Result<ActivatePermit, QueueError> {
        let permit = self
            .queue
            .grant_permit(self.store, self.lease, attempt.device_id, fence, self.clock)
            .await?;
        Ok(ActivatePermit {
            job: permit.job_id(),
            target: permit.target_id(),
            attempt: permit.attempt_id(),
        })
    }
    async fn send_activation(
        &self,
        permit: &ActivatePermit,
        attempt: &Attempt,
    ) -> Result<DispatchReply, QueueError> {
        self.device
            .send_activation(permit, attempt)
            .await
            .map_err(|_| QueueError::TransitionRejected)
    }
    async fn send_reboot(
        &self,
        permit: &ActivatePermit,
        attempt: &Attempt,
    ) -> Result<DispatchReply, QueueError> {
        self.device
            .send_reboot(permit, attempt)
            .await
            .map_err(|_| QueueError::TransitionRejected)
    }
    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, QueueError> {
        self.device
            .read_staged(attempt)
            .await
            .map_err(|_| QueueError::TransitionRejected)
    }
    async fn wait_reconnect(&self, attempt: &Attempt) -> Result<(), QueueError> {
        self.device
            .wait_reconnected(attempt)
            .await
            .map_err(|_| QueueError::TransitionRejected)
    }
    async fn read_running_version(&self, attempt: &Attempt) -> Result<RunningVersion, QueueError> {
        self.device
            .read_running(attempt)
            .await
            .map_err(|_| QueueError::TransitionRejected)
    }
    async fn record(
        &self,
        permit: &ActivatePermit,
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

/// `ActivateDispatch` on an executor port, bound to one approved intent.
/// A failed permit/fence check sends nothing. A lost reply records no
/// outcome and is never resent here; the engine's read-back decides.
pub(super) struct ExecutorActivateDispatch<E> {
    executor: E,
    ap_id: i64,
    intent_digest: Vec<u8>,
    restore_epoch: i64,
}

impl<E> ExecutorActivateDispatch<E> {
    pub(super) fn new(executor: E, ap_id: i64, intent_digest: Vec<u8>, restore_epoch: i64) -> Self {
        Self {
            executor,
            ap_id,
            intent_digest,
            restore_epoch,
        }
    }
}

impl<E: ActivateExecutor> ExecutorActivateDispatch<E> {
    async fn permit_for(&self, attempt: &Attempt) -> Result<ActivatePermit, ActivateError> {
        let fence = DispatchFence {
            ap_id: self.ap_id,
            intent_digest: &self.intent_digest,
            restore_epoch: self.restore_epoch,
        };
        let permit = self
            .executor
            .grant(attempt, &fence)
            .await
            .map_err(|_| ActivateError::Dispatch)?;
        if permit.target != attempt.device_id {
            let _ = self
                .executor
                .record(&permit, AttemptOutcome::NoEffect)
                .await;
            return Err(ActivateError::Dispatch);
        }
        Ok(permit)
    }

    async fn finish(
        &self,
        permit: &ActivatePermit,
        sent: Result<DispatchReply, QueueError>,
    ) -> Result<DispatchReply, ActivateError> {
        match sent {
            Ok(DispatchReply::Accepted) => {
                self.executor
                    .record(permit, AttemptOutcome::Succeeded)
                    .await
                    .map_err(|_| ActivateError::Dispatch)?;
                Ok(DispatchReply::Accepted)
            }
            Ok(DispatchReply::LostReply) => Ok(DispatchReply::LostReply),
            Err(_) => {
                let _ = self.executor.record(permit, AttemptOutcome::Failed).await;
                Err(ActivateError::Dispatch)
            }
        }
    }
}

impl<E: ActivateExecutor> ActivateDispatch for ExecutorActivateDispatch<E> {
    async fn dispatch_activation(&self, attempt: &Attempt) -> Result<DispatchReply, ActivateError> {
        if attempt.state != State::Activating {
            return Err(ActivateError::Dispatch);
        }
        let permit = self.permit_for(attempt).await?;
        let sent = self.executor.send_activation(&permit, attempt).await;
        self.finish(&permit, sent).await
    }

    async fn dispatch_reboot(&self, attempt: &Attempt) -> Result<DispatchReply, ActivateError> {
        if attempt.state != State::Rebooting {
            return Err(ActivateError::Dispatch);
        }
        let permit = self.permit_for(attempt).await?;
        let sent = self.executor.send_reboot(&permit, attempt).await;
        self.finish(&permit, sent).await
    }

    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, ActivateError> {
        Ok(match self.executor.read_staging(attempt).await {
            Ok(state) => state,
            Err(_) => StagingState::Unreadable,
        })
    }

    async fn wait_reconnect(&self, attempt: &Attempt) -> Result<(), ActivateError> {
        self.executor
            .wait_reconnect(attempt)
            .await
            .map_err(|_| ActivateError::Dispatch)
    }

    async fn read_running_version_fresh(
        &self,
        attempt: &Attempt,
    ) -> Result<RunningVersion, ActivateError> {
        // A failed fresh read is Unreadable, never a stale cached value.
        Ok(match self.executor.read_running_version(attempt).await {
            Ok(version) => version,
            Err(_) => RunningVersion::Unreadable,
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

    struct FakeActivateExecutor {
        grant: GrantResult,
        target: TargetResult,
        reply: DispatchReply,
        send: SendResult,
        read_result: Result<StagingState, QueueError>,
        running: Result<RunningVersion, QueueError>,
        reconnect: ReconnectResult,
        activations: Mutex<usize>,
        reboots: Mutex<usize>,
        records: Mutex<Vec<&'static str>>,
    }

    #[derive(Clone, Copy)]
    enum GrantResult {
        Granted,
        Rejected,
    }

    #[derive(Clone, Copy)]
    enum TargetResult {
        Requested,
        Different,
    }

    #[derive(Clone, Copy)]
    enum SendResult {
        Reply,
        Error,
    }

    #[derive(Clone, Copy)]
    enum ReconnectResult {
        Connected,
        Error,
    }

    impl FakeActivateExecutor {
        fn new(reply: DispatchReply) -> Self {
            Self {
                grant: GrantResult::Granted,
                target: TargetResult::Requested,
                reply,
                send: SendResult::Reply,
                read_result: Ok(StagingState::Staged),
                running: Ok(RunningVersion::Unreadable),
                reconnect: ReconnectResult::Connected,
                activations: Mutex::new(0),
                reboots: Mutex::new(0),
                records: Mutex::new(Vec::new()),
            }
        }
        fn count(lock: &Mutex<usize>) -> usize {
            *lock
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

    impl ActivateExecutor for FakeActivateExecutor {
        async fn grant(
            &self,
            attempt: &Attempt,
            _fence: &DispatchFence<'_>,
        ) -> Result<ActivatePermit, QueueError> {
            tokio::task::yield_now().await;
            if matches!(self.grant, GrantResult::Rejected) {
                return Err(QueueError::TransitionRejected);
            }
            Ok(ActivatePermit {
                job: 3,
                target: if matches!(self.target, TargetResult::Different) {
                    attempt.device_id + 1
                } else {
                    attempt.device_id
                },
                attempt: 11,
            })
        }
        async fn send_activation(
            &self,
            _permit: &ActivatePermit,
            _attempt: &Attempt,
        ) -> Result<DispatchReply, QueueError> {
            tokio::task::yield_now().await;
            *self
                .activations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            if matches!(self.send, SendResult::Error) {
                return Err(QueueError::TransitionRejected);
            }
            Ok(self.reply.clone())
        }
        async fn send_reboot(
            &self,
            _permit: &ActivatePermit,
            _attempt: &Attempt,
        ) -> Result<DispatchReply, QueueError> {
            tokio::task::yield_now().await;
            *self
                .reboots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            if matches!(self.send, SendResult::Error) {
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
        async fn wait_reconnect(&self, _attempt: &Attempt) -> Result<(), QueueError> {
            tokio::task::yield_now().await;
            if matches!(self.reconnect, ReconnectResult::Connected) {
                Ok(())
            } else {
                Err(QueueError::TransitionRejected)
            }
        }
        async fn read_running_version(
            &self,
            _attempt: &Attempt,
        ) -> Result<RunningVersion, QueueError> {
            tokio::task::yield_now().await;
            match &self.running {
                Ok(version) => Ok(version.clone()),
                Err(_) => Err(QueueError::TransitionRejected),
            }
        }
        async fn record(
            &self,
            _permit: &ActivatePermit,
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

    fn activate_attempt(state: State) -> Attempt {
        Attempt { state, ..attempt() }
    }

    fn activate_dispatch(
        executor: FakeActivateExecutor,
    ) -> ExecutorActivateDispatch<FakeActivateExecutor> {
        ExecutorActivateDispatch::new(executor, 9, vec![1, 2, 3], 4)
    }

    #[tokio::test]
    async fn activate_permit_ok_sends_once_and_records_success() {
        let d = activate_dispatch(FakeActivateExecutor::new(DispatchReply::Accepted));
        let reply = d
            .dispatch_activation(&activate_attempt(State::Activating))
            .await
            .expect("accepted");
        assert_eq!(reply, DispatchReply::Accepted);
        assert_eq!(FakeActivateExecutor::count(&d.executor.activations), 1);
        assert_eq!(d.executor.records(), ["succeeded"]);
        let reply = d
            .dispatch_reboot(&activate_attempt(State::Rebooting))
            .await
            .expect("accepted");
        assert_eq!(reply, DispatchReply::Accepted);
        assert_eq!(FakeActivateExecutor::count(&d.executor.reboots), 1);
    }

    #[tokio::test]
    async fn activate_fence_failure_sends_zero_bytes() {
        let mut fake = FakeActivateExecutor::new(DispatchReply::Accepted);
        fake.grant = GrantResult::Rejected;
        let d = activate_dispatch(fake);
        let err = d
            .dispatch_activation(&activate_attempt(State::Activating))
            .await;
        assert!(matches!(err, Err(ActivateError::Dispatch)));
        assert_eq!(FakeActivateExecutor::count(&d.executor.activations), 0);
        assert_eq!(d.executor.records(), Vec::<&str>::new());
    }

    #[tokio::test]
    async fn activate_wrong_state_and_wrong_target_send_zero() {
        let d = activate_dispatch(FakeActivateExecutor::new(DispatchReply::Accepted));
        assert!(matches!(
            d.dispatch_activation(&activate_attempt(State::Staged))
                .await,
            Err(ActivateError::Dispatch)
        ));
        assert_eq!(FakeActivateExecutor::count(&d.executor.activations), 0);
        let mut fake = FakeActivateExecutor::new(DispatchReply::Accepted);
        fake.target = TargetResult::Different;
        let d = activate_dispatch(fake);
        assert!(matches!(
            d.dispatch_activation(&activate_attempt(State::Activating))
                .await,
            Err(ActivateError::Dispatch)
        ));
        assert_eq!(FakeActivateExecutor::count(&d.executor.activations), 0);
        assert_eq!(d.executor.records(), ["no_effect"]);
    }

    #[tokio::test]
    async fn activate_lost_reply_is_unknown_with_zero_resends() {
        let d = activate_dispatch(FakeActivateExecutor::new(DispatchReply::LostReply));
        let reply = d
            .dispatch_activation(&activate_attempt(State::Activating))
            .await
            .expect("lost reply is unknown, not an error");
        assert_eq!(reply, DispatchReply::LostReply);
        assert_eq!(FakeActivateExecutor::count(&d.executor.activations), 1);
        assert_eq!(d.executor.records(), Vec::<&str>::new());
    }

    #[tokio::test]
    async fn activate_reads_degrade_to_unreadable_and_wait_errors() {
        let mut fake = FakeActivateExecutor::new(DispatchReply::Accepted);
        fake.read_result = Err(QueueError::TransitionRejected);
        fake.running = Err(QueueError::TransitionRejected);
        fake.reconnect = ReconnectResult::Error;
        let d = activate_dispatch(fake);
        let a = activate_attempt(State::Activating);
        assert_eq!(
            d.read_staging(&a).await.expect("read"),
            StagingState::Unreadable
        );
        assert_eq!(
            d.read_running_version_fresh(&a).await.expect("read"),
            RunningVersion::Unreadable
        );
        assert!(matches!(
            d.wait_reconnect(&a).await,
            Err(ActivateError::Dispatch)
        ));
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
