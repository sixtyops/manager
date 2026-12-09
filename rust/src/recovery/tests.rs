use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

use sqlx::{Connection, migrate::Migrator, sqlite::SqliteConnectOptions};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;

use super::*;

const MARKER: &[u8] = b"module-test-secret-marker";
static MIGRATIONS: Migrator = sqlx::migrate!();

struct TestAudit(bool);

impl Audit for TestAudit {
    async fn record(
        &self,
        connection: &mut SqliteConnection,
        event: AuditEvent,
    ) -> Result<(), sqlx::Error> {
        let action = match event {
            AuditEvent::KeyVerified { .. } => "recovery.key_verified",
            AuditEvent::BackupReady { .. } => "backup.ready",
        };
        sqlx::query("INSERT INTO test_audit VALUES (?)")
            .bind(action)
            .execute(connection)
            .await?;
        if self.0 {
            return Err(sqlx::Error::RowNotFound);
        }
        Ok(())
    }
}

async fn database(path: &Path) -> SqlitePool {
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    MIGRATIONS.run(&pool).await.unwrap();
    sqlx::query("CREATE TABLE IF NOT EXISTS test_audit (action TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    pool
}

async fn open(root: &TempDir, pool: SqlitePool) -> Result<SecretStore, StoreError> {
    SecretStore::open(pool, root.path().join("keys"), root.path().join("backups")).await
}

#[tokio::test]
async fn verification_gates_writes_and_setup_reset_cannot_replace_verified_key() {
    let root = tempfile::tempdir().unwrap();
    let store = open(&root, database(&root.path().join("manager.db")).await)
        .await
        .unwrap();
    assert_eq!(store.status().await.unwrap(), RecoveryStatus::Unconfigured);
    let abandoned = store.setup(false).await.unwrap();
    assert_eq!(store.status().await.unwrap(), RecoveryStatus::Unverified);
    assert!(matches!(
        store.stage_secret("radio", MARKER).await,
        Err(StoreError::Unverified)
    ));
    assert!(matches!(
        store.export(1, TestAudit(false)).await,
        Err(StoreError::Unverified)
    ));
    assert!(matches!(
        store.setup(false).await,
        Err(StoreError::AlreadyConfigured)
    ));

    let only_slot = || {
        let mut slots = fs::read_dir(&store.key_dir).unwrap();
        let slot = slots.next().unwrap().unwrap().path();
        assert!(slots.next().is_none());
        slot
    };
    let old_slot = only_slot();
    sqlx::query(
        "CREATE TRIGGER reject_reset BEFORE UPDATE ON recovery_keyring
         BEGIN SELECT RAISE(ABORT, 'test write failure'); END",
    )
    .execute(&store.database)
    .await
    .unwrap();
    assert!(matches!(
        store.setup(true).await,
        Err(StoreError::Database(_))
    ));
    assert_eq!(only_slot(), old_slot);
    sqlx::query("DROP TRIGGER reject_reset")
        .execute(&store.database)
        .await
        .unwrap();
    let key = store.setup(true).await.unwrap();
    assert_ne!(only_slot(), old_slot);
    for wrong in ["", abandoned.as_str()] {
        assert!(matches!(
            store.verify(wrong, &TestAudit(false)).await,
            Err(StoreError::Authentication)
        ));
    }
    assert!(store.verify(&key, &TestAudit(true)).await.is_err());
    assert_eq!(store.status().await.unwrap(), RecoveryStatus::Unverified);

    for _ in 0..2 {
        store.verify(&key, &TestAudit(false)).await.unwrap();
    }
    assert_eq!(store.status().await.unwrap(), RecoveryStatus::Verified);
    assert!(matches!(
        store.setup(true).await,
        Err(StoreError::AlreadyConfigured)
    ));
    let audit_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM test_audit")
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(audit_count, 1);
}

#[tokio::test]
async fn restart_uses_the_committed_service_key_and_rejects_unsafe_permissions() {
    let root = tempfile::tempdir().unwrap();
    let db_path = root.path().join("manager.db");
    let pool = database(&db_path).await;
    let store = open(&root, pool.clone()).await.unwrap();
    let key = store.setup(false).await.unwrap();
    store.verify(&key, &TestAudit(false)).await.unwrap();
    let first = store.stage_secret("radio", MARKER).await.unwrap();
    store.verify_secret("radio", first).await.unwrap();
    let pending = store.stage_secret("radio", b"replacement").await.unwrap();
    assert!(
        store
            .secret_for_device("radio", Some(pending))
            .await
            .unwrap()
            .as_slice()
            == b"replacement"
    );
    assert!(
        store
            .secret_for_device("radio", None)
            .await
            .unwrap()
            .as_slice()
            == MARKER
    );
    store.export(1, TestAudit(false)).await.unwrap();
    let published = store.backup_dir.join("backup-1.db");
    let published_inode = published.metadata().unwrap().ino();
    for orphan in [
        store.key_dir.join("key-orphan"),
        store.backup_dir.join(".export-interrupted"),
        store.backup_dir.join("backup-2.db"),
    ] {
        fs::write(orphan, []).unwrap();
    }
    let interrupted = store.backup_dir.join(".export-interrupted-dir");
    fs::create_dir(&interrupted).unwrap();
    fs::write(interrupted.join("snapshot.db"), []).unwrap();
    drop(key);
    drop(store);
    pool.close().await;

    let pool = database(&db_path).await;
    let reopened = open(&root, pool.clone()).await.unwrap();
    assert_eq!(fs::read_dir(&reopened.key_dir).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&reopened.backup_dir).unwrap().count(), 1);
    assert_eq!(published.metadata().unwrap().ino(), published_inode);
    reopened.open_export(1).await.unwrap();
    assert!(
        reopened
            .secret_for_device("radio", None)
            .await
            .unwrap()
            .as_slice()
            == MARKER
    );
    reopened.verify_secret("radio", pending).await.unwrap();
    assert!(matches!(
        reopened.verify_secret("radio", first).await,
        Err(StoreError::Unavailable)
    ));
    assert!(
        reopened
            .secret_for_device("radio", None)
            .await
            .unwrap()
            .as_slice()
            == b"replacement"
    );
    let row = recovery_row(&mut pool.acquire().await.unwrap())
        .await
        .unwrap()
        .unwrap();
    let slot = reopened.key_dir.join(row.key_slot);
    assert_eq!(slot.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    fs::set_permissions(&slot, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        open(&root, pool.clone()).await,
        Err(StoreError::Authentication)
    ));
    fs::remove_file(slot).unwrap();
    assert!(open(&root, pool).await.is_err());
}

#[tokio::test]
async fn export_publishes_a_private_readable_sqlite_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let store = open(&root, database(&root.path().join("manager.db")).await)
        .await
        .unwrap();
    let key = store.setup(false).await.unwrap();
    store.verify(&key, &TestAudit(false)).await.unwrap();

    let backup_id = store.export(1, TestAudit(false)).await.unwrap();
    let file = store.open_export(backup_id).await.unwrap();
    assert_eq!(
        file.metadata().await.unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_dir(&store.backup_dir).unwrap().count(), 1);

    let mut snapshot = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(store.backup_dir.join("backup-1.db"))
            .read_only(true),
    )
    .await
    .unwrap();
    let action: String = sqlx::query_scalar("SELECT action FROM test_audit")
        .fetch_one(&mut snapshot)
        .await
        .unwrap();
    assert_eq!(action, "recovery.key_verified");
}

#[tokio::test]
async fn export_contains_ciphertext_and_requires_the_recovery_key() {
    let root = tempfile::tempdir().unwrap();
    let store = open(&root, database(&root.path().join("manager.db")).await)
        .await
        .unwrap();
    let key = store.setup(false).await.unwrap();
    store.verify(&key, &TestAudit(false)).await.unwrap();
    let version = store.stage_secret("radio", MARKER).await.unwrap();
    store.verify_secret("radio", version).await.unwrap();
    let wrong = Zeroizing::new(Fernet::generate_key());
    let error = store.verify(&wrong, &TestAudit(false)).await.unwrap_err();
    let diagnostic = format!("{error:?} {error}");
    assert!(!diagnostic.contains(wrong.as_str()));
    assert!(
        store
            .secret_for_device("radio", None)
            .await
            .unwrap()
            .as_slice()
            == MARKER
    );

    let leftover = store.backup_dir.join("backup-3.db");
    fs::write(&leftover, []).unwrap();
    assert!(matches!(
        store.export(3, TestAudit(false)).await,
        Err(StoreError::File(_))
    ));
    assert_eq!(fs::read_dir(&store.backup_dir).unwrap().count(), 0);
    assert!(matches!(
        store.export(3, TestAudit(true)).await,
        Err(StoreError::Database(_))
    ));
    assert_eq!(fs::read_dir(&store.backup_dir).unwrap().count(), 0);
    assert!(matches!(
        store.open_export(3).await,
        Err(StoreError::Unavailable)
    ));
    assert_eq!(store.export(3, TestAudit(false)).await.unwrap(), 3);
    assert_eq!(store.export(3, TestAudit(true)).await.unwrap(), 3);
    let mut bytes = Vec::new();
    store
        .open_export(3)
        .await
        .unwrap()
        .read_to_end(&mut bytes)
        .await
        .unwrap();
    for sensitive in [MARKER, key.as_bytes()] {
        assert!(
            !bytes
                .windows(sensitive.len())
                .any(|window| window == sensitive)
        );
    }

    let mut export = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(store.backup_dir.join("backup-3.db"))
            .read_only(true),
    )
    .await
    .unwrap();
    let row = recovery_row(&mut export).await.unwrap().unwrap();
    assert!(matches!(
        unwrap_keyring(&row, &wrong),
        Err(StoreError::Authentication)
    ));
    assert!(matches!(
        unwrap_keyring(&row, ""),
        Err(StoreError::Authentication)
    ));
    let keyring = unwrap_keyring(&row, &key).unwrap();
    let token: String = sqlx::query_scalar("SELECT ciphertext FROM secret_versions")
        .fetch_one(&mut export)
        .await
        .unwrap();
    let plaintext = Zeroizing::new(keyring.decrypt(&token).unwrap());
    assert!(plaintext.ends_with(MARKER));
}

struct PauseBeforeCommit {
    reached_audit: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl Audit for Arc<PauseBeforeCommit> {
    async fn record(
        &self,
        connection: &mut SqliteConnection,
        event: AuditEvent,
    ) -> Result<(), sqlx::Error> {
        self.reached_audit.notify_one();
        self.resume.notified().await;
        TestAudit(false).record(connection, event).await
    }
}

#[tokio::test]
async fn cancelled_export_keeps_publication_locked_until_commit() {
    let timeout = std::time::Duration::from_secs(5);
    let root = tempfile::tempdir().unwrap();
    let store = open(&root, database(&root.path().join("manager.db")).await)
        .await
        .unwrap();
    let key = store.setup(false).await.unwrap();
    store.verify(&key, &TestAudit(false)).await.unwrap();
    let audit = Arc::new(PauseBeforeCommit {
        reached_audit: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
    });
    let first = tokio::spawn({
        let store = store.clone();
        let audit = audit.clone();
        async move { store.export(7, audit).await }
    });
    tokio::time::timeout(timeout, audit.reached_audit.notified())
        .await
        .unwrap();
    let path = store.backup_dir.join("backup-7.db");
    let inode = path.metadata().unwrap().ino();
    assert!(matches!(
        store.open_export(7).await,
        Err(StoreError::Unavailable)
    ));
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    let mut retry = std::pin::pin!(store.export(7, TestAudit(true)));
    tokio::select! {
        biased;
        result = &mut retry => panic!("Retry finished before publication committed: {result:?}"),
        () = std::future::ready(()) => {}
    }
    audit.resume.notify_one();
    assert_eq!(
        tokio::time::timeout(timeout, retry).await.unwrap().unwrap(),
        7
    );
    store.open_export(7).await.unwrap();
    assert_eq!(path.metadata().unwrap().ino(), inode);
}
