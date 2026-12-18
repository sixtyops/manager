//! `RouterOS` package upgrade over the pinned SSH session.
//!
//! Each step opens a fresh pinned session and checks identity, release,
//! architecture, package files and the interface export before it acts.
//! The write gate runs last, immediately before each write.

use crate::{
    devices::registry::find_model,
    firmware::protocol::{Step, Versions, version::NativeVersion},
    read_contract::{Credential, Identity, ReadError, Role, Target},
    ssh,
};
use russh_sftp::{client::SftpSession, protocol::OpenFlags};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout_at,
};

/// `RouterOS` packages are far smaller. Refuse anything larger.
const MAX_PACKAGE: u64 = 64 * 1024 * 1024;

/// Device `architecture-name` and the matching package file suffix.
const ARCHITECTURES: [(&str, &str); 8] = [
    ("x86_64", ""),
    ("arm", "-arm"),
    ("arm64", "-arm64"),
    ("mipsbe", "-mipsbe"),
    ("mmips", "-mmips"),
    ("smips", "-smips"),
    ("tile", "-tile"),
    ("ppc", "-ppc"),
];

/// Return the device architecture for `routeros-<target>[-<arch>].npk`.
pub(crate) fn package_architecture(file: &str, target: &str) -> Option<&'static str> {
    let suffix = file
        .strip_prefix("routeros-")?
        .strip_suffix(".npk")?
        .strip_prefix(target)?;
    ARCHITECTURES
        .iter()
        .find(|(_, known)| *known == suffix)
        .map(|(architecture, _)| *architecture)
}

/// Allow only stable `RouterOS` 7 upgrades on a registered model.
pub(crate) fn supports(v: Versions<'_>) -> bool {
    let parse = |value| NativeVersion::parse("mikrotik", value);
    find_model("mikrotik", v.model).is_some()
        && matches!(
            (parse(v.starting), parse(v.target)),
            (Some(from), Some(to)) if from.release[0] == 7 && to.release[0] == 7 && to.release > from.release
        )
}

#[cfg(feature = "bench")]
pub(crate) fn endpoint() -> Option<std::net::SocketAddr> {
    let address: std::net::SocketAddr = std::env::var("SIXTYOPS_BENCH_DISPOSABLE_CHR")
        .ok()?
        .parse()
        .ok()?;
    (address.ip() == std::net::Ipv4Addr::LOCALHOST && address.port() > 1024).then_some(address)
}

/// The approved upgrade for one attempt.
#[derive(Clone, Copy)]
pub(crate) struct Plan<'a> {
    pub(crate) versions: Versions<'a>,
    pub(crate) file: &'a str,
    /// Digest of the pre-update interface export.
    pub(crate) interfaces: [u8; 32],
    /// Uptime in seconds read before the reboot.
    pub(crate) uptime: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
struct Facts {
    architecture: String,
    free: u64,
    uptime: u64,
    packages: u16,
    version: String,
    on_disk: u16,
    staged: u16,
}

impl Facts {
    fn parse(raw: &str) -> Result<Self, ReadError> {
        let lines = raw
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        let [
            architecture,
            free,
            uptime,
            packages,
            version,
            on_disk,
            staged,
        ] = lines[..]
        else {
            return Err(ReadError::InvalidResponse);
        };
        let count = |value: &str| {
            digits(value)
                .then(|| value.parse().ok())
                .flatten()
                .ok_or(ReadError::InvalidResponse)
        };
        Ok(Self {
            architecture: architecture.to_owned(),
            free: digits(free)
                .then(|| free.parse().ok())
                .flatten()
                .ok_or(ReadError::InvalidResponse)?,
            uptime: seconds(uptime).ok_or(ReadError::InvalidResponse)?,
            packages: count(packages)?,
            version: version.to_owned(),
            on_disk: count(on_disk)?,
            staged: count(staged)?,
        })
    }
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

/// Parse `RouterOS` uptime such as `1w2d03:04:05` into seconds.
fn seconds(value: &str) -> Option<u64> {
    let mut rest = value;
    let mut total = 0_u64;
    for (unit, scale) in [('w', 604_800), ('d', 86_400)] {
        if let Some((count, tail)) = rest.split_once(unit) {
            if !digits(count) {
                return None;
            }
            total = total.checked_add(count.parse::<u64>().ok()?.checked_mul(scale)?)?;
            rest = tail;
        }
    }
    let clock = rest.split_once('.').map_or(rest, |(clock, _)| clock);
    let mut parts = clock.split(':');
    let mut clock_total = 0_u64;
    for limit in [u64::MAX, 60, 60] {
        let part = parts.next().filter(|part| digits(part))?;
        let value: u64 = part.parse().ok().filter(|value| *value < limit)?;
        clock_total = clock_total.checked_mul(60)?.checked_add(value)?;
    }
    if parts.next().is_some() {
        return None;
    }
    total.checked_add(clock_total)
}

fn valid_target(t: &Target<'_>) -> bool {
    t.approved_pin.is_some()
        && t.expected.role == Role::Router
        && find_model("mikrotik", &t.expected.model).is_some()
        && t.expected
            .verified_serial
            .as_deref()
            .is_some_and(|s| !s.is_empty())
}

/// Capture the encrypted-backup export and the interface drift digest.
/// Two independent sessions must return the same digests.
pub(crate) async fn baseline(
    t: &Target<'_>,
    c: &Credential<'_>,
) -> Result<(super::export::Export, [u8; 32]), ReadError> {
    if !valid_target(t) {
        return Err(ReadError::IdentityMismatch);
    }
    let capture = || async {
        let mut session = ssh::connect(t, c).await?;
        let id = super::session_identity(t, &mut session).await?;
        let full = super::export::capture(&mut session, &id.firmware).await?;
        let interfaces = super::export::interfaces(&mut session, &id.firmware).await?;
        Ok::<_, ReadError>((full, interfaces.digest))
    };
    timeout_at(t.deadline, async {
        let first = capture().await?;
        let second = capture().await?;
        if first.0.digest != second.0.digest || first.1 != second.1 {
            return Err(ReadError::IdentityMismatch);
        }
        Ok(first)
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

async fn checked(
    t: &Target<'_>,
    c: &Credential<'_>,
    plan: &Plan<'_>,
    running: &str,
    staged: bool,
) -> Result<(ssh::Session, Identity, Facts), ReadError> {
    let architecture =
        package_architecture(plan.file, plan.versions.target).ok_or(ReadError::InvalidResponse)?;
    if !valid_target(t) {
        return Err(ReadError::IdentityMismatch);
    }
    let mut session = ssh::connect(t, c).await?;
    let id = super::session_identity(t, &mut session).await?;
    let facts = Facts::parse(&session.package_facts(plan.file).await?)?;
    let count = u16::from(staged);
    if id.firmware != running
        || facts.version != running
        || facts.architecture != architecture
        || facts.packages != 1
        || facts.on_disk != count
        || facts.staged != count
        || super::export::interfaces(&mut session, running)
            .await?
            .digest
            != plan.interfaces
    {
        return Err(ReadError::IdentityMismatch);
    }
    Ok((session, id, facts))
}

/// Read the staged package back and return its size when the digest matches.
async fn read_back(sftp: &SftpSession, plan: &Plan<'_>) -> Result<u64, ReadError> {
    let file = sftp
        .open(plan.file)
        .await
        .map_err(|_| ReadError::Transport)?;
    let mut bounded = file.take(MAX_PACKAGE + 1);
    let mut buf = vec![0_u8; 32768];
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
    if total == 0
        || total > MAX_PACKAGE
        || crate::firmware::hex_digest(hash) != plan.versions.digest
    {
        return Err(ReadError::InvalidResponse);
    }
    Ok(total)
}

/// Run one step. Return the identity and the uptime read in the same session.
pub(crate) async fn run(
    t: Target<'_>,
    c: &Credential<'_>,
    plan: Plan<'_>,
    step: Step<'_>,
    gate: impl Future<Output = bool>,
) -> Result<(Identity, u64), ReadError> {
    if !supports(plan.versions) {
        return Err(ReadError::IdentityMismatch);
    }
    let (starting, target) = (plan.versions.starting, plan.versions.target);
    timeout_at(t.deadline, async {
        match step {
            Step::Upload { artifact, filename } => {
                if filename != plan.file {
                    return Err(ReadError::InvalidResponse);
                }
                let (session, id, facts) = checked(&t, c, &plan, starting, false).await?;
                let file = tokio::fs::File::open(artifact)
                    .await
                    .map_err(|_| ReadError::Transport)?;
                let size = file
                    .metadata()
                    .await
                    .map_err(|_| ReadError::Transport)?
                    .len();
                if size == 0 || size > MAX_PACKAGE || facts.free / 2 <= size {
                    return Err(ReadError::InvalidResponse);
                }
                let sftp = session.sftp().await?;
                if !gate.await {
                    return Err(ReadError::IdentityMismatch);
                }
                let mut dest = sftp
                    .open_with_flags(
                        plan.file,
                        OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE,
                    )
                    .await
                    .map_err(|_| ReadError::Transport)?;
                let n = tokio::io::copy(&mut file.take(size), &mut dest)
                    .await
                    .map_err(|_| ReadError::Transport)?;
                dest.shutdown().await.map_err(|_| ReadError::Transport)?;
                if n != size || read_back(&sftp, &plan).await? != size {
                    return Err(ReadError::InvalidResponse);
                }
                Ok((id, facts.uptime))
            }
            Step::Activate | Step::Reboot => {
                let (mut session, id, facts) = checked(&t, c, &plan, starting, true).await?;
                if facts.free <= read_back(&session.sftp().await?, &plan).await? {
                    return Err(ReadError::InvalidResponse);
                }
                if !gate.await {
                    return Err(ReadError::IdentityMismatch);
                }
                if matches!(step, Step::Reboot) {
                    session.reboot().await?;
                }
                Ok((id, facts.uptime))
            }
            Step::Verify => {
                // Two fresh sessions must each show the target release,
                // the same architecture and interfaces, a consumed package
                // and an uptime below the pre-reboot reading.
                let before = plan.uptime.ok_or(ReadError::IdentityMismatch)?;
                let (_, _, first) = checked(&t, c, &plan, target, false).await?;
                let (_, id, second) = checked(&t, c, &plan, target, false).await?;
                if first.uptime >= before || second.uptime >= before {
                    return Err(ReadError::IdentityMismatch);
                }
                Ok((id, second.uptime))
            }
        }
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names_bind_release_and_architecture() {
        assert_eq!(
            package_architecture("routeros-7.21.5-arm64.npk", "7.21.5"),
            Some("arm64")
        );
        assert_eq!(
            package_architecture("routeros-7.21.5.npk", "7.21.5"),
            Some("x86_64")
        );
        assert_eq!(
            package_architecture("routeros-7.21.5-mmips.npk", "7.21.5"),
            Some("mmips")
        );
        for (file, target) in [
            ("routeros-7.21.5-arm64.npk", "7.21.4"),
            ("routeros-7.21.5-arm65.npk", "7.21.5"),
            ("routeros-7.21.5-x86_64.npk", "7.21.5"),
            ("wireless-7.21.5-arm.npk", "7.21.5"),
            ("routeros-7.21.5-arm.zip", "7.21.5"),
            ("routeros-7.21.5-arm-arm.npk", "7.21.5"),
        ] {
            assert_eq!(package_architecture(file, target), None, "{file}");
        }
    }

    #[test]
    fn only_stable_routeros_7_upgrades_are_supported() {
        let v = |model, starting, target| Versions {
            model,
            starting,
            target,
            digest: "",
        };
        assert!(supports(v("CHR", "7.20.8", "7.21.5")));
        assert!(supports(v("E60iUGS", "7.20.8", "7.21")));
        for (model, starting, target) in [
            ("CHR", "7.21.5", "7.21.5"),
            ("CHR", "7.21.5", "7.20.8"),
            ("CHR", "6.49.18", "7.21.5"),
            ("CHR", "7.20.8", "7.22rc1"),
            ("RB5009", "7.20.8", "7.21.5"),
        ] {
            assert!(!supports(v(model, starting, target)), "{starting} {target}");
        }
    }

    #[test]
    fn facts_parse_exact_lines_and_uptime() {
        let facts =
            Facts::parse("arm64\r\n90000000\r\n1w2d03:04:05\r\n1\r\n7.20.8\r\n0\r\n0\r\n").ok();
        assert_eq!(facts.map(|f| f.uptime), Some(788_645));
        assert_eq!(seconds("00:00:09"), Some(9));
        assert_eq!(seconds("3d00:01:00.250"), Some(259_260));
        for raw in [
            "arm64\n1\n00:00:01\n1\n7.20.8\n0\n",
            "arm64\n1\n00:00:01\n1\n7.20.8\n0\n0\nextra\n",
            "arm64\n-1\n00:00:01\n1\n7.20.8\n0\n0\n",
            "arm64\n1\n1h\n1\n7.20.8\n0\n0\n",
            "arm64\n1\n00:61:00\n1\n7.20.8\n0\n0\n",
            "arm64\n1\n00:00:01\n+1\n7.20.8\n0\n0\n",
        ] {
            assert!(Facts::parse(raw).is_err(), "{raw}");
        }
    }
}
