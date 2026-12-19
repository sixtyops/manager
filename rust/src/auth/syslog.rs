use std::{net::SocketAddr, time::Duration};

use sqlx::{Row, SqlitePool};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpStream, UdpSocket},
    sync::watch,
};

#[derive(Clone, Debug)]
pub(crate) enum SyslogTarget {
    Udp(SocketAddr),
    Tcp(SocketAddr),
}

impl SyslogTarget {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        let (scheme, rest) = value
            .split_once("://")
            .ok_or("expected udp://host:port or tcp://host:port")?;
        let addr: SocketAddr = rest
            .parse()
            .map_err(|_| "syslog address must be a numeric host:port")?;
        match scheme {
            "udp" => Ok(Self::Udp(addr)),
            "tcp" => Ok(Self::Tcp(addr)),
            _ => Err("syslog scheme must be udp or tcp".into()),
        }
    }
}

pub(crate) fn syslog_severity(action: &str) -> u8 {
    if action.starts_with("security.")
        || matches!(
            action,
            "firmware.worker.alert" | "firmware.worker.weather_unavailable"
        )
    {
        2
    } else {
        6
    }
}
const CURSOR: &str = "audit_syslog_last_sent_id";
const TCP_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn cursor(pool: &SqlitePool) -> sqlx::Result<i64> {
    let value: String = sqlx::query_scalar(
        "INSERT INTO settings(key,value) VALUES (?, (SELECT COALESCE(MAX(id),0) FROM audit_events))
         ON CONFLICT(key) DO UPDATE SET value=settings.value RETURNING value",
    )
    .bind(CURSOR)
    .fetch_one(pool)
    .await?;
    value
        .parse::<i64>()
        .ok()
        .filter(|id| *id >= 0)
        .ok_or_else(|| sqlx::Error::Protocol("Invalid audit syslog cursor".into()))
}

pub(crate) fn start_audit_syslog_forwarder(
    pool: SqlitePool,
    target: SyslogTarget,
    mut shutdown: watch::Receiver<bool>,
    mut last_sent_id: i64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut udp = None;
        let mut backoff = Backoff::default();
        loop {
            let rows = tokio::select! {
                () = shutdown_signal(&mut shutdown) => break,
                rows = sqlx::query("SELECT id,actor,action,target,request_id,CASE WHEN json_valid(detail_json) THEN json_type(detail_json,'$.dev_bench_key')='true' ELSE 0 END AS dev_bench_key FROM audit_events WHERE id > ? ORDER BY id ASC LIMIT 64")
                    .bind(last_sent_id).fetch_all(&pool) => if let Ok(rows) = rows { rows } else {
                        tracing::warn!("audit syslog poll failed");
                        if wait_backoff(&mut backoff, &mut shutdown).await { break; }
                        continue;
                    }
            };
            if rows.is_empty() {
                if tokio::select! { () = shutdown_signal(&mut shutdown) => true, () = tokio::time::sleep(Duration::from_secs(1)) => false }
                {
                    break;
                }
                continue;
            }
            for row in rows {
                let id: i64 = row.get("id");
                let actor: Option<String> = row.get("actor");
                let action: String = row.get("action");
                let target_value: Option<String> = row.get("target");
                let request_id: String = row.get("request_id");
                let bench = if row.get::<Option<bool>, _>("dev_bench_key") == Some(true) {
                    " dev_bench_key=\"true\""
                } else {
                    ""
                };
                let severity = syslog_severity(&action);
                let sd = format!(
                    "[manager@32473 event_id=\"{id}\" actor=\"{}\" action=\"{}\" target=\"{}\" request_id=\"{}\"{bench}]",
                    sd_escape(actor.as_deref().unwrap_or("-")),
                    sd_escape(&action),
                    sd_escape(target_value.as_deref().unwrap_or("-")),
                    sd_escape(&request_id)
                );
                let line = format!(
                    "<{}>1 - manager audit - - {} {}\n",
                    128 + severity,
                    sd,
                    escape_controls(&action)
                );
                if *shutdown.borrow() {
                    return;
                }
                if let Err(error) = send(&target, &mut udp, line.as_bytes()).await {
                    tracing::warn!(event_id = id, %error, "audit syslog send failed");
                    if wait_backoff(&mut backoff, &mut shutdown).await {
                        return;
                    }
                    break;
                }
                // Retry the checkpoint without sending the same alert again.
                while let Err(error) = sqlx::query(
                    "INSERT INTO settings(key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value"
                ).bind(CURSOR).bind(id.to_string()).execute(&pool).await {
                    tracing::warn!(event_id = id, %error, "audit syslog checkpoint failed");
                    if wait_backoff(&mut backoff, &mut shutdown).await {
                        return;
                    }
                }
                last_sent_id = id;
                backoff.reset();
            }
        }
    })
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Backoff {
    seconds: u64,
}

impl Backoff {
    fn next(&mut self) -> Duration {
        let next = if self.seconds == 0 {
            1
        } else {
            (self.seconds * 2).min(30)
        };
        self.seconds = next;
        Duration::from_secs(next)
    }

    fn reset(&mut self) {
        self.seconds = 0;
    }
}

async fn shutdown_signal(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() && shutdown.changed().await.is_ok() {}
}

async fn wait_backoff(backoff: &mut Backoff, shutdown: &mut watch::Receiver<bool>) -> bool {
    let delay = backoff.next();
    tokio::select! { () = shutdown_signal(shutdown) => true, () = tokio::time::sleep(delay) => false }
}

fn sd_escape(s: &str) -> String {
    escape_controls(s)
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(']', "\\]")
}

fn escape_controls(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

async fn send(
    target: &SyslogTarget,
    udp: &mut Option<UdpSocket>,
    bytes: &[u8],
) -> std::io::Result<()> {
    match target {
        SyslogTarget::Udp(addr) => {
            let socket = match udp {
                Some(socket) => socket,
                None => udp.insert(
                    UdpSocket::bind(if addr.is_ipv4() {
                        "0.0.0.0:0"
                    } else {
                        "[::]:0"
                    })
                    .await?,
                ),
            };
            socket.send_to(bytes, addr).await.map(|_| ())
        }
        SyslogTarget::Tcp(addr) => {
            let mut stream = tokio::time::timeout(TCP_TIMEOUT, TcpStream::connect(addr)).await??;
            tokio::time::timeout(TCP_TIMEOUT, stream.write_all(bytes)).await?
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn structured_data_escapes_controls_and_reserved_characters() {
        assert_eq!(
            sd_escape("line\n\u{1b}\u{85}\"]"),
            r#"line\\n\\u{1b}\\u{85}\"\]"#
        );
    }

    #[tokio::test]
    async fn first_boot_skips_history_and_restart_sends_only_pending_rfc5424_events() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let db = crate::bootstrap::storage::Database::open(&dir.path().join("manager.db"))
            .await
            .unwrap();
        sqlx::query("INSERT INTO audit_events(actor,request_id,action,target) VALUES ('alice','req-1','security.test','target-1')").execute(db.pool()).await.unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = SyslogTarget::Udp(socket.local_addr().unwrap());
        for id in [2, 3] {
            if id == 3 {
                insert_event(db.pool()).await;
            }
            let initial = cursor(db.pool()).await.unwrap();
            assert_eq!(initial, id - 1);
            let (stop, receiver) = watch::channel(false);
            let task =
                start_audit_syslog_forwarder(db.pool().clone(), target.clone(), receiver, initial);
            if id == 2 {
                insert_event(db.pool()).await;
            }
            let mut buf = [0_u8; 2048];
            let (n, _) = tokio::time::timeout(Duration::from_secs(3), socket.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let msg = std::str::from_utf8(&buf[..n]).unwrap();
            assert!(msg.starts_with("<130>1 "));
            assert!(msg.contains(&format!("event_id=\"{id}\"")));
            assert!(msg.contains("action=\"security.test\""));
            stop.send_replace(true);
            task.await.unwrap();
            assert_eq!(cursor(db.pool()).await.unwrap(), id);
            assert_eq!(
                socket.try_recv(&mut buf).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    async fn insert_event(pool: &SqlitePool) {
        sqlx::query("INSERT INTO audit_events(request_id,action) VALUES ('req','security.test')")
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stalled_tcp_peer_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = SyslogTarget::Tcp(listener.local_addr().unwrap());
        let bytes = vec![0; 16 * 1024 * 1024];
        let mut udp = None;
        let (_peer, result) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(listener.accept(), send(&target, &mut udp, &bytes))
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn firmware_worker_alert_is_critical() {
        assert_eq!(syslog_severity("firmware.worker.alert"), 2);
        assert_eq!(syslog_severity("firmware.worker.weather_unavailable"), 2);
    }

    #[test]
    fn security_events_are_critical() {
        assert_eq!(syslog_severity("security.example"), 2);
    }

    #[test]
    fn firmware_worker_rollout_completed_is_informational() {
        assert_eq!(syslog_severity("firmware.worker.rollout_completed"), 6);
    }
}
#[test]
fn backoff_doubles_to_thirty_seconds_and_resets() {
    let mut backoff = Backoff::default();
    let delays: Vec<_> = (0..8).map(|_| backoff.next().as_secs()).collect();
    assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30, 30]);
    backoff.reset();
    assert_eq!(backoff.next(), Duration::from_secs(1));
}
