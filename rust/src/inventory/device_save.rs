use sqlx::{Sqlite, Transaction};

use super::{DeviceInput, Inventory, InventoryError, probe};
use crate::{auth::InventoryActor, read_contract::Role, transport::Transport};

impl Inventory {
    pub(super) async fn save_device_change(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        actor: &InventoryActor,
        id: Option<i64>,
        mut input: DeviceInput,
    ) -> Result<(i64, &'static str), InventoryError> {
        if !actor.is_admin()
            && (id.is_none()
                || input.username.is_some()
                || input.password.is_some()
                || input.approved_fingerprint.is_some())
        {
            return Err(InventoryError::Forbidden);
        }
        if !actor.is_admin()
            && let Some(device_id) = id
        {
            let existing_ip: Option<String> =
                sqlx::query_scalar("SELECT ip FROM devices WHERE id = ?")
                    .bind(device_id)
                    .fetch_optional(&mut **tx)
                    .await?;
            if existing_ip.as_deref() != Some(&input.ip.to_canonical().to_string()) {
                return Err(InventoryError::Forbidden);
            }
        }
        if probe::is_forbidden_device_ip(
            input.ip,
            self.manager_bind_ip,
            self.allow_loopback_devices,
        ) {
            return Err(InventoryError::Input);
        }
        let approved_pin = match &input.approved_fingerprint {
            Some(value) => Some(probe::parse_fingerprint(value).ok_or(InventoryError::Input)?),
            None => None,
        };
        if approved_pin.is_some() {
            // Inline trust is create-only and admin-only. Re-pinning
            // an existing device must use pin-approval, which checks
            // the recorded pending fingerprint.
            if id.is_some() {
                return Err(InventoryError::Input);
            }
        }
        let transport = input.inline_transport()?;
        if transport == Transport::Ssh {
            input.role = Some(Role::Router);
        }
        let device_id = self.save_device(tx, id, input).await?;
        if let Some(pin) = approved_pin {
            sqlx::query(
                "UPDATE devices SET pinned_fingerprint = ?1, pending_fingerprint = NULL,
                 pin_approved_by = ?2, pin_approved_at = unixepoch(), next_poll_at = 0, pin_transport = ?4
                 WHERE id = ?3",
            )
            .bind(pin.as_slice())
            .bind(actor.identity().1)
            .bind(device_id)
            .bind(transport)
            .execute(&mut **tx)
            .await?;
            actor.record(tx, "device.pin_approved", device_id).await?;
        }
        Ok((
            device_id,
            if id.is_some() {
                "device.updated"
            } else {
                "device.created"
            },
        ))
    }
}
