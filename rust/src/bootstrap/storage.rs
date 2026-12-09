use std::{io, path::Path, time::Duration};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use sqlx::{
    SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use tokio::time::timeout;

#[cfg(unix)]
use tokio::fs;

use super::StartupError;

static MIGRATIONS: Migrator = sqlx::migrate!();

#[derive(Clone)]
pub(crate) struct Database(SqlitePool);

impl Database {
    pub(crate) async fn open(path: &Path) -> Result<Self, StartupError> {
        prepare_database_path(path)
            .await
            .map_err(StartupError::DatabasePath)?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .busy_timeout(Duration::from_secs(1));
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
    let mode = directory.permissions().mode() & 0o7777;
    if !directory.is_dir() || mode & 0o022 != 0 {
        return Err(io::Error::other(
            "Use a private database directory with mode 0700.",
        ));
    }
    if mode != 0o700 {
        if fs::read_dir(parent).await?.next_entry().await?.is_some() {
            return Err(io::Error::other("Set the database directory mode to 0700."));
        }
        fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).await?;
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
        return Err(io::Error::other(
            "Use a regular database file with mode 0600.",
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
        let path = directory.path().join("manager.db");
        assert!(Database::open(&path).await.is_ok());
        assert!(Database::open(&path).await.is_ok());
        Ok(())
    }
}
