use std::{sync::Arc, time::Duration};

use reqwest::Client;
use rustls::{ClientConfig, RootCertStore, pki_types::CertificateDer, pki_types::pem::PemObject};
use sqlx::SqliteConnection;
use tokio::sync::RwLock;
use url::Url;
use zeroize::Zeroizing;

use super::Backups;
use crate::auth;

const STALE_BACKUP_AFTER_MS: i64 = 36 * 60 * 60 * 1_000;
const FAILURE_THRESHOLD: i64 = 2;

pub(super) async fn record_failure(
    conn: &mut SqliteConnection,
    device_id: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO config_backup_alerts (device_id, failures) VALUES (?, 1)
         ON CONFLICT(device_id) DO UPDATE SET failures = min(failures + 1, ?)",
    )
    .bind(device_id)
    .bind(FAILURE_THRESHOLD)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Incident {
    device_id: i64,
    last_success_at: Option<i64>,
    stale: bool,
}

struct ClaimedIncident {
    incident: Incident,
    webhook: Option<Zeroizing<String>>,
}

impl Incident {
    fn action(&self) -> &'static str {
        if self.stale {
            "backup.stale"
        } else {
            "backup.repeated_failure"
        }
    }

    fn log(&self) {
        let Self {
            device_id,
            last_success_at,
            stale,
        } = *self;
        if stale {
            tracing::error!(name: "backup.stale", device_id, last_success_at, "backup.stale");
        } else {
            tracing::error!(name: "backup.repeated_failure", device_id, "backup.repeated_failure");
        }
    }

    fn slack_text(&self) -> String {
        let reason = if self.stale {
            "More than 36 hours have passed since device approval or the last successful config backup."
                .to_owned()
        } else {
            format!("{FAILURE_THRESHOLD} consecutive config backups failed.")
        };
        format!("Tachyon device {}. {reason}", self.device_id)
    }
}

impl Backups {
    pub(super) async fn report_backup_alerts(
        &self,
        gate: &RwLock<()>,
        now: i64,
    ) -> sqlx::Result<()> {
        let mut sender = None;
        let mut cursor = 0;
        loop {
            let Ok(permit) = gate.try_read() else {
                return Ok(());
            };
            let claim = self.claim_backup_alert(cursor, now).await?;
            drop(permit);

            let Some(ClaimedIncident { incident, webhook }) = claim else {
                return Ok(());
            };
            cursor = incident.device_id;
            incident.log();
            if let Some(webhook) = webhook
                && !send_slack(&mut sender, &webhook, &incident).await
            {
                tracing::warn!(device_id = incident.device_id, "backup.slack_send_failed");
            }
        }
    }

    async fn claim_backup_alert(
        &self,
        cursor: i64,
        now: i64,
    ) -> sqlx::Result<Option<ClaimedIncident>> {
        let cutoff = now.saturating_sub(STALE_BACKUP_AFTER_MS);
        let mut tx = self.store.database.begin_with("BEGIN IMMEDIATE").await?;
        let incident = sqlx::query_as::<_, Incident>(super::backup_sql(
            "SELECT d.id AS device_id, b.last_success_at,
                    coalesce(b.last_success_at < ?2, s.state = 'verified'
                        AND d.pending_fingerprint IS NULL AND d.pinned_fingerprint IS NOT NULL
                        AND length(d.verified_serial) > 0 AND d.pin_approved_at <= ?3, 0) AS stale
             FROM devices d
             LEFT JOIN config_backup_status b ON b.device_id = d.id
             LEFT JOIN config_backup_alerts a ON a.device_id = d.id
             LEFT JOIN secret_versions s ON s.secret_id = d.secret_id AND s.version = d.secret_version
             WHERE d.id > ?1 AND d.vendor = 'tachyon' COLLATE NOCASE AND ",
            "d.",
            " AND coalesce(a.alerted, 0) = 0 AND (stale OR a.failures >= ?4)
             ORDER BY d.id LIMIT 1",
        ))
        .bind(cursor)
        .bind(cutoff)
        .bind(cutoff.saturating_sub(1).div_euclid(1_000))
        .bind(FAILURE_THRESHOLD)
        .fetch_optional(&mut *tx)
        .await?;
        let claim = if let Some(incident) = incident {
            let webhook = auth::slack_webhook(&mut tx).await?;
            // Claim before sending because Slack can accept the request before the connection fails.
            sqlx::query(
                "INSERT INTO config_backup_alerts (device_id, alerted) VALUES (?, 1)
                 ON CONFLICT(device_id) DO UPDATE SET alerted = 1",
            )
            .bind(incident.device_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO audit_events (actor, request_id, action, target)
                 VALUES ('system:backup-scheduler', 'backup.alert.' || lower(hex(randomblob(16))), ?, ?)",
            )
            .bind(incident.action())
            .bind(incident.device_id.to_string())
            .execute(&mut *tx)
            .await?;
            Some(ClaimedIncident { incident, webhook })
        } else {
            None
        };
        tx.commit().await?;
        Ok(claim)
    }
}

struct SlackSender {
    client: Client,
}

impl SlackSender {
    #[expect(deprecated, reason = "Use the ring provider for the static build.")]
    async fn open(url: &Url) -> Option<Self> {
        let mut roots = RootCertStore::empty();
        if url.scheme() == "https" {
            let bundle = match tokio::fs::read("/etc/ssl/certs/ca-certificates.crt").await {
                Ok(bundle) => bundle,
                Err(_) => tokio::fs::read("/etc/ssl/cert.pem").await.ok()?,
            };
            roots.add_parsable_certificates(
                CertificateDer::pem_slice_iter(&bundle).filter_map(Result::ok),
            );
            if roots.is_empty() {
                return None;
            }
        }
        let tls =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .ok()?
                .with_root_certificates(roots)
                .with_no_client_auth();
        let client = Client::builder()
            .use_preconfigured_tls(tls)
            .https_only(url.scheme() == "https")
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(5))
            .build()
            .ok()?;
        Some(Self { client })
    }

    async fn send(&self, url: Url, incident: &Incident) -> bool {
        self.client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::json!({"text": incident.slack_text()}).to_string())
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }
}

async fn send_slack(sender: &mut Option<SlackSender>, secret: &str, incident: &Incident) -> bool {
    let Some(url) = slack_url(secret) else {
        return false;
    };
    if sender.is_none() {
        *sender = SlackSender::open(&url).await;
    }
    let Some(sender) = sender else {
        return false;
    };
    sender.send(url, incident).await
}

fn slack_url(secret: &str) -> Option<Url> {
    #[cfg(test)]
    if let Ok(url) = Url::parse(secret)
        && url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
    {
        return Some(url);
    }
    auth::parse_slack_webhook(secret)
}

#[cfg(test)]
mod tests {
    use super::slack_url;

    #[test]
    fn sender_accepts_both_slack_hosts_and_rejects_other_hosts() {
        assert!(slack_url("https://hooks.slack.com/services/test").is_some());
        assert!(slack_url("https://hooks.slack-gov.com/services/test").is_some());
        assert!(slack_url("https://example.invalid/services/test").is_none());
    }
}
