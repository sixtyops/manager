use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::read_contract::{Credential, ReadError, Role, Target};
use crate::ssh;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccessBaseline {
    binding: [u8; 32],
    export_digest: [u8; 32],
    accounts: u16,
    authorized_keys: u16,
    candidate_accounts: u16,
    candidate_keys: u16,
    reader_accounts: u16,
    running_vlan12: u16,
    boot_auto_upgrade: bool,
}

impl AccessBaseline {
    pub(crate) fn valid(&self) -> bool {
        self.accounts > 0
            && self.reader_accounts == 1
            && self.candidate_accounts == 0
            && self.candidate_keys == 0
            && self.running_vlan12 == 1
    }
}

fn count(raw: &str) -> Result<u16, ReadError> {
    let line = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .ok_or(ReadError::InvalidResponse)?;
    if line.is_empty() || !line.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ReadError::InvalidResponse);
    }
    line.parse().map_err(|_| ReadError::InvalidResponse)
}

async fn once(
    target: &Target<'_>,
    credential: &Credential<'_>,
    candidate: &str,
) -> Result<(AccessBaseline, zeroize::Zeroizing<String>), ReadError> {
    let mut session = ssh::connect(target, credential).await?;
    let device = super::session_identity(target, &mut session).await?;
    let (baseline, _) = super::hex_baseline(&mut session).await?;
    let [users, keys, reader, proposed, proposed_keys] = session
        .account_counts(credential.username, candidate)
        .await?;
    let mut binding = Sha256::new();
    binding.update(target.approved_pin.ok_or(ReadError::IdentityMismatch)?);
    for field in [
        target.address.to_string().as_str(),
        &device.serial,
        &device.model,
        &device.firmware,
        credential.username,
        candidate,
    ] {
        binding.update(field.as_bytes());
        binding.update([0]);
    }
    let export = super::export::capture(&mut session, &device.firmware).await?;
    let result = AccessBaseline {
        export_digest: export.digest,
        binding: binding.finalize().into(),
        accounts: count(&users)?,
        authorized_keys: count(&keys)?,
        reader_accounts: count(&reader)?,
        candidate_accounts: count(&proposed)?,
        candidate_keys: count(&proposed_keys)?,
        running_vlan12: baseline.vlan12,
        boot_auto_upgrade: baseline.auto_upgrade,
    };
    if !result.valid() {
        return Err(ReadError::IdentityMismatch);
    }
    Ok((result, export.original))
}

pub(crate) async fn capture(
    target: &Target<'_>,
    credential: &Credential<'_>,
    candidate: &str,
) -> Result<(AccessBaseline, zeroize::Zeroizing<String>), ReadError> {
    if target.expected.role != Role::Router
        || target.expected.model != "E60iUGS"
        || target
            .expected
            .verified_serial
            .as_deref()
            .is_none_or(str::is_empty)
        || target.approved_pin.is_none()
        || !ssh::distinct_users(credential.username, candidate)
    {
        return Err(ReadError::IdentityMismatch);
    }
    let first = once(target, credential, candidate).await?;
    if once(target, credential, candidate).await?.0 != first.0 {
        return Err(ReadError::IdentityMismatch);
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_reject_extra_output() {
        assert_eq!(count("0\r\n").ok(), Some(0));
        for raw in [
            "",
            "1",
            "-1\n",
            "65536\n",
            "1\n2\n",
            "0 secret\n",
            "0\r\n\r\n",
        ] {
            assert!(count(raw).is_err());
        }
    }

    #[test]
    fn user_selectors_cannot_change_the_query() {
        for name in [
            "",
            "ADMIN",
            "Fixture",
            "n;command",
            "n\n",
            "n$var",
            "n\"",
            "n\\",
            "[n]",
        ] {
            assert!(!ssh::distinct_users("fixture", name));
            assert!(!ssh::distinct_users(name, "fixture"));
        }
    }
}
