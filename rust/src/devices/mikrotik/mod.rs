//! Read `RouterOS` identity and neighbor observations through one approved endpoint.

mod read;
mod rest;

use jiff::Timestamp;
use tokio::time::{Instant, timeout_at};

use crate::{
    read_contract::{Credential, Identity, ReadError, ReadOutcome, Role, Target, tls},
    ssh,
    transport::Transport,
};
pub(crate) use rest::identify;

pub(crate) async fn poll(
    transport: Transport,
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<ReadOutcome, ReadError> {
    if target.expected.role == Role::Cpe {
        return Err(ReadError::IdentityMismatch);
    }
    if target.deadline <= Instant::now() {
        return Err(ReadError::Deadline);
    }
    if target.approved_pin.is_none() {
        let pin = match transport {
            Transport::Tls => tls::capture(target.address, target.deadline).await?,
            Transport::Ssh => ssh::capture(target.address, target.deadline).await?,
        };
        return Ok(ReadOutcome::TrustPending(pin));
    }
    timeout_at(target.deadline, async {
        let identity = match transport {
            Transport::Tls => rest::read(&target, credential).await?,
            Transport::Ssh => read_ssh(&target, credential).await?,
        };
        Ok(ReadOutcome::Verified {
            identity,
            observed_at: Timestamp::now(),
        })
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

async fn read_ssh(target: &Target<'_>, credential: &Credential<'_>) -> Result<Identity, ReadError> {
    let mut session = ssh::connect(target, credential).await?;
    let [resource, routerboard, license, ethernet, neighbor] = ssh::READ_COMMANDS;
    let board =
        read::Resource::cli(&session.read(resource).await?)?.verify(target.expected, false)?;
    let command = if board.chr() { license } else { routerboard };
    let mut identity = board.ssh_identity(&session.read(command).await?, target.expected)?;
    let (macs, peers) = read::cli_links(
        &session.read(ethernet).await?,
        &session.read(neighbor).await?,
    );
    identity.interface_macs = macs;
    identity.peers = Some(peers);
    Ok(identity)
}

#[cfg(test)]
pub(crate) fn ssh_fixture(command: &str, hex_s: bool) -> Option<&'static str> {
    match command {
        "/system resource print" if hex_s => Some(include_str!("fixtures/hex-resource.txt")),
        "/system routerboard print" if hex_s => Some(include_str!("fixtures/hex-routerboard.txt")),
        "/system license print" if hex_s => None,
        "/system resource print" => {
            Some("version: 6.49.18 (long-term)\r\nboard-name: CHR\r\nplatform: MikroTik\r\n")
        }
        "/system license print" => Some("system-id: FixtureSSH\r\nlevel: free\r\n"),
        "/interface ethernet print terse without-paging" => {
            Some("0 R name=ether1 mac-address=02:00:00:00:00:AA\r\n")
        }
        "/ip neighbor print terse without-paging" => {
            Some("0 address=192.0.2.4 mac-address=02:00:00:00:01:11\r\n")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
