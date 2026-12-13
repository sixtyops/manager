use std::{net::SocketAddr, time::Duration};

use sqlx::{Row, SqlitePool};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpStream, UdpSocket},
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

pub(crate) fn start_audit_syslog_forwarder(pool: SqlitePool, target: SyslogTarget) {
    tokio::spawn(async move {
        let mut last_sent_id = 0_i64;
        loop {
            let Ok(rows) = sqlx::query("SELECT id,actor,action,target,request_id FROM audit_events WHERE id > ? ORDER BY id ASC LIMIT 64")
                .bind(last_sent_id).fetch_all(&pool).await else {
                tracing::warn!("audit syslog poll failed");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            if rows.is_empty() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            for row in rows {
                let id: i64 = row.get("id");
                let actor: Option<String> = row.get("actor");
                let action: String = row.get("action");
                let target_value: Option<String> = row.get("target");
                let request_id: String = row.get("request_id");
                let severity = if action.starts_with("security.") {
                    2
                } else {
                    6
                };
                let sd = format!(
                    "[manager@32473 event_id=\"{id}\" actor=\"{}\" action=\"{}\" target=\"{}\" request_id=\"{}\"]",
                    sd_escape(actor.as_deref().unwrap_or("-")),
                    sd_escape(&action),
                    sd_escape(target_value.as_deref().unwrap_or("-")),
                    sd_escape(&request_id)
                );
                let line = format!(
                    "<{}>1 - manager audit - - {} {}\n",
                    128 + severity,
                    sd,
                    action
                );
                if send(&target, line.as_bytes()).await.is_err() {
                    tracing::warn!(event_id = id, "audit syslog send failed");
                    break;
                }
                last_sent_id = id;
            }
        }
    });
}

fn sd_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(']', "\\]")
}
async fn send(target: &SyslogTarget, bytes: &[u8]) -> std::io::Result<()> {
    match target {
        SyslogTarget::Udp(addr) => UdpSocket::bind("0.0.0.0:0")
            .await?
            .send_to(bytes, addr)
            .await
            .map(|_| ()),
        SyslogTarget::Tcp(addr) => {
            let mut stream = TcpStream::connect(addr).await?;
            stream.write_all(bytes).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[tokio::test]
    async fn sends_committed_audit_row_as_rfc5424() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let db = crate::bootstrap::storage::Database::open(&dir.path().join("manager.db"))
            .await
            .unwrap();
        sqlx::query("INSERT INTO audit_events(actor,request_id,action,target) VALUES ('alice','req-1','security.test','target-1')").execute(db.pool()).await.unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.set_broadcast(false).unwrap();
        let addr = socket.local_addr().unwrap();
        start_audit_syslog_forwarder(db.pool().clone(), SyslogTarget::Udp(addr));
        let mut buf = [0_u8; 2048];
        let (n, _) = tokio::time::timeout(Duration::from_secs(3), socket.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let msg = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(msg.starts_with("<130>1 "));
        assert!(msg.contains("event_id=\"1\""));
        assert!(msg.contains("action=\"security.test\""));
    }
}
