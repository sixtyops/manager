use std::collections::HashSet;

use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};

use crate::recovery::{StoreError, prune_files};

use super::{STAGING, Store, policy};

impl Store {
    pub(super) async fn reclaim(&self, failed_digest: Option<String>) -> Result<(), StoreError> {
        let directory = self.directory.to_path_buf();
        if failed_digest.is_none() {
            prune_files(directory.clone(), Some(STAGING), |_| false).await?;
        }
        let mut entries = tokio::fs::read_dir(&directory).await?;
        let mut candidates = HashSet::new();
        while let Some(entry) = entries.next_entry().await? {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if policy::digest(&name) && failed_digest.as_ref().is_none_or(|digest| *digest == name)
            {
                candidates.insert(name);
            }
        }
        if candidates.is_empty() {
            return Ok(());
        }
        let live = sqlx::query_scalar::<_, String>("SELECT sha256 FROM firmware_artifacts")
            .fetch_all(&self.database)
            .await?;
        for digest in live {
            candidates.remove(&digest);
        }
        if candidates.is_empty() {
            return Ok(());
        }

        let backups = sqlx::query_scalar::<_, i64>("SELECT operation_id FROM backup_exports")
            .fetch_all(&self.database)
            .await?;
        for id in backups {
            let path = self.recovery.export_path(id).await?;
            if !tokio::fs::try_exists(&path).await? {
                continue;
            }
            let options = SqliteConnectOptions::new()
                .filename(path)
                .read_only(true)
                .immutable(true)
                .pragma("trusted_schema", "OFF");
            let mut backup = SqliteConnection::connect_with(&options).await?;
            let has_artifacts: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                 WHERE type = 'table' AND name = 'firmware_artifacts')",
            )
            .fetch_one(&mut backup)
            .await?;
            if has_artifacts {
                for digest in
                    sqlx::query_scalar::<_, String>("SELECT sha256 FROM firmware_artifacts")
                        .fetch_all(&mut backup)
                        .await?
                {
                    candidates.remove(&digest);
                }
            }
            if candidates.is_empty() {
                return Ok(());
            }
        }
        prune_files(directory, None, move |name| candidates.contains(name)).await
    }
}

#[cfg(test)]
mod tests {
    use axum::{Extension, body::Body, extract::State, http::header};
    use sha2::{Digest, Sha256};

    use crate::{
        auth::{Admin, InventoryActor},
        bootstrap::storage::Database,
        recovery::SecretStore,
    };

    use super::*;
    use crate::firmware::{Error, hex_digest, upload};

    #[tokio::test]
    async fn reclaims_failed_and_abandoned_blobs_but_keeps_live_and_backed_up_blobs() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("data/manager.db");
        let db = Database::open(&db_path).await.unwrap();
        let recovery = SecretStore::open(
            db.pool().clone(),
            root.path().join("keys"),
            root.path().join("backups"),
        )
        .await
        .unwrap();
        let store = Store::open(recovery.clone(), &db_path).await.unwrap();

        let admin = Admin::for_test();
        let key = recovery.setup(false).await.unwrap();
        recovery.verify(&key, &admin).await.unwrap();
        let live = "a".repeat(64);
        let backed_up = "b".repeat(64);
        let abandoned = "c".repeat(64);
        sqlx::query(
            "INSERT INTO firmware_artifacts (sha256, filename, size)
             VALUES (?, 'live.bin', 1), (?, 'backup.bin', 1)",
        )
        .bind(&live)
        .bind(&backed_up)
        .execute(db.pool())
        .await
        .unwrap();
        recovery.export(1, admin).await.unwrap();
        sqlx::query("DELETE FROM firmware_artifacts WHERE sha256 = ?")
            .bind(&backed_up)
            .execute(db.pool())
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER reject_artifact BEFORE INSERT ON firmware_artifacts
             BEGIN SELECT RAISE(ABORT, 'test write failure'); END",
        )
        .execute(db.pool())
        .await
        .unwrap();

        for name in [&live, &backed_up, &abandoned] {
            std::fs::write(store.directory.join(name), b"x").unwrap();
        }
        let digest = hex_digest(Sha256::new_with_prefix(b"test"));
        let request = axum::http::Request::builder()
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=fw")
            .body(Body::from(format!(
                "--fw\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.bin\"\r\n\r\ntest\r\n\
                 --fw\r\nContent-Disposition: form-data; name=\"sha256\"\r\n\r\n{digest}\r\n--fw--\r\n"
            )))
            .unwrap();
        let result = upload(
            State(store.clone()),
            Extension(InventoryActor::for_test()),
            request,
        )
        .await;
        assert!(matches!(result, Err(Error::Database(_))));
        assert!(!store.directory.join(digest).exists());

        let reopened = Store::open(recovery, &db_path).await.unwrap();
        assert!(!reopened.directory.join(abandoned).exists());
        assert!(reopened.directory.join(live).is_file());
        assert!(reopened.directory.join(backed_up).is_file());
    }
}
