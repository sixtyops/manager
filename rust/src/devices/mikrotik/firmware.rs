//! One manually armed ARM64 CHR bench hop. Physical routers remain excluded.

use crate::{
    firmware::protocol::{Step, Versions},
    read_contract::{Credential, Identity, ReadError, Role, Target},
    ssh,
};
use russh_sftp::{client::SftpSession, protocol::OpenFlags};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout_at,
};

pub(crate) const FILE: &str = "routeros-7.21.5-arm64.npk";
const SIZE: u64 = 13_446_249;
const HASH: &str = "0767922483a21753dd3208a878e3d307a3a94a38468eaeb317e54245cc0efc3b";

pub(crate) fn supports(v: Versions<'_>) -> bool {
    v.model == "CHR" && v.starting == "7.20.8" && v.target == "7.21.5" && v.digest == HASH
}

pub(crate) fn endpoint() -> Option<std::net::SocketAddr> {
    let address: std::net::SocketAddr = std::env::var("SIXTYOPS_BENCH_DISPOSABLE_CHR")
        .ok()?
        .parse()
        .ok()?;
    (address.ip() == std::net::Ipv4Addr::LOCALHOST && address.port() > 1024).then_some(address)
}

fn valid_target(t: &Target<'_>) -> bool {
    Some(t.address) == endpoint()
        && t.approved_pin.is_some()
        && t.expected.model == "CHR"
        && t.expected.role == Role::Router
        && t.expected
            .verified_serial
            .as_deref()
            .is_some_and(|s| s.starts_with("chr:") && s.len() > 4)
}

async fn checked(
    t: &Target<'_>,
    c: &Credential<'_>,
    version: &str,
    staged: bool,
) -> Result<(ssh::Session, Identity), ReadError> {
    if !valid_target(t) {
        return Err(ReadError::IdentityMismatch);
    }
    let mut session = ssh::connect(t, c).await?;
    let id = super::session_identity(t, &mut session).await?;
    if id.model != "CHR" || id.firmware != version {
        return Err(ReadError::IdentityMismatch);
    }
    session.chr_checks(version, staged).await?;
    Ok((session, id))
}

pub(crate) async fn baseline(
    t: &Target<'_>,
    c: &Credential<'_>,
) -> Result<super::export::Export, ReadError> {
    let capture = || async {
        let (mut session, _) = checked(t, c, "7.20.8", false).await?;
        super::export::interfaces(&mut session, "7.20.8").await
    };
    let first = capture().await?;
    if capture().await?.digest != first.digest {
        return Err(ReadError::IdentityMismatch);
    }
    Ok(first)
}

async fn check_remote(sftp: &SftpSession) -> Result<(), ReadError> {
    let file = sftp.open(FILE).await.map_err(|_| ReadError::Transport)?;
    let mut bounded = file.take(SIZE + 1);
    let mut buf = vec![0u8; 32768];
    let mut hash = Sha256::new();
    let mut total = 0;
    loop {
        let n = bounded
            .read(&mut buf)
            .await
            .map_err(|_| ReadError::Transport)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hash.update(&buf[..n]);
    }
    if total != SIZE || crate::firmware::hex_digest(hash) != HASH {
        return Err(ReadError::InvalidResponse);
    }
    Ok(())
}

pub(crate) async fn run(
    t: Target<'_>,
    c: &Credential<'_>,
    v: Versions<'_>,
    step: Step<'_>,
    baseline: [u8; 32],
    gate: impl Future<Output = bool>,
) -> Result<Identity, ReadError> {
    if !supports(v) {
        return Err(ReadError::IdentityMismatch);
    }
    timeout_at(t.deadline, async {
        let version = if matches!(step, Step::Verify) {
            v.target
        } else {
            v.starting
        };
        let staged = matches!(step, Step::Activate | Step::Reboot);
        let (mut session, id) = checked(&t, c, version, staged).await?;
        if super::export::interfaces(&mut session, version)
            .await?
            .digest
            != baseline
        {
            return Err(ReadError::IdentityMismatch);
        }
        match step {
            Step::Upload { artifact, filename } => {
                if filename != FILE {
                    return Err(ReadError::InvalidResponse);
                }
                let file = tokio::fs::File::open(artifact)
                    .await
                    .map_err(|_| ReadError::Transport)?;
                if file
                    .metadata()
                    .await
                    .map_err(|_| ReadError::Transport)?
                    .len()
                    != SIZE
                {
                    return Err(ReadError::InvalidResponse);
                }
                let sftp = session.chr_sftp().await?;
                if !gate.await {
                    return Err(ReadError::IdentityMismatch);
                }
                let mut dest = sftp
                    .open_with_flags(
                        FILE,
                        OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE,
                    )
                    .await
                    .map_err(|_| ReadError::Transport)?;
                let n = tokio::io::copy(&mut file.take(SIZE), &mut dest)
                    .await
                    .map_err(|_| ReadError::Transport)?;
                dest.shutdown().await.map_err(|_| ReadError::Transport)?;
                if n != SIZE {
                    return Err(ReadError::InvalidResponse);
                }
                check_remote(&sftp).await?;
            }
            Step::Activate | Step::Reboot => {
                check_remote(&session.chr_sftp().await?).await?;
                session.chr_checks(version, true).await?;
                if !gate.await {
                    return Err(ReadError::IdentityMismatch);
                }
                if matches!(step, Step::Reboot) {
                    session.chr_reboot().await?;
                }
            }
            Step::Verify => {
                let (mut second, _) = checked(&t, c, version, false).await?;
                if super::export::interfaces(&mut second, version)
                    .await?
                    .digest
                    != baseline
                {
                    return Err(ReadError::IdentityMismatch);
                }
            }
        }
        Ok(id)
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}
