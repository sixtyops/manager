use std::{io, path::Path, time::Duration};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use sqlx::{
    SqlitePool,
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

impl Database {
    pub(crate) async fn open(path: &Path) -> Result<Self, StartupError> {
        prepare_database_path(path)
            .await
            .map_err(StartupError::DatabasePath)?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let database = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(StartupError::Connect)?;
        let mut transaction = database.begin().await.map_err(StartupError::Connect)?;
        MIGRATIONS
            .run(&mut *transaction)
            .await
            .map_err(StartupError::Migrate)?;
        transaction.commit().await.map_err(StartupError::Connect)?;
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
