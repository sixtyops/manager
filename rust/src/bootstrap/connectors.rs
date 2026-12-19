//! Construct and supervise optional integration connectors.

use std::future::Future;

use sqlx::SqlitePool;
use tokio::sync::{oneshot, watch};

use super::StartupError;
use crate::audit::AuditSinkStatus;
use crate::firmware::sources::{Feed, Feeds};
use crate::{
    recovery::SecretStore,
    secrets::{
        openbao::OpenBaoTransitSource,
        password::PasswordError,
        rotation::{ProfileFor, RotationError, RotationFence, RotationRequest},
    },
};

pub(crate) async fn stage_password_rotation(
    store: &SecretStore,
    request: &RotationRequest<'_>,
    profile_for: ProfileFor,
) -> Result<RotationFence, RotationError> {
    stage_selected_password_source(store, request, profile_for, |name| {
        match std::env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(PasswordError::InvalidInput),
        }
    })
    .await
}

async fn stage_selected_password_source(
    store: &SecretStore,
    request: &RotationRequest<'_>,
    profile_for: ProfileFor,
    setting: impl Fn(&str) -> Result<Option<String>, PasswordError>,
) -> Result<RotationFence, RotationError> {
    match password_source(store, setting)? {
        Some(source) => store.stage_with_source(request, profile_for, &source).await,
        None => store.stage_with_profile(request, profile_for).await,
    }
}

fn password_source(
    store: &SecretStore,
    setting: impl Fn(&str) -> Result<Option<String>, PasswordError>,
) -> Result<Option<OpenBaoTransitSource<'_>>, PasswordError> {
    let base_url = setting("MANAGER_OPENBAO_URL")?;
    let key_name = setting("MANAGER_OPENBAO_KEY_NAME")?;
    let key_version = setting("MANAGER_OPENBAO_KEY_VERSION")?;
    let pin = setting("MANAGER_OPENBAO_TLS_SHA256")?;
    match (base_url, key_name, key_version, pin) {
        (None, None, None, None) => Ok(None),
        (Some(url), Some(key), Some(version), Some(pin)) => {
            let version = version.parse().map_err(|_| PasswordError::InvalidInput)?;
            let pin = parse_pin(&pin)?;
            OpenBaoTransitSource::new(store, &url, &key, version, pin).map(Some)
        }
        _ => Err(PasswordError::InvalidInput),
    }
}

fn parse_pin(value: &str) -> Result<[u8; 32], PasswordError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(PasswordError::InvalidInput);
    }
    let mut pin = [0; 32];
    for (byte, pair) in pin.iter_mut().zip(value.as_bytes().as_chunks::<2>().0) {
        let pair = std::str::from_utf8(pair).map_err(|_| PasswordError::InvalidInput)?;
        *byte = u8::from_str_radix(pair, 16).map_err(|_| PasswordError::InvalidInput)?;
    }
    Ok(pin)
}

pub(crate) fn firmware_feeds() -> Feeds {
    Feeds::new(&[Feed::TACHYON_FEED, Feed::WAVE_FEED, Feed::CAMBIUM_FEED])
}

#[path = "../auth/syslog.rs"]
mod syslog;

pub(super) struct AuditSink(Option<(syslog::SyslogTarget, i64)>);

impl AuditSink {
    pub(super) async fn load(pool: &SqlitePool) -> Result<Self, StartupError> {
        let address = std::env::var("MANAGER_AUDIT_SYSLOG_ADDR").ok();
        Self::from_address(pool, address.as_deref()).await
    }

    async fn from_address(pool: &SqlitePool, address: Option<&str>) -> Result<Self, StartupError> {
        match address.map(syslog::SyslogTarget::parse) {
            Some(Ok(target)) => Ok(Self(Some((
                target,
                syslog::cursor(pool).await.map_err(StartupError::Connect)?,
            )))),
            Some(Err(_)) => {
                tracing::warn!("invalid MANAGER_AUDIT_SYSLOG_ADDR; audit forwarding disabled");
                Ok(Self(None))
            }
            None => Ok(Self(None)),
        }
    }

    pub(super) fn status(&self) -> AuditSinkStatus {
        if self.0.is_some() {
            AuditSinkStatus::Configured
        } else {
            AuditSinkStatus::Disabled
        }
    }

    pub(super) fn validate_firmware_worker_alert_target(
        &self,
        firmware_worker_enabled: bool,
    ) -> Result<(), StartupError> {
        if firmware_worker_enabled && !self.status().is_configured() {
            Err(StartupError::FirmwareWorkerAlertTargetRequired)
        } else {
            Ok(())
        }
    }

    pub(super) fn start(
        self,
        pool: SqlitePool,
    ) -> (
        watch::Sender<bool>,
        oneshot::Receiver<()>,
        impl Future<Output = ()>,
    ) {
        let (stop, shutdown) = watch::channel(false);
        let (done, drained) = oneshot::channel();
        let task = self.0.map(|(target, cursor)| {
            syslog::start_audit_syslog_forwarder(pool, target, shutdown, cursor)
        });
        let join = async {
            if let Some(task) = task
                && let Err(error) = task.await
            {
                tracing::error!(%error, "audit_syslog.task_failed");
            }
            let _ = done.send(());
        };
        (stop, drained, join)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, time::Duration};

    use super::*;
    use crate::bootstrap::storage::Database;

    async fn database() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let database = Database::open(&dir.path().join("manager.db"))
            .await
            .unwrap();
        (dir, database)
    }

    #[tokio::test]
    async fn unconfigured_password_source_uses_standalone_local() {
        use crate::secrets::rotation::tests as rotation;
        let (_root, store) = rotation::fixture().await;
        assert!(password_source(&store, |_| Ok(None)).unwrap().is_none());
        stage_selected_password_source(&store, &rotation::request(2), rotation::PROVEN, |_| {
            Ok(None)
        })
        .await
        .unwrap();
        let source: String = sqlx::query_scalar("SELECT source FROM password_rotations")
            .fetch_one(&store.database)
            .await
            .unwrap();
        assert_eq!(source, "local");
    }

    #[tokio::test]
    async fn configured_password_source_selects_transit_and_rejects_partial_config() {
        use crate::secrets::{
            password::{PasswordSource, SourceKind},
            rotation::tests as rotation,
        };
        let (_root, store) = rotation::fixture().await;
        let pin = "ab".repeat(32);
        let settings = |name: &str| {
            Ok(Some(
                match name {
                    "MANAGER_OPENBAO_URL" => "https://127.0.0.1:8200",
                    "MANAGER_OPENBAO_KEY_NAME" => "kdf-admin",
                    "MANAGER_OPENBAO_KEY_VERSION" => "3",
                    "MANAGER_OPENBAO_TLS_SHA256" => &pin,
                    _ => unreachable!(),
                }
                .to_owned(),
            ))
        };
        let source = password_source(&store, settings).unwrap().unwrap();
        let key = source.key();
        assert_eq!(key.kind, SourceKind::OpenBaoTransit);
        assert_eq!(key.seed_id, Some("kdf-admin"));
        assert_eq!(key.key_version, 3);
        // A missing verified token fails after allocation and before any network call.
        assert!(matches!(
            stage_selected_password_source(
                &store,
                &rotation::request(2),
                rotation::PROVEN,
                settings
            )
            .await,
            Err(RotationError::Password(PasswordError::Unavailable))
        ));
        let source: String = sqlx::query_scalar("SELECT source FROM password_kdf_versions")
            .fetch_one(&store.database)
            .await
            .unwrap();
        assert_eq!(source, "openbao_transit");
        assert!(matches!(
            password_source(&store, |name| Ok(
                (name == "MANAGER_OPENBAO_URL").then(|| "https://127.0.0.1:8200".to_owned())
            )),
            Err(PasswordError::InvalidInput)
        ));
    }

    #[tokio::test]
    async fn disabled_sink_has_no_external_alert_target() {
        let (_dir, db) = database().await;
        let sink = AuditSink::from_address(db.pool(), None).await.unwrap();
        assert_eq!(sink.status(), AuditSinkStatus::Disabled);
        assert!(sink.validate_firmware_worker_alert_target(false).is_ok());
        assert!(matches!(
            sink.validate_firmware_worker_alert_target(true),
            Err(StartupError::FirmwareWorkerAlertTargetRequired)
        ));
    }

    #[tokio::test]
    async fn valid_sink_satisfies_firmware_worker_alert_gate() {
        let (_dir, db) = database().await;
        for address in ["udp://192.0.2.10:514", "tcp://[2001:db8::1]:514"] {
            let sink = AuditSink::from_address(db.pool(), Some(address))
                .await
                .unwrap();
            assert_eq!(sink.status(), AuditSinkStatus::Configured);
            assert!(sink.validate_firmware_worker_alert_target(true).is_ok());
        }
    }

    #[tokio::test]
    async fn audit_sink_forwards_committed_event_and_drains() {
        let (_dir, db) = database().await;
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = format!("udp://{}", socket.local_addr().unwrap());
        let sink = AuditSink::from_address(db.pool(), Some(&address))
            .await
            .unwrap();
        let (stop, drained, join) = sink.start(db.pool().clone());
        sqlx::query("INSERT INTO audit_events(request_id,action) VALUES ('req','security.test')")
            .execute(db.pool())
            .await
            .unwrap();
        let mut buffer = [0; 1024];
        let (size, _) = tokio::time::timeout(Duration::from_secs(3), socket.recv_from(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert!(
            std::str::from_utf8(&buffer[..size])
                .unwrap()
                .contains("action=\"security.test\"")
        );
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), join)
            .await
            .unwrap();
        drained.await.unwrap();
        assert_eq!(syslog::cursor(db.pool()).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn malformed_sink_fails_firmware_worker_alert_gate() {
        let (_dir, db) = database().await;
        for address in ["", "udp://collector.example:514", "http://192.0.2.10:514"] {
            let sink = AuditSink::from_address(db.pool(), Some(address))
                .await
                .unwrap();
            assert_eq!(sink.status(), AuditSinkStatus::Disabled);
            assert!(sink.validate_firmware_worker_alert_target(false).is_ok());
            assert!(matches!(
                sink.validate_firmware_worker_alert_target(true),
                Err(StartupError::FirmwareWorkerAlertTargetRequired)
            ));
        }
    }
}
