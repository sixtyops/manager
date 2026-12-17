//! Loopback SSH server. Only counts cross the fake authentication boundary.

use std::{
    net::Ipv4Addr,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use russh::{
    Channel, ChannelId, SshId,
    keys::{PrivateKey, ssh_key::private::Ed25519Keypair},
    server::{self, Auth, ChannelOpenHandle, Msg},
};
use tokio::net::TcpListener;

use super::*;
use crate::read_contract::{ExpectedIdentity, Role};

#[derive(Clone, Default)]
pub(crate) struct Fake {
    pub(crate) logins: Arc<AtomicUsize>,
    pub(crate) key_logins: Arc<AtomicUsize>,
    commands: Arc<AtomicUsize>,
    reject: bool,
    hex_s: bool,
    version: Option<&'static str>,
}

impl server::Handler for Fake {
    type Error = russh::Error;

    fn auth_none(&mut self, _: &str) -> impl Future<Output = Result<Auth, Self::Error>> {
        self.logins.fetch_add(1, Ordering::Relaxed);
        ready(Ok(Auth::reject()))
    }

    fn auth_publickey(
        &mut self,
        user: &str,
        _: server::VerifiedPublicKey<'_>,
    ) -> impl Future<Output = Result<Auth, Self::Error>> {
        self.key_logins.fetch_add(1, Ordering::Relaxed);
        ready(Ok(if self.hex_s && user == "fixture-key" {
            Auth::Accept
        } else {
            Auth::reject()
        }))
    }

    fn auth_password(
        &mut self,
        _: &str,
        _: &str,
    ) -> impl Future<Output = Result<Auth, Self::Error>> {
        self.logins.fetch_add(1, Ordering::Relaxed);
        ready(Ok(if self.reject {
            Auth::reject()
        } else {
            Auth::Accept
        }))
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    fn exec_request(
        &mut self,
        channel: ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> impl Future<Output = Result<(), Self::Error>> {
        ready(self.respond(channel, command, session))
    }
}

impl Fake {
    pub(crate) fn routeros() -> Self {
        Self {
            version: Some("6.49.18 (long-term)"),
            ..Self::default()
        }
    }

    pub(crate) fn routeros_v7() -> Self {
        Self {
            version: Some("7.20 (stable)"),
            ..Self::default()
        }
    }

    pub(crate) fn hex_s() -> Self {
        Self {
            hex_s: true,
            ..Self::routeros_v7()
        }
    }

    fn respond(
        &self,
        channel: ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> Result<(), russh::Error> {
        if let Some(version) = self.version {
            if self.hex_s
                && let Some(marker) = std::str::from_utf8(command)
                    .ok()
                    .and_then(|s| s.strip_prefix("/export terse; :put \""))
                    .and_then(|s| s.strip_suffix('"'))
            {
                session.channel_success(channel)?;
                session.data(channel, format!("# 2026-12-17 by RouterOS 7.20.8\r\n/interface vlan add vlan-id=12 comment=private-marker\r\n{marker}\r\n").into_bytes())?;
                session.exit_status_request(channel, 0)?;
                session.eof(channel)?;
                session.close(channel)?;
                return Ok(());
            }
            let response = std::str::from_utf8(command)
                .ok()
                .and_then(|cmd| crate::mikrotik::ssh_fixture(cmd, self.hex_s));
            if let Some(body) = response {
                session.channel_success(channel)?;
                session.data(
                    channel,
                    body.replace("6.49.18 (long-term)", version).into_bytes(),
                )?;
                session.exit_status_request(channel, 0)?;
            } else {
                session.channel_failure(channel)?;
            }
            session.eof(channel)?;
            session.close(channel)?;
            return Ok(());
        }
        let call = self.commands.fetch_add(1, Ordering::Relaxed);
        session.channel_success(channel)?;
        match call {
            0 => session.data(channel, b"board-name: CHR".to_vec())?,
            1 => session.extended_data(channel, 1, b"diagnostic".to_vec())?,
            2 | 3 => session.data(channel, b"incomplete".to_vec())?,
            4 => session.data(channel, vec![0xff])?,
            _ => session.data(channel, vec![b'x'; 1_048_577])?,
        }
        if call != 2 {
            session.exit_status_request(channel, u32::from(call == 3))?;
        }
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }

    pub(crate) async fn serve(&self, banner: &'static str) -> (SocketAddr, Fingerprint) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).unwrap();
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&bytes));
        let pin = Sha256::digest(key.public_key().to_bytes().unwrap()).into();
        let config = Arc::new(server::Config {
            server_id: SshId::Standard(banner.into()),
            keys: vec![key],
            auth_rejection_time: Duration::ZERO,
            ..server::Config::default()
        });
        let fake = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = fake.clone();
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    if let Ok(connection) = server::run_stream(config, stream, handler).await {
                        let _ = connection.await;
                    }
                });
            }
        });
        (address, pin)
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

async fn login(
    address: SocketAddr,
    approved_pin: Option<Fingerprint>,
) -> Result<Session, ReadError> {
    let target = Target {
        address,
        approved_pin,
        deadline: deadline(),
        expected: &ExpectedIdentity {
            role: Role::Router,
            model: "CHR".into(),
            verified_serial: None,
        },
    };
    let value = getrandom::u64().unwrap().to_string();
    connect(
        &target,
        &Credential {
            username: &value,
            password: &value,
        },
    )
    .await
}

#[tokio::test]
async fn only_the_approved_router_can_receive_authentication() {
    let fake = Fake::default();
    let (address, pin) = fake.serve("SSH-2.0-ROSSSH").await;
    assert!(
        capture(address, deadline())
            .await
            .is_ok_and(|found| found == pin)
    );
    assert!(login(address, None).await.is_err());
    let mut changed = pin;
    changed[0] ^= 1;
    assert!(matches!(
        login(address, Some(changed)).await,
        Err(ReadError::CertificateChanged)
    ));
    let (other, other_pin) = fake.serve("SSH-2.0-OpenSSH_9.9 ROSSSH").await;
    assert!(capture(other, deadline()).await.is_err());
    assert!(login(other, Some(other_pin)).await.is_err());
    assert_eq!(fake.logins.load(Ordering::Relaxed), 0);
    let mut session = login(address, Some(pin)).await.unwrap();
    assert_eq!(fake.logins.load(Ordering::Relaxed), 1);
    assert!(
        session
            .read("/system resource print; /system resource print")
            .await
            .is_err()
    );
    assert_eq!(fake.commands.load(Ordering::Relaxed), 0);
    assert_eq!(
        session.read(READ_COMMANDS[0]).await.unwrap(),
        "board-name: CHR"
    );
}

#[tokio::test]
async fn failed_authentication_stops_after_one_attempt() {
    let fake = Fake {
        reject: true,
        ..Fake::default()
    };
    let (address, pin) = fake.serve("SSH-2.0-ROSSH").await;
    assert!(matches!(
        login(address, Some(pin)).await,
        Err(ReadError::Authentication)
    ));
    assert_eq!(fake.logins.load(Ordering::Relaxed), 1);
    assert_eq!(fake.commands.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn stderr_missing_or_failed_status_and_invalid_data_fail_closed() {
    let fake = Fake::default();
    fake.commands.store(1, Ordering::Relaxed);
    let (address, pin) = fake.serve("SSH-2.0-ROSSSH").await;
    for _ in 1..5 {
        let mut session = login(address, Some(pin)).await.unwrap();
        assert!(matches!(
            session.read(READ_COMMANDS[0]).await,
            Err(ReadError::InvalidResponse)
        ));
    }
    let mut session = login(address, Some(pin)).await.unwrap();
    assert!(matches!(
        session.read(READ_COMMANDS[0]).await,
        Err(ReadError::ResponseTooLarge)
    ));
}

#[tokio::test]
async fn stalled_identification_expires() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let until = Instant::now() + Duration::from_millis(30);
    assert!(matches!(
        capture(address, until).await,
        Err(ReadError::Deadline)
    ));
}
