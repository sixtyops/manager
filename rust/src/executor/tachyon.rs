//! Tachyon [`ConfigApplyDriver`]: full `/cgi.lua/config` read, allowlisted
//! patch, dry run, send and full readback over the pinned session.

use std::future::Future;

use serde_json::{Map, Value};
use sqlx::{Sqlite, Transaction};

use crate::{
    read_contract::{Credential, ReadError, Target},
    recovery::SecretStore,
    tachyon::write::{SafeFields, prepare_config, prepare_ntp, read_ntp_document},
    tachyon_reader::write::PreparedNtp,
};

#[path = "release.rs"]
mod release;

#[path = "tachyon_patch.rs"]
mod patch;
use patch::TachyonConfigPatch;

use super::driver::{
    self, ConfigApplyDriver, Inventory, PreparedApply, proof_cipher, proof_digest, snapshot,
};
use super::{ClaimAudit, ClockReading, DispatchFence, DispatchPermit, Lease, Queue, QueueError};

pub(super) const TACHYON: Inventory = Inventory {
    vendor: "tachyon",
    address_allowed: crate::tachyon::ntp_port_allowed,
};

enum Edit<'a> {
    /// Legacy config job fields, including the SNMP secret.
    Fields(&'a SafeFields),
    Patch(&'a TachyonConfigPatch),
    ReadOnly,
}

struct TachyonDriver<'a> {
    edit: Edit<'a>,
    server: &'a str,
}

const READER: TachyonDriver<'static> = TachyonDriver {
    edit: Edit::ReadOnly,
    server: "",
};

impl ConfigApplyDriver for TachyonDriver<'_> {
    type Prepared = PreparedNtp;

    const INVENTORY: Inventory = TACHYON;

    fn approval_key(&self) -> &str {
        self.server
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
        match self.edit {
            Edit::Fields(fields) if fields.syslog.is_none() && fields.snmp_community.is_none() => {
                prepare_ntp(target_id, target, credential, firmware, self.server).await
            }
            Edit::Fields(fields) => {
                prepare_config(target_id, target, credential, firmware, fields).await
            }
            Edit::Patch(patch) => {
                let mut prepared = prepare_config(
                    target_id,
                    target,
                    credential,
                    firmware,
                    &SafeFields::default(),
                )
                .await?;
                prepared.desired = patch
                    .apply(&prepared.before, target.expected.role)
                    .map_err(|_| ReadError::InvalidResponse)?;
                Ok(prepared)
            }
            Edit::ReadOnly => Err(ReadError::InvalidResponse),
        }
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

    /// Apply approved Tachyon baseline changes (`ntp`, `syslog`, `timezone`,
    /// `dns`) and verify the complete document. The permit binds the approved
    /// NTP server, so `ntp` is required.
    ///
    /// # Errors
    ///
    /// Rejects unknown, unsupported or malformed fields before any device read.
    /// Otherwise as [`Self::execute_tachyon_ntp`].
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the lease, approved change and pinned device inputs explicit"
    )]
    pub async fn execute_tachyon_changes(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        changes: &Map<String, Value>,
        clock: impl Fn() -> ClockReading,
    ) -> Result<bool, QueueError> {
        let patch = TachyonConfigPatch::from_changes(changes)
            .map_err(|_| QueueError::TransitionRejected)?;
        self.execute_tachyon_patch_checked(
            store,
            lease,
            target_id,
            fence,
            target,
            credential,
            firmware,
            &patch,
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
        let patch = TachyonConfigPatch::ntp(server).map_err(|_| QueueError::TransitionRejected)?;
        self.execute_tachyon_patch_checked(
            store,
            lease,
            target_id,
            fence,
            target,
            credential,
            firmware,
            &patch,
            clock,
            on_operation,
            check,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the lease, approved patch and pinned device inputs explicit"
    )]
    async fn execute_tachyon_patch_checked(
        &self,
        store: &SecretStore,
        lease: &Lease,
        target_id: i64,
        fence: &DispatchFence<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        patch: &TachyonConfigPatch,
        clock: impl Fn() -> ClockReading,
        on_operation: impl Fn(&'static str, Option<ReadError>),
        check: impl Fn(&Value, &Value) -> bool,
    ) -> Result<bool, QueueError> {
        let server = patch.ntp_server().ok_or(QueueError::TransitionRejected)?;
        let driver = TachyonDriver {
            edit: Edit::Patch(patch),
            server,
        };
        self.execute_config(
            &driver,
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

    /// Apply legacy config job fields, including the SNMP secret.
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
        let server = fields
            .ntp
            .as_deref()
            .ok_or(QueueError::TransitionRejected)?;
        let driver = TachyonDriver {
            edit: Edit::Fields(fields),
            server,
        };
        self.execute_config(
            &driver,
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
