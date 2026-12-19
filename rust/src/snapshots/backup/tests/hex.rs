use super::*;
use crate::ssh::tests::Fake;
use std::sync::atomic::Ordering;

const KEY: &str = "backup:1:1:hex-access-test";

async fn router() -> (tempfile::TempDir, sqlx::SqlitePool, Backups, Fake, IpAddr) {
    let (dir, pool, mut backups) = fixture().await;
    let fake = Fake::hex_s();
    let (address, pin) = fake.serve("SSH-2.0-ROSSSH").await;
    backups.access = Some(access::Scope {
        address,
        candidate: "fixture-key".into(),
    });
    let version = backups
        .store
        .stage_secret(
            "fixture-ssh",
            br#"{"username":"fixture","password":"fixture-secret"}"#,
        )
        .await
        .unwrap();
    backups
        .store
        .verify_secret("fixture-ssh", version)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE devices SET vendor='mikrotik', role='router', model='E60iUGS',pin_transport='ssh',
        pinned_fingerprint=?,pin_approved_at=unixepoch(),pin_approved_by='fixture',
        verified_serial='FixtureHex01',secret_id='fixture-ssh',secret_version=? WHERE id=1",
    )
    .bind(pin.as_slice())
    .bind(version)
    .execute(&pool)
    .await
    .unwrap();
    (dir, pool, backups, fake, address.ip())
}

#[tokio::test]
async fn access_snapshot_survives_two_reads_without_claiming_full_backup() {
    let (_dir, pool, backups, fake, ip) = router().await;
    let gate = Arc::new(RwLock::new(()));
    let permit = Arc::new(gate.read_owned().await);
    backups
        .clone()
        .start(ip, 1, "fixture".into(), KEY.into(), permit)
        .await
        .unwrap();
    backups.drain().await;
    let BackupStatus::Finished(result) = backups.status(KEY).await.unwrap() else {
        unreachable!()
    };
    assert!(matches!(
        serde_json::from_str::<BackupOutcome>(&result).unwrap(),
        BackupOutcome::Saved(_)
    ));
    assert_eq!(fake.logins.load(Ordering::Relaxed), 2);
    let mut tx = pool.begin().await.unwrap();
    let configs = backups
        .store
        .latest_configs_in_tx(&mut tx, &[1])
        .await
        .unwrap();
    let config = &configs[&1].1;
    assert_eq!(config["restorable"], false);
    assert!(!config.to_string().contains("private-marker"));
    let (generation, keys) = backups.store.verified_keyring(&mut tx).await.unwrap();
    let row: crate::snapshots::Row = sqlx::query_as(
        "SELECT id, device_id, captured_at, schema_version, config_hash, generation, ciphertext FROM config_snapshots WHERE device_id=1"
    ).fetch_one(&mut *tx).await.unwrap();
    let payload = row.decrypt(generation, &keys).unwrap();
    assert!(
        payload
            .private_export
            .is_some_and(|raw| raw.contains("private-marker"))
    );
    assert_eq!(config["access"]["candidate_keys"], 0);
    assert!(!config.to_string().contains("fixture"));
    let cipher: String =
        sqlx::query_scalar("SELECT ciphertext FROM config_snapshots WHERE device_id=1")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert!(!cipher.is_empty() && !cipher.contains("candidate_keys"));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM config_backup_status")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let mut invalid = config["access"].as_object().unwrap().clone();
    invalid.insert("_private".into(), json!("fixture"));
    invalid.insert("password".into(), json!("fixture-secret"));
    assert!(matches!(
        access::save(&backups.store, &mut tx, 1, 100, invalid).await,
        Err(SnapshotError::Unsupported)
    ));
    for field in ["candidate_accounts", "candidate_keys"] {
        let mut occupied = config["access"].as_object().unwrap().clone();
        occupied.insert("_private".into(), json!("fixture"));
        occupied.insert(field.into(), json!(1));
        assert!(matches!(
            access::save(&backups.store, &mut tx, 1, 100, occupied).await,
            Err(SnapshotError::Unsupported)
        ));
    }
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn access_refuses_tls_changed_keys_and_unknown_serials() {
    let (_dir, pool, backups, fake, ip) = router().await;
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        backups
            .select_target(&mut conn, ip, "backup:1:0:daily-1")
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query("UPDATE devices SET pin_transport='tls'")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert!(
        backups
            .select_target(&mut conn, ip, KEY)
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query("UPDATE devices SET pin_transport='ssh', verified_serial=NULL")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert!(
        backups
            .select_target(&mut conn, ip, KEY)
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query(
        "UPDATE devices SET verified_serial='FixtureHex01',pinned_fingerprint=zeroblob(32)",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    let device = backups
        .select_target(&mut conn, ip, KEY)
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    assert!(
        backups
            .read(ip, &device, Instant::now() + READ_BUDGET, KEY)
            .await
            .is_err()
    );
    assert_eq!(fake.logins.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn wrong_serial_stops_before_snapshot() {
    let (_dir, pool, backups, fake, ip) = router().await;
    sqlx::query("UPDATE devices SET verified_serial='DifferentSerial'")
        .execute(&pool)
        .await
        .unwrap();
    let permit = Arc::new(Arc::new(RwLock::new(())).read_owned().await);
    backups
        .clone()
        .start(ip, 1, "fixture".into(), KEY.into(), permit)
        .await
        .unwrap();
    backups.drain().await;
    let BackupStatus::Finished(result) = backups.status(KEY).await.unwrap() else {
        unreachable!()
    };
    assert!(matches!(
        serde_json::from_str::<BackupOutcome>(&result).unwrap(),
        BackupOutcome::Failed { .. }
    ));
    assert_eq!(fake.logins.load(Ordering::Relaxed), 1);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM config_snapshots")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}
