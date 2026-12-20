use std::{io, path::Path, time::Duration};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use sqlx::{
    Connection, SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use tokio::time::timeout;

#[cfg(unix)]
use tokio::fs;

use super::StartupError;

pub(crate) static MIGRATIONS: Migrator = sqlx::migrate!();

#[derive(Clone)]
pub(crate) struct Database(SqlitePool);

// TEMP guards apply to Manager connections without changing the backup schema.
// On first startup migrate() discards the connection that creates audit_events.
pub(crate) fn manager_pool_options() -> SqlitePoolOptions {
    SqlitePoolOptions::new().after_connect(|conn, _| Box::pin(async move {
        let ready: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='audit_events')",
        ).fetch_one(&mut *conn).await?;
        if ready {
            sqlx::query(
                "CREATE TEMP TRIGGER preserve_reveal BEFORE UPDATE ON main.audit_events
                   WHEN OLD.action='secret.revealed' OR EXISTS (
                     SELECT 1 FROM audit_events WHERE id=NEW.id AND action='secret.revealed')
                   BEGIN SELECT RAISE(ABORT,'immutable reveal'); END;
                 CREATE TEMP TRIGGER keep_reveal BEFORE DELETE ON main.audit_events
                   WHEN OLD.action='secret.revealed'
                   BEGIN SELECT RAISE(ABORT,'immutable reveal'); END;
                 CREATE TEMP TRIGGER prevent_reveal_replace BEFORE INSERT ON main.audit_events
                   WHEN EXISTS (SELECT 1 FROM audit_events WHERE id=NEW.id AND action='secret.revealed')
                   BEGIN SELECT RAISE(ABORT,'immutable reveal'); END;",
            ).execute(conn).await?;
        }
        Ok(())
    }))
}

impl Database {
    pub(crate) async fn open(path: &Path) -> Result<Self, StartupError> {
        prepare_database_path(path)
            .await
            .map_err(StartupError::DatabasePath)?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let database = manager_pool_options()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(StartupError::Connect)?;
        migrate(&database).await.map_err(StartupError::Migrate)?;
        Ok(Self(database))
    }

    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.0
    }

    pub(crate) async fn is_available(&self) -> bool {
        let probe = sqlx::query("SELECT 1 FROM settings LIMIT 1").fetch_optional(&self.0);
        matches!(timeout(Duration::from_secs(2), probe).await, Ok(Ok(_)))
    }
}

/// Migrations that rebuild `devices`. Each runs alone with foreign keys off.
const REBUILD_MIGRATIONS: [i64; 2] = [36, 43];

pub(crate) async fn migrate(database: &SqlitePool) -> Result<(), sqlx::migrate::MigrateError> {
    // SQLite ignores changes to foreign_keys inside a transaction. Isolate the
    // device rebuild and discard its connection even if a migration fails.
    let mut connection = database.acquire().await?;
    connection.close_on_drop();
    let targets = REBUILD_MIGRATIONS
        .into_iter()
        .flat_map(|version| [(version - 1, false), (version, true)])
        .chain([(i64::MAX, false)]);
    for (target, rebuild) in targets {
        if rebuild {
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *connection)
                .await?;
        }
        let mut tx = connection.begin_with("BEGIN IMMEDIATE").await?;
        MIGRATIONS.run_to(target, &mut *tx).await?;
        tx.commit().await?;
        if rebuild {
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *connection)
                .await?;
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn prepare_database_path(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .await?;
    let directory = fs::symlink_metadata(parent).await?;
    if !directory.is_dir() || directory.permissions().mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Use a private database directory with mode 0700: {}.",
                parent.display()
            ),
        ));
    }

    // SQLite uses the database mode when it creates the WAL and shared memory files.
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await
    {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let database = fs::symlink_metadata(path).await?;
    if !database.is_file() || database.permissions().mode() & 0o7777 != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Use a regular database file with mode 0600: {}.",
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
async fn prepare_database_path(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Manager requires Unix file permissions for the database.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reveal_events_are_immutable_on_manager_connections() -> sqlx::Result<()> {
        let workspace = tempfile::tempdir()?;
        let path = workspace.path().join("data/manager.db");
        let db = Database::open(&path).await.unwrap();
        sqlx::query(
            "INSERT INTO audit_events(id,request_id,action) VALUES(1,'test','secret.revealed')",
        )
        .execute(db.pool())
        .await?;
        let reopened = Database::open(&path).await.unwrap();
        for pool in [db.pool(), reopened.pool()] {
            for statement in [
                "UPDATE audit_events SET detail_json='{}' WHERE id=1",
                "DELETE FROM audit_events WHERE id=1",
                "INSERT OR REPLACE INTO audit_events(id,request_id,action) VALUES(1,'test','write')",
            ] {
                assert!(sqlx::query(statement).execute(pool).await.is_err());
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sqlite_creates_private_database_and_sidecars() -> sqlx::Result<()> {
        use sqlx::{Connection, SqliteConnection, sqlite::SqliteJournalMode};

        let workspace = tempfile::tempdir()?;
        let directory = workspace.path().join("data");
        let path = directory.join("manager.db");
        prepare_database_path(&path).await?;
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&path)
                .journal_mode(SqliteJournalMode::Wal),
        )
        .await?;
        sqlx::query("CREATE TABLE sample(value)")
            .execute(&mut connection)
            .await?;
        assert_eq!(directory.metadata()?.permissions().mode() & 0o777, 0o700);
        for name in ["manager.db", "manager.db-wal", "manager.db-shm"] {
            assert_eq!(
                directory.join(name).metadata()?.permissions().mode() & 0o777,
                0o600
            );
        }
        connection.close().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_existing_shared_directory_without_changing_its_mode() -> io::Result<()> {
        let workspace = tempfile::tempdir()?;
        let directory = workspace.path().join("data");
        fs::create_dir(&directory).await?;
        fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).await?;
        let path = directory.join("manager.db");
        let error = prepare_database_path(&path).await.unwrap_err();
        assert!(error.to_string().contains("directory with mode 0700"));
        assert_eq!(directory.metadata()?.permissions().mode() & 0o777, 0o755);
        assert!(!path.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_existing_shared_database_without_changing_its_mode() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("data/manager.db");
        prepare_database_path(&path).await?;
        fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).await?;
        let error = prepare_database_path(&path).await.unwrap_err();
        assert!(error.to_string().contains("file with mode 0600"));
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o644);
        Ok(())
    }

    #[tokio::test]
    async fn router_migration_preserves_inventory_and_snapshot_links()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::SqliteConnection;

        let root = tempfile::tempdir()?;
        let path = root.path().join("data/manager.db");
        prepare_database_path(&path).await?;
        let mut old =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path)).await?;
        MIGRATIONS.run_to(35, &mut old).await?;
        sqlx::raw_sql(
            "INSERT INTO sites (name) VALUES ('lab');
             INSERT INTO secret_versions VALUES ('a',1,'verified',1,'fixture'),
                 ('b',1,'verified',1,'fixture'), ('c',1,'verified',1,'fixture');
             INSERT INTO devices (id, ip, site_id, vendor, model, role, parent_device_id,
                                  secret_id, secret_version, pinned_fingerprint, observed_snmp_location)
             VALUES (1,'192.0.2.1',1,'tachyon','test','ap',NULL,'a',1,zeroblob(32),'lab'),
                    (2,'192.0.2.2',1,'tachyon','test','cpe',1,'b',1,NULL,NULL);
             INSERT INTO config_snapshots VALUES (1,1,1,1,hex(zeroblob(32)),1,'fixture');
             INSERT INTO device_radio_macs VALUES (2,'test');
             UPDATE sqlite_sequence SET seq = 10 WHERE name = 'devices';",
        ).execute(&mut old).await?;
        assert!(MIGRATIONS.run(&mut old).await.is_err());
        old.close().await?;

        let db = Database::open(&path).await?;
        let pool = db.pool();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO devices (ip, site_id, vendor, model, role, secret_id, secret_version)
             VALUES ('192.0.2.3',1,'unknown','unknown','router','c',1) RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(id, 11);
        let intact: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM devices ap
              JOIN config_snapshots s ON s.device_id = ap.id
              JOIN inventory_device_state c ON c.parent_device_id = ap.id
              JOIN device_radio_macs m ON m.device_id = c.id
              WHERE ap.pinned_fingerprint = zeroblob(32) AND ap.observed_snmp_location = 'lab'
              AND c.role = 'cpe' AND c.id = 2 AND m.mac = 'test')",
        )
        .fetch_one(pool)
        .await?;
        assert!(intact);
        for sql in [
            "UPDATE devices SET parent_device_id = 11 WHERE id = 2",
            "UPDATE devices SET parent_device_id = 1 WHERE id = 11",
            "UPDATE devices SET role = 'other' WHERE id = 11",
        ] {
            assert!(sqlx::query(sql).execute(pool).await.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn migrations_verify_applied_checksum() -> sqlx::Result<()> {
        let database = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        MIGRATIONS.run(&database).await?;
        MIGRATIONS.run(&database).await?;
        sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = 1")
            .execute(&database)
            .await?;
        assert!(matches!(
            MIGRATIONS.run(&database).await,
            Err(sqlx::migrate::MigrateError::VersionMismatch(1))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn marks_fresh_database_and_reopens_manager_database() -> sqlx::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("data/manager.db");
        let opened = Database::open(&path).await;
        assert!(opened.is_ok());
        if let Ok(database) = opened {
            let busy_timeout_ms: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
                .fetch_one(database.pool())
                .await?;
            assert_eq!(busy_timeout_ms, 5_000);
        }
        assert!(Database::open(&path).await.is_ok());
        Ok(())
    }
}
