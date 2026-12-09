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
    pub(super) async fn open(path: &Path) -> Result<Self, StartupError> {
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
        let has_migration_history: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations')",
        )
        .fetch_one(&database)
        .await
        .map_err(StartupError::Connect)?;
        if !has_migration_history {
            let has_tables: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%')",
            )
            .fetch_one(&database)
            .await
            .map_err(StartupError::Connect)?;
            if has_tables {
                return Err(StartupError::ForeignDatabase);
            }
        }
        MIGRATIONS
            .run(&database)
            .await
            .map_err(StartupError::Migrate)?;
        Ok(Self(database))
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
    async fn refuses_database_with_tables_but_no_migration_history() -> sqlx::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("foreign.db");
        let database = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await?;
        sqlx::query("CREATE TABLE devices (id INTEGER PRIMARY KEY)")
            .execute(&database)
            .await?;
        database.close().await;

        assert!(matches!(
            Database::open(&path).await,
            Err(StartupError::ForeignDatabase)
        ));
        Ok(())
    }
}
