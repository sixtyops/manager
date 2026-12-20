use std::path::Path;

use sqlx::{SqlitePool, migrate::Migrator, sqlite::SqliteConnectOptions};
use tempfile::TempDir;
use tokio::sync::watch;

use super::{local::LocalSeed, *};
use crate::{
    auth::Admin,
    bootstrap::{inventory::Inventory, storage::MIGRATIONS},
};
use crate::{
    devices::registry,
    secrets::password::{DevicePassword, PasswordSource, SourceKey, SourceKind},
};

pub(crate) const ROTATION_TEST_MODEL: &str = "rotation-fixture";
/// Treat every model as proven. Production uses the registry.
pub(crate) const PROVEN: ProfileFor = |_, _| Some(registry::DERIVED_PASSWORD_PROFILE);
pub(crate) const OLD_MARKER: &str = "old-password-marker";
const SERIAL: &str = "SN-FIXTURE-0001";

async fn pool(path: &Path, migrations: &Migrator) -> SqlitePool {
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(path.join("manager.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    migrations.run(&pool).await.unwrap();
    pool
}

async fn open(root: &TempDir) -> SecretStore {
    open_with_migrations(root, &MIGRATIONS).await
}

async fn open_with_migrations(root: &TempDir, migrations: &Migrator) -> SecretStore {
    SecretStore::open(
        pool(root.path(), migrations).await,
        root.path().join("keys"),
        root.path().join("backups"),
    )
    .await
    .unwrap()
}

pub(crate) async fn fixture() -> (TempDir, SecretStore) {
    let (root, store, _key) = fixture_with_key().await;
    (root, store)
}

pub(crate) async fn fixture_with_key() -> (TempDir, SecretStore, zeroize::Zeroizing<String>) {
    fixture_with_migrations(&MIGRATIONS).await
}

async fn fixture_with_migrations(
    migrations: &Migrator,
) -> (TempDir, SecretStore, zeroize::Zeroizing<String>) {
    let root = tempfile::tempdir().unwrap();
    let store = open_with_migrations(&root, migrations).await;
    let key = store.setup(false).await.unwrap();
    store.verify(&key, &Admin::for_test()).await.unwrap();
    let login = format!(r#"{{"username":"admin","password":"{OLD_MARKER}"}}"#);
    let version = store.stage_secret("radio", login.as_bytes()).await.unwrap();
    store.verify_secret("radio", version).await.unwrap();
    sqlx::query(
        "INSERT INTO sites (id, name) VALUES (1, 'lab');
         INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version,
                              pinned_fingerprint, verified_serial, firmware_version)
         VALUES (1, '127.0.0.1', 1, 'tachyon', ?, 'ap', 'radio', 1, zeroblob(32), ?, '1.12.3')",
    )
    .bind(ROTATION_TEST_MODEL)
    .bind(SERIAL)
    .execute(&store.database)
    .await
    .unwrap();
    (root, store, key)
}

/// Create real 0050 state, including a committed local allocation and staged NEW.
pub(crate) async fn legacy_rotation_fixture() -> (
    TempDir,
    SecretStore,
    zeroize::Zeroizing<String>,
    RotationFence,
) {
    let legacy = Migrator::with_migrations(
        MIGRATIONS
            .iter()
            .take_while(|m| m.version <= 50)
            .cloned()
            .collect(),
    );
    let (root, store, key) = fixture_with_migrations(&legacy).await;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let seed_id = store.seed_id_in(&mut tx).await.unwrap();
    sqlx::query("INSERT INTO password_kdf_versions VALUES (?, ?, 'admin', 1)")
        .bind(&seed_id)
        .bind(SERIAL)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let password = expected_password(&store, 1).await;
    let login = format!(r#"{{"username":"admin","password":"{password}"}}"#);
    store.stage_secret("radio", login.as_bytes()).await.unwrap();
    let fence = sqlx::query_as(
        "INSERT INTO password_rotations
            (device_id, secret_id, old_secret_version, new_secret_version, source, seed_id,
             slot, purpose, new_version, state, pinned_fingerprint, expected_model,
             expected_role, expected_serial, expected_firmware, restore_epoch, probe_budget, created_by)
         VALUES (1, 'radio', 1, 2, 'local', ?1, ?2, 'admin', 1, 'staged',
             zeroblob(32), ?3, 'ap', ?2, '1.12.3', 0, 2, 'test-admin')
         RETURNING id, device_id, secret_id, old_secret_version, new_secret_version, restore_epoch",
    )
    .bind(seed_id)
    .bind(SERIAL)
    .bind(ROTATION_TEST_MODEL)
    .fetch_one(&store.database)
    .await
    .unwrap();
    (root, store, key, fence)
}

pub(crate) fn request(budget: i64) -> RotationRequest<'static> {
    RotationRequest {
        device_id: 1,
        restore_epoch: 0,
        probe_budget: budget,
        actor: "test-admin",
    }
}

async fn scalar(store: &SecretStore, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&store.database)
        .await
        .unwrap()
}

pub(crate) async fn expected_password(store: &SecretStore, version: i64) -> String {
    let seed_id: String = sqlx::query_scalar("SELECT seed_id FROM password_kdf_seeds")
        .fetch_one(&store.database)
        .await
        .unwrap();
    LocalSeed { store }
        .derive(&seed_id, 1, SERIAL, ADMIN_PURPOSE, version)
        .await
        .unwrap()
        .expose()
        .to_owned()
}

pub(crate) async fn staged_password(store: &SecretStore, version: i64) -> String {
    let login = store
        .secret_for_device("radio", Some(version))
        .await
        .unwrap();
    let login: serde_json::Value = serde_json::from_slice(&login).unwrap();
    assert_eq!(login["username"], "admin");
    login["password"].as_str().unwrap().to_owned()
}

async fn audit_text(store: &SecretStore) -> String {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT action, detail_json FROM audit_events ORDER BY id")
            .fetch_all(&store.database)
            .await
            .unwrap();
    format!("{rows:?}")
}

pub(crate) struct TestTransit<'a> {
    pub(crate) store: &'a SecretStore,
    pub(crate) key_version: i64,
    pub(crate) fail: bool,
    pub(crate) during_derive: Option<&'static str>,
}

impl PasswordSource for TestTransit<'_> {
    fn key(&self) -> SourceKey<'_> {
        SourceKey {
            kind: SourceKind::OpenBaoTransit,
            seed_id: Some("kdf-admin"),
            key_version: self.key_version,
        }
    }

    async fn derive(
        &self,
        seed_id: &str,
        key_version: i64,
        slot: &str,
        purpose: &str,
        version: i64,
    ) -> Result<DevicePassword, PasswordError> {
        assert_eq!(
            (seed_id, key_version, slot, purpose),
            ("kdf-admin", self.key_version, SERIAL, "admin")
        );
        let allocated: i64 = sqlx::query_scalar(
            "SELECT last_version FROM password_kdf_versions
             WHERE source = 'openbao_transit' AND seed_id = ? AND key_version = ? AND slot = ? AND purpose = ?",
        )
        .bind(seed_id)
        .bind(key_version)
        .bind(slot)
        .bind(purpose)
        .fetch_one(&self.store.database)
        .await
        .unwrap();
        assert_eq!(allocated, version);
        assert!(self.store.writes.try_lock().is_ok());
        if let Some(sql) = self.during_derive {
            sqlx::query(sql)
                .execute(&self.store.database)
                .await
                .unwrap();
        }
        if self.fail {
            return Err(PasswordError::Unavailable);
        }
        DevicePassword::from_digest(&[7; 32])
    }
}

#[tokio::test]
async fn external_source_stages_its_pinned_key_and_keeps_old_active() {
    let (_root, store) = fixture().await;
    let source = TestTransit {
        store: &store,
        key_version: 3,
        fail: false,
        during_derive: None,
    };
    let fence = store
        .stage_with_source(&request(2), PROVEN, &source)
        .await
        .unwrap();
    let tuple: (String, String, i64, String, String, i64) = sqlx::query_as(
        "SELECT source, seed_id, key_version, slot, purpose, new_version FROM password_rotations",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(
        tuple,
        (
            "openbao_transit".into(),
            "kdf-admin".into(),
            3,
            SERIAL.into(),
            "admin".into(),
            1
        )
    );
    assert_eq!(
        scalar(&store, "SELECT count(*) FROM password_kdf_seeds").await,
        0
    );
    assert_eq!(
        scalar(&store, "SELECT secret_version FROM devices").await,
        1
    );
    let old: serde_json::Value =
        serde_json::from_slice(&store.secret_for_device("radio", None).await.unwrap()).unwrap();
    assert_eq!(old["password"], OLD_MARKER);
    assert_eq!(
        staged_password(&store, fence.new_secret_version).await,
        DevicePassword::from_digest(&[7; 32]).unwrap().expose()
    );
    for sql in [
        "UPDATE password_rotations SET source = 'local'",
        "UPDATE password_rotations SET key_version = 4",
        "UPDATE password_kdf_versions SET seed_id = 'other'",
    ] {
        assert!(sqlx::query(sql).execute(&store.database).await.is_err());
    }
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    store
        .commit_password_cutover(&fence, "system")
        .await
        .unwrap();
    assert_eq!(
        scalar(&store, "SELECT secret_version FROM devices").await,
        2
    );

    let changed_key = TestTransit {
        key_version: 4,
        ..source
    };
    store
        .stage_with_source(&request(2), PROVEN, &changed_key)
        .await
        .unwrap();
    let versions: (Option<i64>, i64) = sqlx::query_as(
        "SELECT old_version, new_version FROM password_rotations WHERE state = 'staged'",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(versions, (None, 2));
}

#[tokio::test]
async fn external_source_failure_burns_version_without_fallback() {
    let (_root, store) = fixture().await;
    let source = TestTransit {
        store: &store,
        key_version: 1,
        fail: true,
        during_derive: None,
    };
    assert!(matches!(
        store.stage_with_source(&request(2), PROVEN, &source).await,
        Err(RotationError::Password(PasswordError::Unavailable))
    ));
    for sql in [
        "SELECT count(*) FROM password_rotations",
        "SELECT count(*) FROM password_kdf_seeds",
        "SELECT count(*) FROM secret_versions WHERE state = 'pending'",
    ] {
        assert_eq!(scalar(&store, sql).await, 0);
    }
    assert_eq!(
        scalar(&store, "SELECT secret_version FROM devices").await,
        1
    );
    assert_eq!(
        scalar(&store, "SELECT last_version FROM password_kdf_versions").await,
        1
    );

    let healthy = TestTransit {
        fail: false,
        ..source
    };
    store
        .stage_with_source(&request(2), PROVEN, &healthy)
        .await
        .unwrap();
    assert_eq!(
        scalar(&store, "SELECT new_version FROM password_rotations").await,
        2
    );
}

#[tokio::test]
async fn external_source_rechecks_identity_and_restore_epoch_after_derivation() {
    for change in [
        "UPDATE devices SET ip = '127.0.0.2'",
        "INSERT INTO recovery_restores (operation_id, backup_id, generation) VALUES (1, 1, 1)",
    ] {
        let (_root, store) = fixture().await;
        let source = TestTransit {
            store: &store,
            key_version: 1,
            fail: false,
            during_derive: Some(change),
        };
        assert!(matches!(
            store.stage_with_source(&request(2), PROVEN, &source).await,
            Err(RotationError::Stale)
        ));
        assert_eq!(
            scalar(&store, "SELECT last_version FROM password_kdf_versions").await,
            1
        );
        assert_eq!(
            scalar(&store, "SELECT count(*) FROM password_rotations").await,
            0
        );
        assert_eq!(
            scalar(
                &store,
                "SELECT count(*) FROM secret_versions WHERE state = 'pending'"
            )
            .await,
            0
        );
    }
}

#[tokio::test]
async fn local_source_refuses_a_seed_replaced_under_the_same_id() {
    let (_root, store) = fixture().await;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let seed_id = store.seed_id_in(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    let secret_id = format!("kdf-seed:{seed_id}");
    let version = store
        .stage_secret(&secret_id, b"synthetic-replacement")
        .await
        .unwrap();
    store.verify_secret(&secret_id, version).await.unwrap();
    assert!(matches!(
        store.stage_with_profile(&request(2), PROVEN).await,
        Err(RotationError::Password(PasswordError::Unavailable))
    ));
    assert_eq!(
        scalar(&store, "SELECT last_version FROM password_kdf_versions").await,
        1
    );
    assert_eq!(
        scalar(&store, "SELECT count(*) FROM password_rotations").await,
        0
    );
}

#[tokio::test]
async fn migration_0051_preserves_unresolved_local_rotation_and_locks() {
    let (_root, store, _key, fence) = legacy_rotation_fixture().await;
    MIGRATIONS.run(&store.database).await.unwrap();
    let tuple: (String, i64, i64, String) = sqlx::query_as(
        "SELECT source, key_version, new_version, state FROM password_rotations WHERE id = ?",
    )
    .bind(fence.id)
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert_eq!(tuple, ("local".into(), 1, 1, "staged".into()));
    assert_eq!(
        scalar(&store, "SELECT last_version FROM password_kdf_versions").await,
        1
    );
    assert_eq!(
        staged_password(&store, 2).await,
        expected_password(&store, 1).await
    );
    assert!(store.stage_secret("radio", b"{}").await.is_err());
    for sql in [
        "UPDATE devices SET ip = '127.0.0.2'",
        "UPDATE devices SET secret_id = 'other'",
        "UPDATE devices SET secret_version = 2",
        "DELETE FROM devices",
    ] {
        assert!(sqlx::query(sql).execute(&store.database).await.is_err());
    }
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    store
        .commit_password_cutover(&fence, "system")
        .await
        .unwrap();
    store.stage_with_profile(&request(2), PROVEN).await.unwrap();
    assert_eq!(
        scalar(&store, "SELECT max(new_version) FROM password_rotations").await,
        2
    );
}

#[tokio::test]
async fn staging_keeps_old_pointer_and_locks_the_device() {
    let (_root, store) = fixture().await;
    let revision = scalar(&store, "SELECT poll_revision FROM devices").await;
    let fence = store.stage_with_profile(&request(2), PROVEN).await.unwrap();
    assert_eq!((fence.old_secret_version, fence.new_secret_version), (1, 2));

    assert_eq!(
        scalar(&store, "SELECT secret_version FROM devices").await,
        1
    );
    assert_eq!(
        scalar(&store, "SELECT poll_revision FROM devices").await,
        revision + 1
    );
    let (state, slot, purpose, old, new): (String, String, String, Option<i64>, i64) =
        sqlx::query_as(
            "SELECT state, slot, purpose, old_version, new_version FROM password_rotations",
        )
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(
        (state.as_str(), slot.as_str(), purpose.as_str(), old, new),
        ("staged", SERIAL, "admin", None, 1)
    );
    let password = staged_password(&store, 2).await;
    assert_eq!(password, expected_password(&store, 1).await);
    assert_eq!(password.len(), 24);
    let old: serde_json::Value =
        serde_json::from_slice(&store.secret_for_device("radio", None).await.unwrap()).unwrap();
    assert_eq!(old["password"], OLD_MARKER);

    let audit = audit_text(&store).await;
    assert!(audit.contains("password_rotation.staged"));
    assert!(!audit.contains(&password));

    assert!(matches!(
        store.stage_with_profile(&request(2), PROVEN).await,
        Err(RotationError::Unresolved)
    ));
    assert_eq!(
        scalar(&store, "SELECT last_version FROM password_kdf_versions").await,
        1
    );
    assert!(store.stage_secret("radio", b"{}").await.is_err());
    for sql in [
        "UPDATE devices SET ip = '127.0.0.2'",
        "UPDATE devices SET secret_version = 2",
        "DELETE FROM devices",
    ] {
        assert!(
            sqlx::query(sql).execute(&store.database).await.is_err(),
            "{sql}"
        );
    }
}

#[tokio::test]
async fn staging_rejects_unproven_models_stale_epochs_and_unverified_devices() {
    let (_root, store) = fixture().await;
    sqlx::query("UPDATE devices SET model = 'TNA-301'")
        .execute(&store.database)
        .await
        .unwrap();
    assert!(matches!(
        store.stage_password_rotation(&request(2)).await,
        Err(RotationError::Password(PasswordError::UnsupportedProfile))
    ));
    sqlx::query("UPDATE devices SET model = ?")
        .bind(ROTATION_TEST_MODEL)
        .execute(&store.database)
        .await
        .unwrap();
    let stale = RotationRequest {
        restore_epoch: 5,
        ..request(2)
    };
    assert!(matches!(
        store.stage_with_profile(&stale, PROVEN).await,
        Err(RotationError::Stale)
    ));
    sqlx::query("UPDATE devices SET firmware_version = NULL")
        .execute(&store.database)
        .await
        .unwrap();
    assert!(matches!(
        store.stage_with_profile(&request(2), PROVEN).await,
        Err(RotationError::Unverified)
    ));
    assert_eq!(
        scalar(&store, "SELECT count(*) FROM password_rotations").await,
        0
    );
    assert_eq!(
        scalar(&store, "SELECT count(*) FROM password_kdf_versions").await,
        0
    );
}

#[tokio::test]
async fn versions_are_never_reused_after_no_effect() {
    let (_root, store) = fixture().await;
    let first = store.stage_with_profile(&request(2), PROVEN).await.unwrap();
    let first_password = staged_password(&store, first.new_secret_version).await;
    assert!(matches!(
        store.commit_password_no_effect(&first, "system").await,
        Err(RotationError::Stale)
    ));
    store
        .mark_password_dispatched(&first, "system")
        .await
        .unwrap();
    store
        .commit_password_no_effect(&first, "system")
        .await
        .unwrap();
    assert_eq!(
        scalar(&store, "SELECT secret_version FROM devices").await,
        1
    );
    assert_eq!(
        scalar(&store, "SELECT count(*) FROM secret_versions WHERE secret_id = 'radio' AND version = 2 AND state = 'retired'").await,
        1
    );

    let second = store.stage_with_profile(&request(2), PROVEN).await.unwrap();
    assert_eq!(second.new_secret_version, 3);
    assert_ne!(staged_password(&store, 3).await, first_password);
    store
        .mark_password_dispatched(&second, "system")
        .await
        .unwrap();
    store
        .commit_password_cutover(&second, "system")
        .await
        .unwrap();

    let third = store.stage_with_profile(&request(2), PROVEN).await.unwrap();
    let versions: (Option<i64>, i64) =
        sqlx::query_as("SELECT old_version, new_version FROM password_rotations WHERE id = ?")
            .bind(third.id)
            .fetch_one(&store.database)
            .await
            .unwrap();
    assert_eq!(versions, (Some(2), 3));
}

/// An audit failure rolls back the whole cutover: pointer, rotation state and NEW.
async fn assert_failed_audit_rolls_back_cutover(store: &SecretStore, fence: &RotationFence) {
    sqlx::query(
        "CREATE TRIGGER reject_audit BEFORE INSERT ON audit_events
         BEGIN SELECT RAISE(ABORT, 'test audit failure'); END",
    )
    .execute(&store.database)
    .await
    .unwrap();
    assert!(
        store
            .commit_password_cutover(fence, "system")
            .await
            .is_err()
    );
    assert_eq!(scalar(store, "SELECT secret_version FROM devices").await, 1);
    assert_eq!(
        scalar(
            store,
            "SELECT count(*) FROM password_rotations WHERE state = 'dispatched'"
        )
        .await,
        1
    );
    assert_eq!(
        scalar(
            store,
            "SELECT count(*) FROM secret_versions WHERE secret_id = 'radio' AND state = 'pending'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn cutover_is_fenced_atomic_and_keeps_retired_old() {
    let (_root, store) = fixture().await;
    let fence = store.stage_with_profile(&request(2), PROVEN).await.unwrap();
    let old_ciphertext: String = sqlx::query_scalar(
        "SELECT ciphertext FROM secret_versions WHERE secret_id = 'radio' AND version = 1",
    )
    .fetch_one(&store.database)
    .await
    .unwrap();
    assert!(matches!(
        store.commit_password_cutover(&fence, "system").await,
        Err(RotationError::Stale)
    ));
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    for stale in [
        RotationFence {
            old_secret_version: 2,
            ..fence.clone()
        },
        RotationFence {
            restore_epoch: 1,
            ..fence.clone()
        },
    ] {
        assert!(matches!(
            store.commit_password_cutover(&stale, "system").await,
            Err(RotationError::Stale)
        ));
    }
    assert_failed_audit_rolls_back_cutover(&store, &fence).await;
    sqlx::query("DROP TRIGGER reject_audit")
        .execute(&store.database)
        .await
        .unwrap();

    let revision = scalar(&store, "SELECT poll_revision FROM devices").await;
    store
        .commit_password_cutover(&fence, "system")
        .await
        .unwrap();
    assert_eq!(
        scalar(&store, "SELECT secret_version FROM devices").await,
        2
    );
    assert_eq!(
        scalar(&store, "SELECT poll_revision FROM devices").await,
        revision + 1
    );
    let states: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT version, state, ciphertext FROM secret_versions WHERE secret_id = 'radio' ORDER BY version",
    )
    .fetch_all(&store.database)
    .await
    .unwrap();
    assert_eq!(states[0].1, "retired");
    assert_eq!(states[0].2, old_ciphertext);
    assert_eq!(states[1].1, "verified");
    let current: serde_json::Value =
        serde_json::from_slice(&store.secret_for_device("radio", None).await.unwrap()).unwrap();
    assert_eq!(current["password"], expected_password(&store, 1).await);
    assert!(
        audit_text(&store)
            .await
            .contains("password_rotation.succeeded")
    );
    assert!(matches!(
        store.commit_password_cutover(&fence, "system").await,
        Err(RotationError::Stale)
    ));
    // The terminal state releases the quarantine locks.
    sqlx::query("UPDATE devices SET ip = '127.0.0.2'")
        .execute(&store.database)
        .await
        .unwrap();
}

#[tokio::test]
async fn probe_budget_and_cooldown_survive_restart() {
    let (root, store) = fixture().await;
    let fence = store.stage_with_profile(&request(2), PROVEN).await.unwrap();
    assert!(matches!(
        store.reserve_probe_attempt(&fence, 3600).await,
        Err(RotationError::Stale)
    ));
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    assert_eq!(store.reserve_probe_attempt(&fence, 3600).await.unwrap(), 1);
    assert!(matches!(
        store.reserve_probe_attempt(&fence, 3600).await,
        Err(RotationError::Cooldown)
    ));
    store.database.close().await;
    drop(store);

    let store = open(&root).await;
    assert!(matches!(
        store.reserve_probe_attempt(&fence, 3600).await,
        Err(RotationError::Cooldown)
    ));
    let rewind = "UPDATE password_rotations SET next_probe_at = unixepoch() - 1";
    sqlx::query(rewind).execute(&store.database).await.unwrap();
    assert_eq!(store.reserve_probe_attempt(&fence, 3600).await.unwrap(), 2);
    sqlx::query(rewind).execute(&store.database).await.unwrap();
    assert!(matches!(
        store.reserve_probe_attempt(&fence, 3600).await,
        Err(RotationError::BudgetExhausted)
    ));
    assert_eq!(
        scalar(&store, "SELECT probe_attempts_used FROM password_rotations").await,
        2
    );
}

#[tokio::test]
async fn quarantine_skips_polls_until_the_rotation_resolves() {
    let (_root, store) = fixture().await;
    let fence = store.stage_with_profile(&request(2), PROVEN).await.unwrap();
    sqlx::query("UPDATE devices SET model = 'TNA-301'")
        .execute(&store.database)
        .await
        .unwrap();
    let inventory = Inventory::new(store.clone(), watch::channel(()).0);
    let revision = scalar(&store, "SELECT poll_revision FROM devices").await;
    let polled = |inventory: Inventory| async move {
        (
            inventory.due_polls(0).await.unwrap().len(),
            inventory.poll_device(1, revision).await.unwrap().is_some(),
            inventory.pollable_target_count().await.unwrap(),
        )
    };
    assert_eq!(polled(inventory.clone()).await, (0, false, 0));
    // Firmware dispatch, config pushes and backups read through the same gate.
    assert!(matches!(
        store.secret_for_poll("radio", 1, false).await,
        Err(StoreError::Unavailable)
    ));

    // An expired lease or cooldown never releases the quarantine.
    sqlx::query("UPDATE password_rotations SET state = 'recovery_pending', next_probe_at = 0")
        .execute(&store.database)
        .await
        .unwrap();
    assert_eq!(polled(inventory.clone()).await, (0, false, 0));

    store
        .commit_password_cutover(&fence, "system")
        .await
        .unwrap();
    let revision = scalar(&store, "SELECT poll_revision FROM devices").await;
    assert_eq!(inventory.due_polls(0).await.unwrap().len(), 1);
    assert!(inventory.poll_device(1, revision).await.unwrap().is_some());
    assert_eq!(inventory.pollable_target_count().await.unwrap(), 1);
    assert!(store.secret_for_poll("radio", 2, false).await.is_ok());
}

#[tokio::test]
async fn staging_refuses_devices_with_open_firmware_or_config_writes() {
    let (_root, store) = fixture().await;
    let mut conn = store.database.acquire().await.unwrap();
    // Skip job and artifact fixtures; only the open attempt rows matter here.
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .unwrap();
    for (open, close) in [
        (
            "INSERT INTO firmware_attempts
                 (id, device_id, artifact_sha256, model, starting_version, target_version, state)
             VALUES (1, 1, 'fixture', 'TNA-301', '1.12.3', '1.12.4', 'staging')",
            "UPDATE firmware_attempts SET state = 'succeeded'",
        ),
        (
            "INSERT INTO config_write_attempts
                 (id, job_id, target_id, ap_id, intent_digest, started_at)
             VALUES (1, 1, 2, 1, x'00', 0)",
            "UPDATE config_write_attempts SET outcome = 'succeeded', finished_at = 1",
        ),
    ] {
        sqlx::query(open).execute(&mut *conn).await.unwrap();
        assert!(matches!(
            store.stage_with_profile(&request(2), PROVEN).await,
            Err(RotationError::ActiveWrite)
        ));
        sqlx::query(close).execute(&mut *conn).await.unwrap();
    }
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        scalar(&store, "SELECT count(*) FROM password_rotations").await,
        0
    );
    store.stage_with_profile(&request(2), PROVEN).await.unwrap();
}

#[tokio::test]
async fn cpe_radio_mac_lookup_skips_quarantined_devices() {
    let (_root, store) = fixture().await;
    let version = store
        .stage_secret("cpe", br#"{"username":"admin","password":"x"}"#)
        .await
        .unwrap();
    store.verify_secret("cpe", version).await.unwrap();
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, parent_device_id,
                              secret_id, secret_version, pinned_fingerprint,
                              verified_serial, firmware_version)
         VALUES (2, '127.0.0.3', 1, 'tachyon', ?, 'cpe', 1, 'cpe', ?, zeroblob(32), 'SN-CPE', '1.12.3');
         INSERT INTO device_radio_macs (device_id, mac) VALUES (2, 'aa:bb:cc:dd:ee:ff')",
    )
    .bind(ROTATION_TEST_MODEL)
    .bind(version)
    .execute(&store.database)
    .await
    .unwrap();
    let inventory = Inventory::new(store.clone(), watch::channel(()).0);
    let found = || inventory.cpe_candidates_by_radio_mac("aa:bb:cc:dd:ee:ff");
    assert_eq!(found().await.unwrap().len(), 1);
    let fence = store
        .stage_with_profile(
            &RotationRequest {
                device_id: 2,
                ..request(2)
            },
            PROVEN,
        )
        .await
        .unwrap();
    assert!(found().await.unwrap().is_empty());
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    store
        .commit_password_no_effect(&fence, "system")
        .await
        .unwrap();
    assert_eq!(found().await.unwrap().len(), 1);
}

#[tokio::test]
async fn rotated_since_last_backup_counts_cutovers_after_the_export() {
    let (_root, store) = fixture().await;
    assert_eq!(store.rotated_since_last_backup().await.unwrap(), 0);
    let fence = store.stage_with_profile(&request(2), PROVEN).await.unwrap();
    store
        .mark_password_dispatched(&fence, "system")
        .await
        .unwrap();
    store
        .commit_password_cutover(&fence, "system")
        .await
        .unwrap();
    assert_eq!(store.rotated_since_last_backup().await.unwrap(), 1);
    sqlx::query(
        "INSERT INTO audit_events (actor, request_id, action, target, at)
         VALUES ('admin', 'r', 'backup.ready', '1', unixepoch() + 10)",
    )
    .execute(&store.database)
    .await
    .unwrap();
    assert_eq!(store.rotated_since_last_backup().await.unwrap(), 0);
}
