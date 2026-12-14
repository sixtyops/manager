use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use serde_json::Value;
use tokio::time::Instant;

use crate::{
    admission::{ClaimWriter, clock},
    config_jobs::health::{Evidence, EvidenceSource, GateInput, Roster, Stamped},
    config_jobs::runner::{BoxFut, ReconcileOutcome, StageExecutor, WriteOutcome},
    firmware::leases::pending_firmware_recovery,
    queue::{DispatchFence, Lease, Queue},
    read_contract::{Credential, ExpectedIdentity, ReadOutcome, Role, Target},
    recovery::SecretStore,
    tachyon::{read_config, write::SafeFields},
};

pub(crate) struct TachyonExecutor {
    pool: sqlx::SqlitePool,
    queue: Arc<Queue<ClaimWriter>>,
    store: SecretStore,
}

impl TachyonExecutor {
    pub(crate) fn new(
        pool: sqlx::SqlitePool,
        queue: Arc<Queue<ClaimWriter>>,
        store: SecretStore,
    ) -> Self {
        Self { pool, queue, store }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep the read-only reconciliation and its terminal audit transaction together"
    )]
    async fn reconcile_attempt(&self, job_id: i64, attempt_id: i64) -> ReconcileOutcome {
        let row = sqlx::query_as::<
            _,
            (
                i64,
                String,
                String,
                Option<String>,
                Option<Vec<u8>>,
                String,
                i64,
                String,
            ),
        >(concat!(
            "SELECT w.target_id, d.ip, d.model, d.verified_serial, d.pinned_fingerprint,
                    d.secret_id, d.secret_version, a.intent_json
             FROM config_write_attempts w
             JOIN config_job_admission a ON a.job_id = w.job_id
             JOIN devices d ON d.id = w.target_id
             WHERE w.id = ? AND w.job_id = ? AND w.outcome IS NULL
               AND d.vendor = 'tachyon' COLLATE NOCASE AND d.role = 'ap'
                   AND NOT ",
            pending_firmware_recovery!("d.id")
        ))
        .bind(attempt_id)
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await;
        let Ok(Some((target_id, ip, model, serial, pin, secret_id, secret_version, intent))) = row
        else {
            return self.stored_outcome(attempt_id).await;
        };
        let (Some(serial), Some(pin), Ok(ip)) = (
            serial,
            pin.and_then(|bytes| <[u8; 32]>::try_from(bytes).ok()),
            ip.parse::<IpAddr>(),
        ) else {
            return ReconcileOutcome::StillUnknown { attempt_id };
        };
        let Ok(secret) = self
            .store
            .secret_for_poll(&secret_id, secret_version, false)
            .await
        else {
            return ReconcileOutcome::StillUnknown { attempt_id };
        };
        let Ok(connection) = serde_json::from_slice::<Value>(&secret) else {
            return ReconcileOutcome::StillUnknown { attempt_id };
        };
        let (Some(username), Some(password)) = (
            connection.get("username").and_then(Value::as_str),
            connection.get("password").and_then(Value::as_str),
        ) else {
            return ReconcileOutcome::StillUnknown { attempt_id };
        };
        let Ok(envelope) = serde_json::from_str::<Value>(&intent) else {
            return ReconcileOutcome::StillUnknown { attempt_id };
        };
        let desired = envelope
            .pointer("/draft/standard")
            .or_else(|| envelope.pointer("/draft/template/fields"));
        let Some(desired) = desired else {
            return ReconcileOutcome::StillUnknown { attempt_id };
        };
        let expected = ExpectedIdentity {
            model,
            role: Role::Ap,
            verified_serial: Some(serial),
        };
        let target = Target {
            address: SocketAddr::new(ip, 443),
            approved_pin: Some(pin),
            expected: &expected,
            deadline: Instant::now() + std::time::Duration::from_secs(30),
        };
        let Ok(export) = read_config(target, &Credential { username, password }).await else {
            return ReconcileOutcome::StillUnknown { attempt_id };
        };
        let export = Value::Object(export);
        let mut matched = true;
        for field in ["ntp", "syslog", "snmp"] {
            let Some(value) = desired.get(field) else {
                continue;
            };
            let actual = match field {
                "ntp" => export.pointer("/services/ntp/servers/0"),
                "syslog" => export.pointer("/services/remote_syslog/server"),
                "snmp" => export.pointer("/services/snmp/v2/ro/community"),
                _ => None,
            };
            let field_matches = if field == "snmp" {
                let Some(secret) = value.get("secret") else {
                    matched = false;
                    continue;
                };
                let (Some(id), Some(version)) = (
                    secret.get("id").and_then(Value::as_str),
                    secret.get("version").and_then(Value::as_i64),
                ) else {
                    matched = false;
                    continue;
                };
                let Ok(bytes) = self.store.secret_for_poll(id, version, false).await else {
                    matched = false;
                    continue;
                };
                let expected = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .and_then(|secret| {
                        secret
                            .get("password")
                            .and_then(Value::as_str)
                            .or_else(|| secret.as_str())
                            .map(str::to_owned)
                    });
                expected
                    .is_some_and(|secret| actual.and_then(Value::as_str) == Some(secret.as_str()))
            } else {
                actual == Some(value)
            };
            matched &= field_matches;
        }
        let result = if matched { "succeeded" } else { "failed" };
        let Ok(mut tx) = self.pool.begin_with("BEGIN IMMEDIATE").await else {
            return ReconcileOutcome::StillUnknown { attempt_id };
        };
        let updated = sqlx::query(
            "UPDATE config_write_attempts SET finished_at = ?, outcome = ?
             WHERE id = ? AND job_id = ? AND outcome IS NULL",
        )
        .bind(crate::admission::clock().utc_ms)
        .bind(result)
        .bind(attempt_id)
        .bind(job_id)
        .execute(&mut *tx)
        .await;
        if !matches!(updated, Ok(result) if result.rows_affected() == 1) {
            return self.stored_outcome(attempt_id).await;
        }
        if sqlx::query(
            "UPDATE config_job_admission SET dispatch_target_id = NULL, dispatch_audit_id = NULL,
             dispatch_window_start_date = NULL, dispatch_window_cutoff_at = NULL WHERE job_id = ?",
        )
        .bind(job_id)
        .execute(&mut *tx)
        .await
        .is_err()
            || sqlx::query("UPDATE queue_jobs SET state = ?, updated_at = ? WHERE id = ?")
                .bind(if matched { "done" } else { "failed" })
                .bind(crate::admission::clock().utc_ms)
                .bind(job_id)
                .execute(&mut *tx)
                .await
                .is_err()
            || crate::admission::audit::record_attempt(
                &mut tx,
                job_id,
                target_id,
                Some((attempt_id, result, false)),
            )
            .await
            .is_err()
        {
            return ReconcileOutcome::StillUnknown { attempt_id };
        }
        if tx.commit().await.is_err() {
            return self.stored_outcome(attempt_id).await;
        }
        if matched {
            ReconcileOutcome::Verified { attempt_id }
        } else {
            ReconcileOutcome::Failed { attempt_id }
        }
    }

    async fn stored_outcome(&self, attempt_id: i64) -> ReconcileOutcome {
        let outcome = sqlx::query_scalar::<_, Option<String>>(
            "SELECT outcome FROM config_write_attempts WHERE id = ?",
        )
        .bind(attempt_id)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten()
        .flatten();
        match outcome.as_deref() {
            Some("succeeded") => ReconcileOutcome::Verified { attempt_id },
            Some("no_effect") => ReconcileOutcome::NoEffect { attempt_id },
            Some("failed") => ReconcileOutcome::Failed { attempt_id },
            _ => ReconcileOutcome::StillUnknown { attempt_id },
        }
    }

    async fn execute(&self, lease: &Lease, job_id: i64, targets: &[i64]) -> WriteOutcome {
        let Some(target_id) = targets.first().copied().filter(|_| targets.len() == 1) else {
            return WriteOutcome::Failed { attempt_id: 0 };
        };
        let result = self.execute_target(lease, job_id, target_id).await;
        let attempt = sqlx::query_as::<_, (i64, Option<String>)>(
            "SELECT id, outcome FROM config_write_attempts WHERE job_id = ? AND target_id = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(job_id)
        .bind(target_id)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();
        match attempt {
            Some((attempt_id, Some(outcome))) if outcome == "succeeded" && result => {
                WriteOutcome::Verified { attempt_id }
            }
            Some((attempt_id, None)) => WriteOutcome::Uncertain { attempt_id },
            Some((attempt_id, _)) => WriteOutcome::Failed { attempt_id },
            None => WriteOutcome::Failed { attempt_id: 0 },
        }
    }

    async fn observe_live(
        &self,
        _job_id: i64,
        targets: &[i64],
        stage_started_at_ms: i64,
        expected_roster: Option<Vec<String>>,
        readback_verified: Option<bool>,
    ) -> Option<GateInput> {
        let now_ms = crate::admission::clock().utc_ms;
        let mut evidence = Vec::new();
        let observed = async {
            let target_id = targets.first().copied().filter(|_| targets.len() == 1)?;
            let row = sqlx::query_as::<_, (String, String, Option<String>, Option<Vec<u8>>, String, i64)>(
                concat!("SELECT d.ip, d.model, d.verified_serial, d.pinned_fingerprint, d.secret_id, d.secret_version
                 FROM devices d WHERE d.id = ? AND d.vendor = 'tachyon' COLLATE NOCASE AND d.role = 'ap'
                   AND NOT ", pending_firmware_recovery!("d.id")),
            )
            .bind(target_id)
            .fetch_optional(&self.pool)
            .await
            .ok()??;
            let (ip, model, serial, pin, secret_id, secret_version) = row;
            let (serial, pin, ip) = (
                serial?,
                pin.and_then(|pin| <[u8; 32]>::try_from(pin).ok())?,
                ip.parse::<IpAddr>().ok()?,
            );
            let secret = self
                .store
                .secret_for_poll(&secret_id, secret_version, false)
                .await
                .ok()?;
            let connection: Value = serde_json::from_slice(&secret).ok()?;
            let (username, password) = (
                connection.get("username")?.as_str()?,
                connection.get("password")?.as_str()?,
            );
            let expected = ExpectedIdentity {
                model,
                role: Role::Ap,
                verified_serial: Some(serial),
            };
            let target = Target {
                address: SocketAddr::new(ip, 443),
                approved_pin: Some(pin),
                expected: &expected,
                deadline: Instant::now() + std::time::Duration::from_secs(60),
            };
            match crate::tachyon::poll(target, &Credential { username, password }).await {
                Ok(ReadOutcome::Verified { identity, .. }) => {
                    let peers = identity.peers.map(|peers| {
                        let mut returned = peers.into_iter().map(|peer| peer.mac).collect::<Vec<_>>();
                        returned.sort_unstable();
                        returned.dedup();
                        returned
                    });
                    Some(peers)
                }
                Ok(ReadOutcome::TrustPending(_)) | Err(_) => None,
            }
        }
        .await;
        evidence.push(Evidence::Upstream(Stamped {
            source: EvidenceSource::UpstreamProbe,
            observed_at_ms: now_ms,
            value: observed.is_some(),
        }));
        if let Some(Some(returned)) = observed {
            let expected = expected_roster.unwrap_or_else(|| returned.clone());
            let completed_at_ms = expected
                .iter()
                .all(|peer| returned.contains(peer))
                .then_some(now_ms);
            evidence.push(Evidence::CpeRoster(Stamped {
                source: EvidenceSource::RosterObservation,
                observed_at_ms: now_ms,
                value: Roster {
                    expected,
                    returned,
                    completed_at_ms,
                },
            }));
        }
        if let Some(value) = readback_verified {
            evidence.push(Evidence::ManagementReadback(Stamped {
                source: EvidenceSource::ExecutorReadback,
                observed_at_ms: now_ms,
                value,
            }));
        }
        Some(GateInput {
            now_ms,
            stage_started_at_ms,
            evidence,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep one target's approved credential and write flow explicit"
    )]
    async fn execute_target(&self, lease: &Lease, job_id: i64, target_id: i64) -> bool {
        let row = sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                Option<String>,
                Option<Vec<u8>>,
                String,
                i64,
                String,
                Vec<u8>,
            ),
        >(concat!(
            "SELECT d.ip, d.model, d.firmware_version, d.verified_serial, d.pinned_fingerprint,
                    d.secret_id, d.secret_version, a.intent_json, a.intent_digest
             FROM devices d JOIN config_job_admission a ON a.job_id = ?
             WHERE d.id = ? AND d.vendor = 'tachyon' COLLATE NOCASE AND d.role = 'ap'
                   AND NOT ",
            pending_firmware_recovery!("d.id")
        ))
        .bind(job_id)
        .bind(target_id)
        .fetch_optional(&self.pool)
        .await;
        let Ok(Some((ip, model, firmware, serial, pin, secret_id, secret_version, intent, digest))) =
            row
        else {
            return false;
        };
        let (Some(serial), Some(pin), Ok(ip)) = (
            serial,
            pin.and_then(|pin| <[u8; 32]>::try_from(pin).ok()),
            ip.parse::<IpAddr>(),
        ) else {
            return false;
        };
        let Ok(connection_bytes) = self
            .store
            .secret_for_poll(&secret_id, secret_version, false)
            .await
        else {
            return false;
        };
        let Ok(connection): Result<Value, _> = serde_json::from_slice(&connection_bytes) else {
            return false;
        };
        let (Some(username), Some(password)) = (
            connection.get("username").and_then(Value::as_str),
            connection.get("password").and_then(Value::as_str),
        ) else {
            return false;
        };
        let Ok(envelope) = serde_json::from_str::<Value>(&intent) else {
            return false;
        };
        let Some(values) = envelope
            .pointer("/draft/standard")
            .or_else(|| envelope.pointer("/draft/template/fields"))
            .and_then(Value::as_object)
        else {
            return false;
        };
        let ntp = values.get("ntp").and_then(Value::as_str).map(String::from);
        let syslog = values
            .get("syslog")
            .and_then(Value::as_str)
            .map(String::from);
        let snmp = values
            .get("snmp")
            .and_then(|field| field.get("secret"))
            .and_then(|secret| {
                Some((
                    secret.get("id")?.as_str()?,
                    secret.get("version")?.as_i64()?,
                ))
            });
        let mut community = None;
        if let Some((id, version)) = snmp {
            let Ok(secret) = self.store.secret_for_poll(id, version, false).await else {
                return false;
            };
            let decoded = serde_json::from_slice::<Value>(&secret)
                .ok()
                .and_then(|value| {
                    value
                        .get("password")
                        .and_then(Value::as_str)
                        .or_else(|| value.as_str())
                        .map(String::from)
                });
            let value = decoded.or_else(|| String::from_utf8(secret.to_vec()).ok());
            let Some(value) = value else {
                return false;
            };
            community = Some(value);
        }
        if ntp.is_none() {
            return false;
        }
        let fields = SafeFields {
            ntp,
            syslog,
            snmp_community: community,
        };
        let expected = ExpectedIdentity {
            model,
            role: Role::Ap,
            verified_serial: Some(serial),
        };
        let target = Target {
            address: SocketAddr::new(ip, 443),
            approved_pin: Some(pin),
            expected: &expected,
            deadline: Instant::now() + std::time::Duration::from_secs(120),
        };
        let parent = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT parent_device_id FROM devices WHERE id = ?",
        )
        .bind(target_id)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten()
        .flatten();
        let ap_id = parent.unwrap_or(target_id);
        let Ok(epoch) = self.queue.restore_epoch().await else {
            return false;
        };
        let fence = DispatchFence {
            ap_id,
            intent_digest: &digest,
            restore_epoch: epoch,
        };
        let credential = Credential { username, password };
        let result = self
            .queue
            .execute_tachyon_config_checked(
                &self.store,
                lease,
                target_id,
                &fence,
                &target,
                &credential,
                &firmware,
                &fields,
                clock,
                |operation, error| {
                    if let Some(error) = error {
                        tracing::debug!(operation, %error, "config_worker.device_operation_failed");
                    }
                },
                |_, _| true,
            )
            .await;
        matches!(result, Ok(true))
    }
}

impl StageExecutor for TachyonExecutor {
    fn observe<'a>(
        &'a self,
        job_id: i64,
        targets: &'a [i64],
        stage_started_at_ms: i64,
        expected_roster: Option<Vec<String>>,
        readback_verified: Option<bool>,
    ) -> BoxFut<'a, Option<GateInput>> {
        Box::pin(self.observe_live(
            job_id,
            targets,
            stage_started_at_ms,
            expected_roster,
            readback_verified,
        ))
    }
    fn outstanding_apply_attempt(&self, job_id: i64) -> BoxFut<'_, Option<i64>> {
        Box::pin(async move {
            sqlx::query_scalar(
                "SELECT id FROM config_write_attempts WHERE job_id = ? ORDER BY id DESC LIMIT 1",
            )
            .bind(job_id)
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten()
        })
    }
    fn outstanding_rollback_attempt(&self, _job_id: i64) -> BoxFut<'_, Option<i64>> {
        Box::pin(async { None })
    }
    fn apply(&self, _job_id: i64, _targets: &[i64]) -> BoxFut<'_, WriteOutcome> {
        Box::pin(async { WriteOutcome::Failed { attempt_id: 0 } })
    }
    fn apply_with_lease<'a>(
        &'a self,
        lease: &'a Lease,
        job_id: i64,
        targets: &'a [i64],
    ) -> BoxFut<'a, WriteOutcome> {
        Box::pin(self.execute(lease, job_id, targets))
    }
    fn rollback(
        &self,
        _job_id: i64,
        _targets: &[i64],
        _snapshot_ref: Option<&str>,
    ) -> BoxFut<'_, WriteOutcome> {
        Box::pin(async { WriteOutcome::Failed { attempt_id: 0 } })
    }
    fn reconcile(&self, job_id: i64, attempt_id: i64) -> BoxFut<'_, ReconcileOutcome> {
        Box::pin(self.reconcile_attempt(job_id, attempt_id))
    }
}
