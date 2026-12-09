use std::{path::Path, time::Duration};

use sqlx::{
    SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use tokio::{fs, time::timeout};

use super::StartupError;

static MIGRATIONS: Migrator = sqlx::migrate!();
const MANAGER_APPLICATION_ID: i64 = 0x5349_4f50;
const SET_MANAGER_APPLICATION_ID: &str = "PRAGMA application_id = 1397313360";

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
        let mut connection = database.acquire().await.map_err(StartupError::Connect)?;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *connection)
            .await
            .map_err(StartupError::Connect)?;
        let claim = async {
            let application_id: i64 = sqlx::query_scalar("PRAGMA application_id")
                .fetch_one(&mut *connection)
                .await?;
            let has_user_objects: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE substr(name, 1, 7) != 'sqlite_')",
            )
            .fetch_one(&mut *connection)
            .await?;
            if application_id == MANAGER_APPLICATION_ID {
                sqlx::query("COMMIT").execute(&mut *connection).await?;
            } else if application_id == 0 && !has_user_objects {
                sqlx::query(SET_MANAGER_APPLICATION_ID)
                    .execute(&mut *connection)
                    .await?;
                sqlx::query("COMMIT").execute(&mut *connection).await?;
            } else {
                sqlx::query("ROLLBACK").execute(&mut *connection).await?;
                return Err(sqlx::Error::Protocol("foreign database ownership".into()));
            }
            Ok::<(), sqlx::Error>(())
        }
        .await;
        drop(connection);
        claim.map_err(|error| {
            if error.to_string().contains("foreign database ownership") {
                StartupError::ForeignDatabase
            } else {
                StartupError::Connect(error)
            }
        })?;
        let mut transaction = database.begin().await.map_err(StartupError::Connect)?;
        MIGRATIONS
            .run(&mut *transaction)
            .await
            .map_err(StartupError::Migrate)?;
        transaction.commit().await.map_err(StartupError::Connect)?;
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
    async fn refuses_foreign_database_even_with_empty_sqlx_history() -> sqlx::Result<()> {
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
        sqlx::query("CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, description TEXT NOT NULL, installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)")
            .execute(&database).await?;
        database.close().await;

        assert!(matches!(
            Database::open(&path).await,
            Err(StartupError::ForeignDatabase)
        ));
        let verify = SqlitePoolOptions::new()
            .connect_with(SqliteConnectOptions::new().filename(&path))
            .await?;
        let tables: i64 =
            sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE type='table'")
                .fetch_one(&verify)
                .await?;
        assert_eq!(tables, 2);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_sqlite_prefix_lookalike_table_and_preserves_schema() -> sqlx::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("foreign.db");
        let db = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await?;
        sqlx::query("CREATE TABLE sqliteX (id INTEGER)")
            .execute(&db)
            .await?;
        db.close().await;
        assert!(matches!(
            Database::open(&path).await,
            Err(StartupError::ForeignDatabase)
        ));
        let db = SqlitePoolOptions::new()
            .connect_with(SqliteConnectOptions::new().filename(&path))
            .await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='sqliteX'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(count, 1);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_view_only_database_without_changing_ownership_or_schema() -> sqlx::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("foreign.db");
        let db = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await?;
        sqlx::query("CREATE VIEW foreign_view AS SELECT 1 AS value")
            .execute(&db)
            .await?;
        db.close().await;
        assert!(matches!(
            Database::open(&path).await,
            Err(StartupError::ForeignDatabase)
        ));
        let db = SqlitePoolOptions::new()
            .connect_with(SqliteConnectOptions::new().filename(&path))
            .await?;
        let application_id: i64 = sqlx::query_scalar("PRAGMA application_id")
            .fetch_one(&db)
            .await?;
        let views: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_schema WHERE type='view' AND name='foreign_view'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(application_id, 0);
        assert_eq!(views, 1);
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
