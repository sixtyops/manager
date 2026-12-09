use std::{env, fs, path::Path, process::Command};

use argon2::{Argon2, PasswordHasher, password_hash::SaltString};

use crate::bootstrap::storage::Database;

use super::*;

pub(super) fn checkpoint(phase: &str) {
    if env::var("MANAGER_TEST_RESTORE_EXIT").is_ok_and(|exit| exit == phase) {
        std::process::exit(73);
    }
}

async fn open(root: &Path) -> SecretStore {
    let database = Database::open(&root.join("data/manager.db")).await.unwrap();
    SecretStore::open(
        database.pool().clone(),
        root.join("keys"),
        root.join("backups"),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn restore_exit_child() {
    let Some(root) = env::var_os("MANAGER_TEST_RESTORE_ROOT") else {
        return;
    };
    let store = open(Path::new(&root)).await;
    let row = recovery_row(&mut store.database.acquire().await.unwrap())
        .await
        .unwrap()
        .unwrap();
    let key = files::read_slot(&store.key_dir, &row.key_slot)
        .await
        .unwrap();
    store
        .activate(11, 12, Some(key), &Admin::for_test())
        .await
        .unwrap();
}

#[tokio::test]
async fn abrupt_restore_exit_reopens_the_committed_slot() {
    for (phase, restored) in [("slot", false), ("commit", true)] {
        let root = tempfile::tempdir().unwrap();
        let store = open(root.path()).await;
        let admin = Admin::for_test();
        let key = store.setup(false).await.unwrap();
        store.verify(&key, &admin).await.unwrap();
        let salt = SaltString::encode_b64(&[7; 16]).unwrap();
        let hash = Argon2::default()
            .hash_password(b"fixture-password", &salt)
            .unwrap()
            .to_string();
        sqlx::query(
            "INSERT INTO users (username, password_hash, role) VALUES ('admin', ?, 'admin')",
        )
        .bind(hash)
        .execute(&store.database)
        .await
        .unwrap();
        store
            .stage_secret("radio", b"fixture-secret")
            .await
            .unwrap();
        store.verify_secret("radio", 1).await.unwrap();
        store.export(11, admin.clone()).await.unwrap();
        store.rotate_recovery(5, &admin).await.unwrap();
        let old_slot = sqlx::query_scalar::<_, String>("SELECT key_slot FROM recovery_keyring")
            .fetch_one(&store.database)
            .await
            .unwrap();
        store.database.close().await;

        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", "recovery::activation::tests::restore_exit_child"])
            .env("MANAGER_TEST_RESTORE_ROOT", root.path())
            .env("MANAGER_TEST_RESTORE_EXIT", phase)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(73), "{output:?}");
        assert_eq!(fs::read_dir(&store.key_dir).unwrap().count(), 2);

        let reopened = open(root.path()).await;
        let row = recovery_row(&mut reopened.database.acquire().await.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.generation, if restored { 1 } else { 2 });
        assert_eq!(row.key_slot == old_slot, !restored);
        assert_eq!(reopened.last_restore().await.unwrap().is_some(), restored);
        assert_eq!(fs::read_dir(&reopened.key_dir).unwrap().count(), 1);
        assert!(reopened.secret_for_device("radio", None).await.is_ok());
    }
}
