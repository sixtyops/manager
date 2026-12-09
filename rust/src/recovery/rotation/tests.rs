use std::{fs, path::Path, process::Command, time::Duration};

use super::*;
use crate::recovery::tests::{MARKER, allow_audit, database, reject_audit};

const REPLACEMENT: &[u8] = b"rotation-test-replacement";

async fn open(path: &Path) -> SecretStore {
    SecretStore::open(
        database(&path.join("manager.db")).await,
        path.join("keys"),
        path.join("backups"),
    )
    .await
    .unwrap()
}

async fn seed(store: &SecretStore, admin: &Admin) {
    let key = store.setup(false).await.unwrap();
    store.verify(&key, admin).await.unwrap();
    for value in [b"retired".as_slice(), MARKER] {
        let version = store.stage_secret("radio", value).await.unwrap();
        store.verify_secret("radio", version).await.unwrap();
    }
    store.stage_secret("radio", REPLACEMENT).await.unwrap();
}

async fn rotation_audits(store: &SecretStore) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events WHERE action = 'recovery.rotation_completed'",
    )
    .fetch_one(&store.database)
    .await
    .unwrap()
}

#[tokio::test]
async fn abrupt_exit_during_rotation_preserves_the_committed_generation() {
    for (phase, generation) in [("before-commit", 1), ("after-commit", 2)] {
        let root = tempfile::tempdir().unwrap();
        let store = open(root.path()).await;
        let admin = Admin::for_test();
        seed(&store, &admin).await;
        store.database.close().await;

        let outcome = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recovery::rotation::tests::exit_during_rotation"])
            .env("MANAGER_ROTATION_TEST_PATH", root.path())
            .env("MANAGER_ROTATION_TEST_PHASE", phase)
            .output()
            .unwrap();
        assert_eq!(outcome.status.code(), Some(81));
        assert_eq!(fs::read_dir(root.path().join("keys")).unwrap().count(), 2);

        let reopened = open(root.path()).await;
        assert_eq!(fs::read_dir(&reopened.key_dir).unwrap().count(), 1);
        for (requested, expected) in [(None, MARKER), (Some(3), REPLACEMENT)] {
            assert!(
                reopened
                    .secret_for_device("radio", requested)
                    .await
                    .unwrap()
                    .as_slice()
                    == expected
            );
        }
        let generations: Vec<i64> =
            sqlx::query_scalar("SELECT generation FROM secret_versions ORDER BY version")
                .fetch_all(&reopened.database)
                .await
                .unwrap();
        assert_eq!(generations, [generation; 3]);
        assert_eq!(rotation_audits(&reopened).await, generation - 1);

        let result = reopened.rotate_recovery(7, &admin).await.unwrap();
        assert_eq!(result.generation, 2);
        assert!(result.recovery_key.is_some());
        let replay = reopened.rotate_recovery(7, &admin).await.unwrap();
        assert_eq!(replay.recovery_key, result.recovery_key);
        assert_eq!(rotation_audits(&reopened).await, 1);
    }
}

#[tokio::test]
async fn exit_during_rotation() {
    let Some(path) = std::env::var_os("MANAGER_ROTATION_TEST_PATH") else {
        return;
    };
    let store = open(Path::new(&path)).await;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let row = recovery_row(&mut tx).await.unwrap().unwrap();
    store
        .prepare_rotation(&mut tx, &row, 7, &Admin::for_test())
        .await
        .unwrap();
    if std::env::var("MANAGER_ROTATION_TEST_PHASE").unwrap() == "after-commit" {
        tx.commit().await.unwrap();
    }
    std::process::exit(81);
}

#[tokio::test]
async fn rotation_keeps_snapshot_readers_online_and_retires_the_old_slot() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    seed(&store, &admin).await;

    reject_audit(&store.database).await;
    assert!(store.rotate_recovery(7, &admin).await.is_err());
    assert_eq!(rotation_audits(&store).await, 0);
    allow_audit(&store.database).await;

    let reader = store.key_slot_readers.read().await;
    let mut snapshot = store.database.begin().await.unwrap();
    let old_row = recovery_row(&mut snapshot).await.unwrap().unwrap();
    let rotate = tokio::spawn({
        let store = store.clone();
        let admin = admin.clone();
        async move { store.rotate_recovery(7, &admin).await }
    });

    tokio::time::timeout(Duration::from_secs(5), async {
        while rotation_audits(&store).await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(!rotate.is_finished());
    let keyring = store.service_keyring(&old_row).await.unwrap();
    let token: String =
        sqlx::query_scalar("SELECT ciphertext FROM secret_versions WHERE version = 2")
            .fetch_one(&mut *snapshot)
            .await
            .unwrap();
    assert!(Zeroizing::new(keyring.decrypt(&token).unwrap()).ends_with(MARKER));
    drop(reader);
    rotate.await.unwrap().unwrap();
    assert!(!store.key_dir.join(&old_row.key_slot).exists());
    assert!(
        store
            .secret_for_device("radio", None)
            .await
            .unwrap()
            .as_slice()
            == MARKER
    );
    store.rotate_recovery(8, &admin).await.unwrap();
    let replay = store.rotate_recovery(7, &admin).await.unwrap();
    assert_eq!(replay.generation, 2);
    assert!(replay.recovery_key.is_none());
    assert_eq!(rotation_audits(&store).await, 2);
}

#[tokio::test]
async fn secret_replacement_commits_once_and_keeps_the_verified_version_until_proof() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    seed(&store, &admin).await;

    reject_audit(&store.database).await;
    assert!(
        store
            .stage_secret_for_admin("radio", REPLACEMENT, Some(3), &admin)
            .await
            .is_err()
    );
    assert!(
        store
            .secret_for_device("radio", Some(3))
            .await
            .unwrap()
            .as_slice()
            == REPLACEMENT
    );
    allow_audit(&store.database).await;
    for _ in 0..2 {
        let version = store
            .stage_secret_for_admin("radio", REPLACEMENT, Some(3), &admin)
            .await
            .unwrap();
        assert_eq!(version, 4);
    }
    let audit: Vec<(String, String)> = sqlx::query_as(
        "SELECT actor, target FROM audit_events WHERE action = 'secret.rotation_staged'",
    )
    .fetch_all(&store.database)
    .await
    .unwrap();
    assert_eq!(audit, [("test-admin".to_owned(), "radio:4".to_owned())]);

    store.database.close().await;
    let store = open(root.path()).await;
    assert!(
        store
            .secret_for_device("radio", None)
            .await
            .unwrap()
            .as_slice()
            == MARKER
    );
    assert!(
        store
            .secret_for_device("radio", Some(4))
            .await
            .unwrap()
            .as_slice()
            == REPLACEMENT
    );
    assert!(matches!(
        store.verify_secret("radio", 3).await,
        Err(StoreError::Unavailable)
    ));
    store.verify_secret("radio", 4).await.unwrap();
    assert!(
        store
            .secret_for_device("radio", None)
            .await
            .unwrap()
            .as_slice()
            == REPLACEMENT
    );
}
