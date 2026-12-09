use std::{path::Path, time::Duration};

use sqlx::{
    SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use tokio::{fs, time::timeout};

use super::StartupError;

static MIGRATIONS: Migrator = sqlx::migrate!();

#[derive(Clone)]
pub(crate) struct Database(SqlitePool);

impl Database {
    pub(crate) async fn open(path: &Path) -> Result<Self, StartupError> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .await
                .map_err(StartupError::CreateDatabaseDirectory)?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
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

#[cfg(test)]
mod tests {
    use super::*;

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
