use serde::{Deserialize, Serialize};

use super::{Audit, AuthError, AuthService, Role, authenticate};

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchUser {
    #[serde(default)]
    pub(crate) role: Option<Role>,
    #[serde(default)]
    pub(crate) disabled: Option<bool>,
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
}

impl PatchUser {
    fn is_empty(&self) -> bool {
        self.role.is_none() && self.disabled.is_none() && self.enabled.is_none()
    }

    fn enabled_value(&self, current: bool) -> bool {
        match (self.disabled, self.enabled) {
            (Some(disabled), None) => !disabled,
            (None, Some(enabled)) => enabled,
            (None, None) | (Some(_), Some(_)) => current,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct UpdatedUser {
    pub(crate) id: i64,
    pub(crate) username: String,
    pub(crate) role: Role,
    pub(crate) disabled: bool,
    pub(crate) enabled: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct Target {
    id: i64,
    role: Role,
    enabled: bool,
}

fn validate_transition(
    actor_id: i64,
    target: Target,
    new_role: Role,
    new_enabled: bool,
    active_admins: i64,
) -> Result<(), AuthError> {
    let demotes_admin = target.role == Role::Admin && new_role != Role::Admin;
    let disables = !new_enabled;
    if target.id == actor_id && ((demotes_admin && target.enabled) || disables) {
        return Err(AuthError::SelfAccount);
    }
    let drops_active_admin =
        target.role == Role::Admin && target.enabled && (new_role != Role::Admin || !new_enabled);
    if drops_active_admin && active_admins <= 1 {
        return Err(AuthError::LastAdmin);
    }
    Ok(())
}

impl AuthService {
    pub(crate) async fn update_user(
        &self,
        token: Option<&str>,
        target_id: i64,
        patch: Result<PatchUser, AuthError>,
    ) -> Result<UpdatedUser, AuthError> {
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let actor = authenticate(&mut tx, token, true).await?;
        let patch = patch?;
        if patch.is_empty() || (patch.disabled.is_some() && patch.enabled.is_some()) {
            return Err(AuthError::Input);
        }
        let target_row: Option<(i64, String, Role, bool)> =
            sqlx::query_as("SELECT id, username, role, enabled FROM users WHERE id = ?")
                .bind(target_id)
                .fetch_optional(&mut *tx)
                .await?;
        let (id, username, role, enabled) = target_row.ok_or(AuthError::NotFound)?;
        let target = Target { id, role, enabled };
        let new_role = patch.role.unwrap_or(role);
        let new_enabled = patch.enabled_value(enabled);
        let active_admins: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role = 'admin' AND enabled = 1")
                .fetch_one(&mut *tx)
                .await?;
        validate_transition(actor.id, target, new_role, new_enabled, active_admins)?;

        let is_noop = new_role == role && new_enabled == enabled;
        if is_noop {
            return Ok(UpdatedUser {
                id,
                username,
                role: new_role,
                disabled: !new_enabled,
                enabled: new_enabled,
            });
        }

        sqlx::query("UPDATE users SET role = ?, enabled = ? WHERE id = ?")
            .bind(new_role)
            .bind(new_enabled)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let mut revoked_digests: Vec<[u8; 32]> = Vec::new();
        if !new_enabled {
            let hashes: Vec<Vec<u8>> =
                sqlx::query_scalar("DELETE FROM sessions WHERE user_id = ? RETURNING token_hash")
                    .bind(id)
                    .fetch_all(&mut *tx)
                    .await?;
            for hash in hashes {
                if let Ok(digest) = <[u8; 32]>::try_from(hash.as_slice()) {
                    revoked_digests.push(digest);
                }
            }
        }
        let was_admin = role == Role::Admin;
        if !new_enabled || (was_admin && new_role != Role::Admin) {
            sqlx::query(
                "UPDATE armed_grants SET revoked_at = unixepoch() \
                 WHERE user_id = ? AND consumed_at IS NULL AND revoked_at IS NULL",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        let action = if !new_enabled && enabled {
            "user.disabled"
        } else if new_enabled && !enabled {
            "user.enabled"
        } else {
            "user.updated"
        };
        Audit::new()?
            .record(&mut tx, Some(&actor.username), action, Some(&username))
            .await?;
        tx.commit().await?;
        for digest in revoked_digests {
            let _ = self.revocations.send(digest);
        }
        Ok(UpdatedUser {
            id,
            username,
            role: new_role,
            disabled: !new_enabled,
            enabled: new_enabled,
        })
    }
}
