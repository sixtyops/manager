use std::{fs, path::Path, process::Command, sync::Arc, time::Duration};

use tokio::{sync::Barrier, time::timeout};

use super::*;
use crate::{
    bootstrap::storage::Database,
    recovery::tests::{MARKER, reject_audit},
};

const PENDING: &[u8] = b"rotation-test-pending";
const WAIT: Duration = Duration::from_secs(5);

async fn open(path: &Path) -> SecretStore {
    let database = Database::open(&path.join("data/manager.db")).await.unwrap();
    SecretStore::open(
        database.pool().clone(),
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
    store.stage_secret("radio", PENDING).await.unwrap();
}

async fn assert_device_reads(store: &SecretStore) {
    for (requested, expected) in [(None, MARKER), (Some(3), PENDING)] {
        let value = timeout(WAIT, store.secret_for_device("radio", requested))
            .await
            .unwrap()
            .unwrap();
        assert!(value.as_slice() == expected);
    }
}

async fn generations(store: &SecretStore) -> Vec<i64> {
    sqlx::query_scalar("SELECT generation FROM secret_versions ORDER BY version")
        .fetch_all(&store.database)
        .await
        .unwrap()
}

async fn rotation_audits(store: &SecretStore) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_events WHERE action = 'recovery.rotation_completed'",
    )
    .fetch_one(&store.database)
    .await
    .unwrap()
}

fn only_slot(store: &SecretStore) -> std::path::PathBuf {
    let mut slots = fs::read_dir(&store.key_dir).unwrap();
    let slot = slots.next().unwrap().unwrap().path();
    assert!(slots.next().is_none());
    slot
}

#[tokio::test]
async fn abrupt_exit_during_rotation_preserves_the_committed_generation() {
    for (phase, generation) in [("before-commit", 1), ("after-commit", 2)] {
        let root = tempfile::tempdir().unwrap();
        let store = open(root.path()).await;
        let admin = Admin::for_test();
        seed(&store, &admin).await;
        let slot = only_slot(&store);
        store.database.close().await;

        let outcome = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recovery::rotation::tests::exit_during_rotation"])
            .env("MANAGER_ROTATION_TEST_PATH", root.path())
            .env("MANAGER_ROTATION_TEST_PHASE", phase)
            .output()
            .unwrap();
        assert_eq!(outcome.status.code(), Some(81));
        assert_eq!(only_slot(&store), slot);

        let reopened = open(root.path()).await;
        assert_device_reads(&reopened).await;
        assert_eq!(generations(&reopened).await, [generation; 3]);
        assert_eq!(rotation_audits(&reopened).await, generation - 1);

        for _ in 0..2 {
            let result = reopened.rotate_recovery(7, &admin).await.unwrap();
            assert_eq!(result.generation, 2);
        }
        reopened.rotate_recovery(8, &admin).await.unwrap();
        let replay = reopened.rotate_recovery(7, &admin).await.unwrap();
        assert_eq!(replay.generation, 2);
        assert_eq!(rotation_audits(&reopened).await, 2);
        assert_eq!(only_slot(&reopened), slot);
    }
}

#[tokio::test]
async fn exit_during_rotation() {
    let Some(path) = std::env::var_os("MANAGER_ROTATION_TEST_PATH") else {
        return;
    };
    let mut store = open(Path::new(&path)).await;
    let admin = Admin::for_test();
    if std::env::var("MANAGER_ROTATION_TEST_PHASE").unwrap() == "before-commit" {
        let pause = Arc::new(Barrier::new(2));
        store.rotation_pause = Some(pause.clone());
        tokio::select! {
            result = store.rotate_recovery(7, &admin) => panic!("Rotation returned early: {:?}", result.err()),
            reached = timeout(WAIT, pause.wait()) => {
                reached.unwrap();
                std::process::exit(81);
            }
        }
    }
    store.rotate_recovery(7, &admin).await.unwrap();
    std::process::exit(81);
}

#[tokio::test]
async fn device_reads_complete_before_rotation_can_commit() {
    let root = tempfile::tempdir().unwrap();
    let mut store = open(root.path()).await;
    let admin = Admin::for_test();
    seed(&store, &admin).await;
    let pause = Arc::new(Barrier::new(2));
    store.rotation_pause = Some(pause.clone());

    let probe = async {
        pause.wait().await;
        assert_device_reads(&store).await;
        assert_eq!(generations(&store).await, [1; 3]);
        pause.wait().await;
    };
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(store.rotate_recovery(7, &admin), probe)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().generation, 2);
    assert_device_reads(&store).await;
    assert_eq!(generations(&store).await, [2; 3]);
}

#[tokio::test]
async fn rotation_rolls_back_if_the_audit_fails() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path()).await;
    let admin = Admin::for_test();
    seed(&store, &admin).await;
    reject_audit(&store.database).await;

    assert!(store.rotate_recovery(7, &admin).await.is_err());
    assert_eq!(store.current_rotation_id().await.unwrap(), None);
    assert_eq!(rotation_audits(&store).await, 0);
    assert_eq!(generations(&store).await, [1; 3]);
    assert_device_reads(&store).await;
}
