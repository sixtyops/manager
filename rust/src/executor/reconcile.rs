use super::{
    AttemptOutcome, ClaimAudit, ClockReading, DispatchFence, DispatchPermit, Lease, Queue,
    QueueError,
};

use crate::recovery::SecretStore;

impl<A: ClaimAudit> Queue<A> {
    /// Persist a permit before calling the private write adapter.
    /// The committed attempt reserves the target's AP until reconciliation records an outcome.
    /// Follow an acknowledgement with reconciliation.
    ///
    /// Returns true if the adapter received an acknowledgement within the lease
    /// deadline. A timeout, lost reply, or task abort leaves durable recovery work.
    ///
    /// # Errors
    ///
    /// Returns the permit error without calling the adapter.
    pub async fn dispatch_config(
        &self,
        config_store: &SecretStore,
        lease: &Lease,
        target: i64,
        fence: &DispatchFence<'_>,
        clock: impl Fn() -> ClockReading,
        write: impl AsyncFnOnce(DispatchPermit) -> bool,
    ) -> Result<bool, QueueError> {
        let permit = self
            .grant_permit(config_store, lease, target, fence, &clock)
            .await?;
        let budget = lease.remaining_budget(clock().monotonic);
        if budget.is_zero() {
            return Ok(false);
        }
        Ok(tokio::time::timeout(budget, write(permit))
            .await
            .unwrap_or(false))
    }

    /// Read the outstanding attempt before resolving it. The adapter receives
    /// the target ID and attempt ID. It must verify the target and compare fresh
    /// state with the approved intent. A baseline match alone is unknown.
    ///
    /// Return no outcome when readback fails or the evidence is unknown. The
    /// executor returns false in either case or when the lease budget expires.
    /// A no-effect result releases the lease. A retry needs a new scheduled
    /// claim, fresh checks and a separate permit.
    ///
    /// # Errors
    ///
    /// Rejects a missing attempt or stale lease. Storage errors leave recovery
    /// to the next worker. After a commit error, read the durable status.
    pub async fn reconcile_config(
        &self,
        lease: &Lease,
        clock: impl Fn() -> ClockReading,
        readback: impl AsyncFnOnce(i64, i64) -> Option<AttemptOutcome>,
    ) -> Result<bool, QueueError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let (target, attempt) = Self::pending_attempt(&mut tx, lease).await?;
        let now = clock().monotonic;
        if !self.fence_is_live(&mut tx, lease, now).await? {
            return Err(QueueError::TransitionRejected);
        }
        tx.rollback().await?;

        let budget = lease.remaining_budget(clock().monotonic);
        if budget.is_zero() {
            return Ok(false);
        }
        let Ok(Some(outcome)) = tokio::time::timeout(budget, readback(target, attempt)).await
        else {
            return Ok(false);
        };
        self.record_outcome(lease, (target, attempt), outcome, clock)
            .await?;
        Ok(true)
    }
}
