//! Executor binding for credential rotation (B8h part 2).
//!
//! Writes (`add_credential`, `retire_old`) go through the B5c executor
//! under a dispatch permit. A permit or fence failure sends nothing and
//! returns `Failed`. A reply lost after a write returns `Unknown`: the
//! attempt is left outstanding for recovery and is never resent, and no
//! outcome is recorded as success. `prove_fresh_login` opens a new
//! session per call and never reuses a cached one. Secret bytes are
//! never logged, formatted, or stored on these types.

use std::future::Future;
use std::time::Duration;

use crate::queue::{AttemptOutcome, ClaimAudit, ClockReading, DispatchFence, Lease, Queue};
use crate::recovery::SecretStore;

use super::{CallOutcome, CredentialDevice};

/// One granted write permit, identified without any secret data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermitTicket {
    pub target_id: i64,
    pub attempt_id: i64,
}

/// Source of B5c dispatch permits. `Err` means permit or fence failure:
/// the caller must send nothing.
pub trait PermitGate: Send + Sync {
    async fn grant(&self, device_id: &str) -> Result<PermitTicket, ()>;
    async fn record(&self, ticket: PermitTicket, outcome: AttemptOutcome);
}

/// Real gate over the B5c executor (`Queue::grant_permit` /
/// `record_outcome`). The fence is rechecked inside `grant_permit`.
pub struct B5cPermitGate<'a, A: ClaimAudit> {
    queue: &'a Queue<A>,
    store: &'a SecretStore,
    lease: &'a Lease,
    fence: DispatchFence<'a>,
    clock: fn() -> ClockReading,
}

impl<'a, A: ClaimAudit> B5cPermitGate<'a, A> {
    pub fn new(
        queue: &'a Queue<A>,
        store: &'a SecretStore,
        lease: &'a Lease,
        fence: DispatchFence<'a>,
        clock: fn() -> ClockReading,
    ) -> Self {
        Self {
            queue,
            store,
            lease,
            fence,
            clock,
        }
    }
}

impl<A: ClaimAudit + Sync> PermitGate for B5cPermitGate<'_, A> {
    async fn grant(&self, device_id: &str) -> Result<PermitTicket, ()> {
        let target_id: i64 = device_id.parse().map_err(|_| ())?;
        let permit = self
            .queue
            .grant_permit(self.store, self.lease, target_id, &self.fence, self.clock)
            .await
            .map_err(|_| ())?;
        if permit.target_id() != target_id {
            self.queue
                .record_outcome(
                    self.lease,
                    (permit.target_id(), permit.attempt_id()),
                    AttemptOutcome::Failed,
                    self.clock,
                )
                .await
                .ok();
            return Err(());
        }
        Ok(PermitTicket {
            target_id: permit.target_id(),
            attempt_id: permit.attempt_id(),
        })
    }

    async fn record(&self, ticket: PermitTicket, outcome: AttemptOutcome) {
        if self
            .queue
            .record_outcome(
                self.lease,
                (ticket.target_id, ticket.attempt_id),
                outcome,
                self.clock,
            )
            .await
            .is_err()
        {
            tracing::warn!(
                event = "credential.permit_record_failed",
                target_id = ticket.target_id,
                attempt_id = ticket.attempt_id,
                "failed to record credential dispatch outcome"
            );
        }
    }
}

/// Reply from the Tachyon transport for one device call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportReply {
    Applied,
    Rejected,
    LostReply,
    Timeout,
}

/// Tachyon device surface. `prove_fresh_login` must open a new session
/// on every call; a cached session never counts as proof.
pub trait TachyonTransport: Send + Sync {
    async fn add_credential(&self, device_id: &str, secret: &[u8]) -> TransportReply;
    async fn prove_fresh_login(&self, device_id: &str, secret: &[u8]) -> TransportReply;
    async fn retire_old(&self, device_id: &str) -> TransportReply;
}

fn map_reply(reply: TransportReply) -> CallOutcome {
    match reply {
        TransportReply::Applied => CallOutcome::Ok,
        TransportReply::Rejected => CallOutcome::Failed,
        TransportReply::LostReply | TransportReply::Timeout => CallOutcome::Unknown,
    }
}

/// `CredentialDevice` on the B5c executor: permit-gated writes, one
/// send per call, fresh-session proof, no secret retention.
pub struct ExecutorCredentialDevice<G: PermitGate, T: TachyonTransport> {
    gate: G,
    transport: T,
    op_timeout: Duration,
}

impl<G: PermitGate, T: TachyonTransport> ExecutorCredentialDevice<G, T> {
    pub fn new(gate: G, transport: T) -> Self {
        Self {
            gate,
            transport,
            op_timeout: Duration::from_secs(30),
        }
    }

    pub fn with_timeout(mut self, op_timeout: Duration) -> Self {
        self.op_timeout = op_timeout;
        self
    }

    /// Grant a permit, send exactly once, and record only a known
    /// outcome. Permit failure sends nothing; a lost reply after the
    /// send is `Unknown` with the attempt left outstanding, never resent.
    async fn guarded_write<F, Fut>(&self, device_id: &str, call: F) -> CallOutcome
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = TransportReply>,
    {
        let Ok(ticket) = self.gate.grant(device_id).await else {
            tracing::warn!(
                event = "credential.permit_denied",
                device_id = %device_id,
                "credential write permit or fence denied; nothing sent"
            );
            return CallOutcome::Failed;
        };
        let reply = tokio::time::timeout(self.op_timeout, call())
            .await
            .unwrap_or(TransportReply::Timeout);
        match reply {
            TransportReply::Applied => {
                self.gate.record(ticket, AttemptOutcome::Succeeded).await;
                CallOutcome::Ok
            }
            TransportReply::Rejected => {
                self.gate.record(ticket, AttemptOutcome::Failed).await;
                CallOutcome::Failed
            }
            TransportReply::LostReply | TransportReply::Timeout => CallOutcome::Unknown,
        }
    }
}

impl<G: PermitGate, T: TachyonTransport> CredentialDevice for ExecutorCredentialDevice<G, T> {
    async fn add_credential(&self, device_id: &str, secret: &[u8]) -> CallOutcome {
        self.guarded_write(device_id, || {
            self.transport.add_credential(device_id, secret)
        })
        .await
    }

    async fn prove_fresh_login(&self, device_id: &str, secret: &[u8]) -> CallOutcome {
        // No permit and no cached session: the transport opens a new
        // session for this call. Rejection is Failed; a timeout or a
        // lost reply proves nothing and is Unknown.
        let reply = tokio::time::timeout(
            self.op_timeout,
            self.transport.prove_fresh_login(device_id, secret),
        )
        .await
        .unwrap_or(TransportReply::Timeout);
        map_reply(reply)
    }

    async fn retire_old(&self, device_id: &str) -> CallOutcome {
        self.guarded_write(device_id, || self.transport.retire_old(device_id))
            .await
    }
}

#[cfg(test)]
#[expect(
    clippy::unused_async_trait_impl,
    reason = "Fakes satisfy the production async traits in tests"
)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const SECRET: &[u8] = b"fixture-secret";

    struct FakeGate {
        grant_ok: bool,
        grants: AtomicUsize,
        records: Mutex<Vec<&'static str>>,
    }

    impl FakeGate {
        fn new(grant_ok: bool) -> Self {
            Self {
                grant_ok,
                grants: AtomicUsize::new(0),
                records: Mutex::new(Vec::new()),
            }
        }
    }

    impl PermitGate for FakeGate {
        async fn grant(&self, _device_id: &str) -> Result<PermitTicket, ()> {
            self.grants.fetch_add(1, Ordering::SeqCst);
            if self.grant_ok {
                Ok(PermitTicket {
                    target_id: 7,
                    attempt_id: 42,
                })
            } else {
                Err(())
            }
        }

        async fn record(&self, _ticket: PermitTicket, outcome: AttemptOutcome) {
            let label = match outcome {
                AttemptOutcome::Succeeded => "succeeded",
                AttemptOutcome::Failed => "failed",
                AttemptOutcome::NoEffect => "no_effect",
            };
            self.records.lock().unwrap().push(label);
        }
    }

    struct FakeTransport {
        add_reply: TransportReply,
        retire_reply: TransportReply,
        adds: AtomicUsize,
        retires: AtomicUsize,
        sessions: AtomicUsize,
        session_ids: Mutex<Vec<usize>>,
    }

    impl FakeTransport {
        fn new(add_reply: TransportReply) -> Self {
            Self {
                add_reply,
                retire_reply: TransportReply::Applied,
                adds: AtomicUsize::new(0),
                retires: AtomicUsize::new(0),
                sessions: AtomicUsize::new(0),
                session_ids: Mutex::new(Vec::new()),
            }
        }
    }

    impl TachyonTransport for FakeTransport {
        async fn add_credential(&self, _device_id: &str, _secret: &[u8]) -> TransportReply {
            self.adds.fetch_add(1, Ordering::SeqCst);
            self.add_reply
        }

        async fn prove_fresh_login(&self, _device_id: &str, _secret: &[u8]) -> TransportReply {
            let id = self.sessions.fetch_add(1, Ordering::SeqCst) + 1;
            self.session_ids.lock().unwrap().push(id);
            TransportReply::Applied
        }

        async fn retire_old(&self, _device_id: &str) -> TransportReply {
            self.retires.fetch_add(1, Ordering::SeqCst);
            self.retire_reply
        }
    }

    #[tokio::test]
    async fn permit_ok_sends_one_add_and_records_success() {
        let device = ExecutorCredentialDevice::new(
            FakeGate::new(true),
            FakeTransport::new(TransportReply::Applied),
        );
        assert_eq!(
            device.add_credential("device-1", SECRET).await,
            CallOutcome::Ok
        );
        assert_eq!(device.transport.adds.load(Ordering::SeqCst), 1);
        assert_eq!(
            device.gate.records.lock().unwrap().as_slice(),
            ["succeeded"]
        );
    }

    #[tokio::test]
    async fn fence_failure_sends_zero_writes() {
        let device = ExecutorCredentialDevice::new(
            FakeGate::new(false),
            FakeTransport::new(TransportReply::Applied),
        );
        assert_eq!(
            device.add_credential("device-1", SECRET).await,
            CallOutcome::Failed
        );
        assert_eq!(device.retire_old("device-1").await, CallOutcome::Failed);
        assert_eq!(device.transport.adds.load(Ordering::SeqCst), 0);
        assert_eq!(device.transport.retires.load(Ordering::SeqCst), 0);
        assert!(device.gate.records.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn lost_reply_is_unknown_with_no_resend_and_no_record() {
        let device = ExecutorCredentialDevice::new(
            FakeGate::new(true),
            FakeTransport::new(TransportReply::LostReply),
        );
        assert_eq!(
            device.add_credential("device-1", SECRET).await,
            CallOutcome::Unknown
        );
        assert_eq!(device.transport.adds.load(Ordering::SeqCst), 1);
        assert!(device.gate.records.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn proof_uses_a_fresh_session_each_call() {
        let device = ExecutorCredentialDevice::new(
            FakeGate::new(true),
            FakeTransport::new(TransportReply::Applied),
        );
        assert_eq!(
            device.prove_fresh_login("device-1", SECRET).await,
            CallOutcome::Ok
        );
        assert_eq!(
            device.prove_fresh_login("device-1", SECRET).await,
            CallOutcome::Ok
        );
        let ids = device.transport.session_ids.lock().unwrap();
        assert_eq!(ids.as_slice(), [1, 2]);
        assert_eq!(device.gate.grants.load(Ordering::SeqCst), 0);
    }
}
