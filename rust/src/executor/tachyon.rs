//! Tachyon [`ConfigApplyDriver`]: full `/cgi.lua/config` read, field
//! update, dry run, send and full readback over the pinned session.

use std::future::Future;

use serde_json::Value;
use sqlx::{Sqlite, Transaction};

use crate::{
    read_contract::{Credential, ReadError, Target},
    recovery::SecretStore,
    tachyon::write::{SafeFields, prepare_config, read_ntp_document},
    tachyon_reader::write::PreparedNtp,
};

#[path = "release.rs"]
mod release;

use super::driver::{
    self, ConfigApplyDriver, Inventory, PreparedApply, proof_cipher, proof_digest, snapshot,
};
use super::{ClaimAudit, ClockReading, DispatchFence, DispatchPermit, Lease, Queue, QueueError};

pub(super) const TACHYON: Inventory = Inventory {
    vendor: "tachyon",
    address_allowed: crate::tachyon::ntp_port_allowed,
};

/// Approved Tachyon fields. An empty patch cannot prepare a write.
struct TachyonDriver<'a> {
    fields: &'a SafeFields,
}

const READ_ONLY: SafeFields = SafeFields {
    changes: Value::Null,
    snmp_community: None,
};

const READER: TachyonDriver<'static> = TachyonDriver { fields: &READ_ONLY };

impl ConfigApplyDriver for TachyonDriver<'_> {
    type Prepared = PreparedNtp;

    const INVENTORY: Inventory = TACHYON;

    fn approval_key(&self) -> [u8; 32] {
        super::approval::digest(&self.fields.changes)
    }

    fn read(
        &self,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
    ) -> impl Future<Output = Result<Value, ReadError>> + Send {
        read_ntp_document(target, credential, firmware)
    }

    async fn prepare(
        &self,
        target_id: i64,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
    ) -> Result<PreparedNtp, ReadError> {
        prepare_config(target_id, target, credential, firmware, self.fields).await
    }
}

impl PreparedApply for PreparedNtp {
    fn before(&self) -> &Value {
        &self.before
    }

    fn desired(&self) -> &Value {
        &self.desired
    }

    fn validate(&self) -> impl Future<Output = Result<(), ReadError>> + Send {
        PreparedNtp::validate(self)
    }

    fn send(self, permit: DispatchPermit) -> impl Future<Output = Result<(), ReadError>> + Send {
        PreparedNtp::send(self, permit)
    }
}

impl<A: ClaimAudit> Queue<A> {
    /// Apply the approved NTP server and verify the complete Tachyon document.
    /// A failed dry run or unconfirmed readback keeps the AP reserved for recovery.
    ///
    /// ```compile_fail,E0603
    /// use sixtyops_manager::tachyon::prepare_ntp;
    /// ```
    ///
    /// # Errors
    ///
    /// Returns a safe read, permit or storage error. An uncertain result must be
    /// reconciled through a fresh read, without a repeat write.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the lease, approved change and pinned device inputs explicit"
    )]
    pub async fn execute_tachyon_ntp(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        server: &str,
        clock: impl Fn() -> ClockReading,
    ) -> Result<bool, QueueError> {
        self.execute_tachyon_ntp_checked(
            store,
            lease,
            target_id,
            fence,
            target,
            credential,
            firmware,
            server,
            clock,
            |_, _| {},
            |_, _| true,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The bench adds a reservation and document check to normal dispatch"
    )]
    pub(crate) async fn execute_tachyon_ntp_checked(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        server: &str,
        clock: impl Fn() -> ClockReading,
        on_operation: impl Fn(&'static str, Option<ReadError>),
        check: impl Fn(&Value, &Value) -> bool,
    ) -> Result<bool, QueueError> {
        self.execute_tachyon_config_checked(
            store,
            lease,
            target_id,
            fence,
            target,
            credential,
            firmware,
            &SafeFields {
                changes: serde_json::json!({"ntp":server}),
                ..SafeFields::default()
            },
            clock,
            on_operation,
            check,
        )
        .await
    }

    /// Apply the approved patch through the shared permit and readback path.
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the lease, approved fields and pinned device inputs explicit"
    )]
    pub(crate) async fn execute_tachyon_config_checked(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        fields: &SafeFields,
        clock: impl Fn() -> ClockReading,
        on_operation: impl Fn(&'static str, Option<ReadError>),
        check: impl Fn(&Value, &Value) -> bool,
    ) -> Result<bool, QueueError> {
        self.execute_config(
            &TachyonDriver { fields },
            store,
            lease,
            target_id,
            fence,
            target,
            credential,
            firmware,
            clock,
            on_operation,
            check,
        )
        .await
    }

    /// Stage recovery must verify the same encrypted full document as dispatch.
    pub(crate) async fn verify_tachyon_readback(
        tx: &mut Transaction<'_, Sqlite>,
        store: &SecretStore,
        (target_id, now): (i64, i64),
        target: &Target<'_>,
        firmware: &str,
        proof: &str,
        document: Value,
    ) -> Result<Option<(i64, bool)>, QueueError> {
        let post = driver::PostPush {
            inventory: TACHYON,
            store,
            target,
            firmware,
            document,
        };
        driver::verify_readback(tx, target_id, now, proof, post).await
    }

    /// Resolve an outstanding Tachyon attempt by reading the full document.
    /// Returns true when readback matches the desired document.
    ///
    /// # Errors
    ///
    /// Returns an error for a stale lease or unavailable result storage.
    pub async fn recover_tachyon_ntp(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        clock: impl Fn() -> ClockReading,
    ) -> Result<bool, QueueError> {
        self.recover_config(&READER, store, lease, target, credential, firmware, clock)
            .await
    }
}

async fn read_with_deadline(
    target: &Target<'_>,
    credential: &Credential<'_>,
    firmware: &str,
) -> Result<Value, ReadError> {
    driver::read_with_deadline(&READER, target, credential, firmware).await
}

async fn matches_inventory(
    tx: &mut Transaction<'_, Sqlite>,
    id: i64,
    target: &Target<'_>,
    firmware: &str,
) -> Result<bool, QueueError> {
    driver::matches_inventory(tx, id, TACHYON, target, firmware).await
}

#[cfg(test)]
#[path = "tachyon_tests.rs"]
mod tests;
