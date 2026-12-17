//! Read `RouterOS` identity and neighbor observations through one approved endpoint.

#[cfg(feature = "bench")]
pub(crate) mod access;
#[cfg(feature = "bench")]
pub(crate) mod export;
#[cfg(feature = "bench")]
pub(crate) mod firmware;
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
    session_identity(target, &mut session).await
}

pub(crate) async fn session_identity(
    target: &Target<'_>,
    session: &mut ssh::Session,
) -> Result<Identity, ReadError> {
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

#[cfg(feature = "bench")]
pub(crate) async fn hex_baseline(
    session: &mut ssh::Session,
) -> Result<(HexBaseline, String), ReadError> {
    let resource = session.read(ssh::READ_COMMANDS[0]).await?;
    let board = session.read(ssh::READ_COMMANDS[1]).await?;
    let [settings, count, main, vlan] = session.hex_baseline().await?;
    let version = |name| -> Result<String, ReadError> {
        let value = read::property(&board, name)?;
        if value.len() > 32
            || !value.contains('.')
            || !value.split('.').all(|part| part.parse::<u16>().is_ok())
        {
            return Err(ReadError::InvalidResponse);
        }
        Ok(value.to_owned())
    };
    let free = read::property(&resource, "free-hdd-space")?;
    if free.len() > 24
        || !free
            .bytes()
            .all(|b| b.is_ascii_digit() || b".KiMGB".contains(&b))
    {
        return Err(ReadError::InvalidResponse);
    }
    let auto_upgrade = match read::property(&settings, "auto-upgrade")? {
        "yes" => true,
        "no" => false,
        _ => return Err(ReadError::InvalidResponse),
    };
    if main.trim() != "1" {
        return Err(ReadError::InvalidResponse);
    }
    Ok((
        HexBaseline {
            boot: version("current-firmware")?,
            bundled: version("upgrade-firmware")?,
            auto_upgrade,
            packages: count
                .trim()
                .parse()
                .map_err(|_| ReadError::InvalidResponse)?,
            vlan12: vlan
                .trim()
                .parse()
                .map_err(|_| ReadError::InvalidResponse)?,
        },
        free.to_owned(),
    ))
}

#[cfg(feature = "bench")]
#[derive(PartialEq, Eq)]
pub(crate) struct HexBaseline {
    pub(crate) boot: String,
    pub(crate) bundled: String,
    pub(crate) auto_upgrade: bool,
    pub(crate) packages: std::num::NonZeroU16,
    pub(crate) vlan12: u16,
}

#[cfg(test)]
pub(crate) fn ssh_fixture(command: &str, hex_s: bool) -> Option<&'static str> {
    match command {
        "/system resource print" if hex_s => Some(include_str!("fixtures/hex-resource.txt")),
        "/system routerboard print" if hex_s => Some(include_str!("fixtures/hex-routerboard.txt")),
        "/system license print" if hex_s => None,
        "/user print count-only" if hex_s => Some("2\r\n"),
        r#"/user print count-only where name="fixture""# if hex_s => Some("1\r\n"),
        "/user ssh-keys print count-only"
        | r#"/user print count-only where name="fixture-key""#
        | r#"/user ssh-keys print count-only where user="fixture-key""#
            if hex_s =>
        {
            Some("0\r\n")
        }
        "/system routerboard settings print" if hex_s => Some("auto-upgrade: no\r\n"),
        "/system package print count-only"
        | "/system package print count-only where name=routeros"
        | "/interface vlan print count-only where vlan-id=12 and running=yes"
            if hex_s =>
        {
            Some("1\r\n")
        }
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
