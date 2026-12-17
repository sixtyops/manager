//! SSH host key verification and bounded `RouterOS` reads.

use std::{
    future::ready,
    net::SocketAddr,
    sync::{Arc, OnceLock},
};

use russh::{
    ChannelMsg, client,
    keys::{Algorithm, PublicKeyOrCertificate},
};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout_at};

use crate::read_contract::{Credential, Fingerprint, ReadError, Target};

#[cfg(test)]
#[path = "ssh/tests.rs"]
pub(crate) mod tests;

pub(crate) const READ_COMMANDS: [&str; 5] = [
    "/system resource print",
    "/system routerboard print",
    "/system license print",
    "/interface ethernet print terse without-paging",
    "/ip neighbor print terse without-paging",
];

const MAX_OUTPUT: usize = 1024 * 1024;

struct Verifier {
    approved: Option<Fingerprint>,
    observed: Arc<OnceLock<Fingerprint>>,
}

impl From<russh::Error> for ReadError {
    fn from(_: russh::Error) -> Self {
        Self::Transport
    }
}

impl Verifier {
    fn verify(&self, offered: &PublicKeyOrCertificate) -> Result<bool, ReadError> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = offered else {
            return Err(ReadError::IdentityMismatch);
        };
        let wire = key.to_bytes().map_err(|_| ReadError::InvalidResponse)?;
        let pin: Fingerprint = Sha256::digest(wire).into();
        if self.approved.is_some_and(|approved| approved != pin) {
            return Err(ReadError::CertificateChanged);
        }
        self.observed
            .set(pin)
            .map_err(|_| ReadError::IdentityMismatch)?;
        Ok(true)
    }
}

impl client::Handler for Verifier {
    type Error = ReadError;

    fn check_server_key(
        &mut self,
        offered: &PublicKeyOrCertificate,
    ) -> impl Future<Output = Result<bool, ReadError>> {
        ready(self.verify(offered))
    }

    fn kex_done(
        &mut self,
        _: Option<&[u8]>,
        _: &russh::Names,
        session: &mut client::Session,
    ) -> impl Future<Output = Result<(), ReadError>> {
        // The exchange signature covers this identification. Ignore comments
        // so an unrelated server cannot match by mentioning RouterOS there.
        ready(
            match session.remote_sshid().split(|byte| *byte == b' ').next() {
                Some(b"SSH-2.0-ROSSSH" | b"SSH-2.0-ROSSH") => Ok(()),
                _ => Err(ReadError::IdentityMismatch),
            },
        )
    }
}

async fn handshake(
    address: SocketAddr,
    approved: Option<Fingerprint>,
    deadline: Instant,
) -> Result<(client::Handle<Verifier>, Fingerprint), ReadError> {
    if Instant::now() >= deadline {
        return Err(ReadError::Deadline);
    }
    let mut config = client::Config {
        inactivity_timeout: Some(deadline.saturating_duration_since(Instant::now())),
        channel_buffer_size: 8,
        ..client::Config::default()
    };
    // Keep RSA with SHA-2. Do not negotiate the legacy ssh-rsa SHA-1 signature.
    config
        .preferred
        .key
        .to_mut()
        .retain(|key| !matches!(key, Algorithm::Rsa { hash: None }));
    let observed = Arc::new(OnceLock::new());
    let verifier = Verifier {
        approved,
        observed: Arc::clone(&observed),
    };
    let handle = client::connect(Arc::new(config), address, verifier).await?;
    Ok((handle, *observed.get().ok_or(ReadError::IdentityMismatch)?))
}

/// Return the SHA-256 digest of the signed SSH host key without requesting authentication.
pub(crate) async fn capture(
    address: SocketAddr,
    deadline: Instant,
) -> Result<Fingerprint, ReadError> {
    let (_, pin) = timeout_at(deadline, handshake(address, None, deadline))
        .await
        .map_err(|_| ReadError::Deadline)??;
    Ok(pin)
}

pub(crate) struct Session {
    handle: client::Handle<Verifier>,
    deadline: Instant,
}

pub(crate) async fn connect(
    target: &Target<'_>,
    credential: &Credential<'_>,
) -> Result<Session, ReadError> {
    connect_with(target, Login::Password(credential)).await
}

pub(crate) enum Login<'a> {
    Password(&'a Credential<'a>),
    #[cfg(feature = "bench")]
    Key(&'a str, Arc<russh::keys::PrivateKey>),
}

pub(crate) async fn connect_with(
    target: &Target<'_>,
    login: Login<'_>,
) -> Result<Session, ReadError> {
    let approved = target.approved_pin.ok_or(ReadError::IdentityMismatch)?;
    let deadline = target.deadline;
    timeout_at(deadline, async {
        let (mut handle, _) = handshake(target.address, Some(approved), deadline).await?;
        if Instant::now() >= deadline {
            return Err(ReadError::Deadline);
        }
        let auth = match login {
            Login::Password(credential) => {
                handle
                    .authenticate_password(credential.username, credential.password)
                    .await?
            }
            #[cfg(feature = "bench")]
            Login::Key(user, key) => {
                handle
                    .authenticate_publickey(
                        user,
                        russh::keys::PrivateKeyWithHashAlg::new(key, None),
                    )
                    .await?
            }
        };
        if !auth.success() {
            return Err(ReadError::Authentication);
        }
        Ok(Session { handle, deadline })
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

#[cfg(feature = "bench")]
pub(crate) fn distinct_users(reader: &str, candidate: &str) -> bool {
    !candidate.eq_ignore_ascii_case(reader)
        && [reader, candidate].iter().all(|name| {
            !name.is_empty()
                && name.len() <= 64
                && !name.eq_ignore_ascii_case("admin")
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
}

impl Session {
    pub(crate) async fn read(&mut self, command: &'static str) -> Result<String, ReadError> {
        if !READ_COMMANDS.contains(&command) {
            return Err(ReadError::InvalidResponse);
        }
        self.exec_read(command).await
    }

    #[cfg(feature = "bench")]
    pub(crate) async fn hex_baseline(&mut self) -> Result<[String; 4], ReadError> {
        Ok([
            self.exec_read("/system routerboard settings print").await?,
            self.exec_read("/system package print count-only").await?,
            self.exec_read("/system package print count-only where name=routeros")
                .await?,
            self.exec_read("/interface vlan print count-only where vlan-id=12 and running=yes")
                .await?,
        ])
    }

    #[cfg(feature = "bench")]
    pub(crate) async fn account_counts(
        &mut self,
        reader: &str,
        candidate: &str,
    ) -> Result<[String; 5], ReadError> {
        if !distinct_users(reader, candidate) {
            return Err(ReadError::InvalidResponse);
        }
        Ok([
            self.exec_read("/user print count-only").await?,
            self.exec_read("/user ssh-keys print count-only").await?,
            self.exec_read(&format!(r#"/user print count-only where name="{reader}""#))
                .await?,
            self.exec_read(&format!(
                r#"/user print count-only where name="{candidate}""#
            ))
            .await?,
            self.exec_read(&format!(
                r#"/user ssh-keys print count-only where user="{candidate}""#
            ))
            .await?,
        ])
    }

    #[cfg(feature = "bench")]
    pub(crate) async fn running_config(
        &mut self,
        marker: &str,
        interfaces: bool,
    ) -> Result<String, ReadError> {
        if !marker
            .strip_prefix("manager-end-")
            .is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(ReadError::InvalidResponse);
        }
        let command = if interfaces {
            "/interface export terse"
        } else {
            "/export terse"
        };
        self.exec_read(&format!(r#"{command}; :put "{marker}""#))
            .await
    }

    #[cfg(feature = "bench")]
    pub(crate) async fn chr_checks(
        &mut self,
        version: &str,
        staged: bool,
    ) -> Result<(), ReadError> {
        let read=self.exec_read(r#":put [/system resource get architecture-name]; :put [/system resource get free-hdd-space]; /system package print count-only; :put [/system package get [find name="routeros"] version]; /file print count-only where name~"npk"; /file print count-only where name="routeros-7.21.5-arm64.npk""#).await?;
        let lines = read
            .lines()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>();
        let count = if staged { "1" } else { "0" };
        if lines.len() != 6
            || lines[0] != "arm64"
            || !lines[1]
                .parse::<u64>()
                .is_ok_and(|free| free > if staged { 13_446_249 } else { 26_892_498 })
            || lines[2] != "1"
            || lines[3] != version
            || lines[4] != count
            || lines[5] != count
        {
            return Err(ReadError::IdentityMismatch);
        }
        Ok(())
    }

    #[cfg(feature = "bench")]
    pub(crate) async fn chr_sftp(&self) -> Result<russh_sftp::client::SftpSession, ReadError> {
        let channel = self.handle.channel_open_session().await?;
        channel.request_subsystem(true, "sftp").await?;
        russh_sftp::client::SftpSession::new(channel.into_stream())
            .await
            .map_err(|_| ReadError::Transport)
    }

    #[cfg(feature = "bench")]
    pub(crate) async fn chr_reboot(&mut self) -> Result<(), ReadError> {
        self.exec_read("/system reboot").await.map(drop)
    }

    async fn exec_read(&mut self, command: &str) -> Result<String, ReadError> {
        timeout_at(self.deadline, async {
            let mut channel = self.handle.channel_open_session().await?;
            channel.exec(true, command).await?;
            let mut stdout = Vec::new();
            let mut succeeded = false;
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Data { data } => {
                        if data.len() > MAX_OUTPUT - stdout.len() {
                            return Err(ReadError::ResponseTooLarge);
                        }
                        stdout.extend_from_slice(&data);
                    }
                    ChannelMsg::ExitStatus { exit_status: 0 } if !succeeded => succeeded = true,
                    ChannelMsg::Close if succeeded => {
                        return String::from_utf8(stdout).map_err(|_| ReadError::InvalidResponse);
                    }
                    ChannelMsg::Success | ChannelMsg::Eof | ChannelMsg::WindowAdjusted { .. } => {}
                    _ => return Err(ReadError::InvalidResponse),
                }
            }
            Err(ReadError::InvalidResponse)
        })
        .await
        .map_err(|_| ReadError::Deadline)?
    }
}
