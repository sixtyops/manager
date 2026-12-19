//! Construct and supervise optional integration connectors.

use std::future::Future;

use sqlx::SqlitePool;
use tokio::sync::{oneshot, watch};

use super::StartupError;

#[path = "../auth/syslog.rs"]
mod syslog;

/// Whether an external audit sink has validated startup configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AuditSinkStatus {
    Disabled,
    Configured,
}

impl AuditSinkStatus {
    pub(crate) fn is_configured(self) -> bool {
        self == Self::Configured
    }
}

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
