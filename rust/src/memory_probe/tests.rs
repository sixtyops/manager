use std::{os::unix::fs::PermissionsExt, path::PathBuf};

use serde_json::json;
use tokio::net::UnixListener;

use super::*;

const EXPORT: &str = include_str!("../../../tests/fixtures/tachyon/management_zone_dhcp.json");

fn private_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    root
}

fn export(address: &str) -> Vec<u8> {
    let mut export: Value = serde_json::from_str(EXPORT).unwrap();
    export["system"] = json!({"name": address, "users": [{"username": "u", "password": address}]});
    export["services"] = json!({"snmp": {"enabled": true}});
    serde_json::to_vec(&export).unwrap()
}

/// Serve fixtures as the controller does. Drop the first `drops` device requests.
fn serve(root: &Path, mut drops: u32, broken: Option<&'static str>) -> PathBuf {
    let path = root.join("fixture.sock");
    let listener = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut address = String::new();
            stream.read_to_string(&mut address).await.unwrap();
            let body = if address == "ready" {
                READY.to_vec()
            } else if broken == Some(address.as_str()) {
                b"{}".to_vec()
            } else if drops > 0 {
                drops -= 1;
                continue;
            } else {
                export(&address)
            };
            // The workload can stop early, so ignore a closed peer.
            let _ = stream.write_all(&body).await;
        }
    });
    path
}

#[tokio::test]
async fn stores_one_snapshot_per_device_in_the_wal() {
    let root = private_root();
    let socket = serve(root.path(), 2, None);
    let store = store_configs(root.path(), &socket, 3).await.unwrap();

    let saved: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT device_id, count(*) FROM config_snapshots GROUP BY device_id ORDER BY device_id",
    )
    .fetch_all(&store.database)
    .await
    .unwrap();
    assert_eq!(saved, [(1, 1), (2, 1), (3, 1)]);

    // Ignore the WAL: the main file holds the devices but no snapshot.
    let base = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(root.path().join("bench.db"))
            .read_only(true)
            .immutable(true),
    )
    .await
    .unwrap();
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM devices), (SELECT count(*) FROM config_snapshots)",
    )
    .fetch_one(&base)
    .await
    .unwrap();
    assert_eq!(counts, (3, 0));

    let key = root.path().join("bench.key");
    let mode = std::fs::metadata(&key).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(std::fs::read(&key).unwrap().len(), 44);
}

#[tokio::test]
async fn stops_when_a_device_request_never_succeeds() {
    let root = private_root();
    let socket = serve(root.path(), u32::MAX, None);
    let result = store_configs(root.path(), &socket, 1).await;
    assert!(matches!(result, Err(MemoryProbeError::Fixture)));
}

#[tokio::test]
async fn stops_on_an_incomplete_export() {
    let root = private_root();
    let socket = serve(root.path(), 0, Some("192.0.2.2"));
    let result = store_configs(root.path(), &socket, 3).await;
    assert!(matches!(
        result,
        Err(MemoryProbeError::Snapshot(SnapshotError::Unsupported))
    ));
}
