use std::{fs, io, sync::Arc};

use tokio::task::spawn_blocking;

use crate::recovery::{StoreError, prune_files, sync_directory};

use super::{STAGING, Store};

impl Store {
    pub(super) async fn mark_upload(&self, digest: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO firmware_pending_uploads (sha256) VALUES (?) ON CONFLICT DO NOTHING",
        )
        .bind(digest)
        .execute(&self.database)
        .await?;
        Ok(())
    }

    pub(super) async fn reclaim(&self, failed_digest: Option<&str>) -> Result<(), StoreError> {
        if failed_digest.is_none() {
            prune_files(self.directory.to_path_buf(), Some(STAGING), |_| false).await?;
        }
        let candidates: Vec<String> = sqlx::query_scalar(
            "SELECT sha256 FROM firmware_pending_uploads AS pending
             WHERE (?1 IS NULL OR sha256 = ?1)
               AND NOT EXISTS (SELECT 1 FROM firmware_artifacts WHERE sha256 = pending.sha256)",
        )
        .bind(failed_digest)
        .fetch_all(&self.database)
        .await?;
        if !candidates.is_empty() {
            let directory = Arc::clone(&self.directory);
            spawn_blocking(move || {
                for digest in candidates {
                    match fs::remove_file(directory.join(digest)) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
                sync_directory(&directory)
            })
            .await??;
        }
        sqlx::query("DELETE FROM firmware_pending_uploads WHERE ?1 IS NULL OR sha256 = ?1")
            .bind(failed_digest)
            .execute(&self.database)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Write, path::Path};

    use axum::{Extension, body::Body, extract::State, http::header};
    use sha2::{Digest, Sha256};

    use crate::{
        auth::{Admin, InventoryActor},
        bootstrap::storage::Database,
        firmware::{Error, hex_digest, prepare, publish, upload},
        recovery::SecretStore,
    };

    use super::*;

    async fn open_recovery(root: &Path, db_path: &Path) -> SecretStore {
        let database = Database::open(db_path).await.unwrap();
        SecretStore::open(
            database.pool().clone(),
            root.join("keys"),
            root.join("backups"),
        )
        .await
        .unwrap()
    }

    async fn marker_count(store: &Store) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM firmware_pending_uploads")
            .fetch_one(&store.database)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn startup_keeps_copied_unmarked_blobs_without_metadata() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("data/manager.db");
        let recovery = open_recovery(root.path(), &db_path).await;
        let directory = prepare(&db_path.with_extension("db.firmware")).unwrap();
        let content = b"copied firmware";
        let copied = directory.join(hex_digest(Sha256::new_with_prefix(content)));
        fs::write(&copied, content).unwrap();

        Store::open(recovery, &db_path).await.unwrap();

        assert_eq!(fs::read(copied).unwrap(), content);
    }

    #[tokio::test]
    async fn startup_reclaims_only_marked_blobs_without_metadata_with_a_corrupt_backup() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("data/manager.db");
        let recovery = open_recovery(root.path(), &db_path).await;
        let admin = Admin::for_test();
        let key = recovery.setup(false).await.unwrap();
        recovery.verify(&key, &admin).await.unwrap();
        let id = recovery.export(1, admin).await.unwrap();
        fs::write(recovery.export_path(id).await.unwrap(), b"corrupt backup").unwrap();

        let store = Store::open(recovery, &db_path).await.unwrap();
        let live = "a".repeat(64);
        let pending = "b".repeat(64);
        sqlx::query(
            "INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, 'live.bin', 1)",
        )
        .bind(&live)
        .execute(&store.database)
        .await
        .unwrap();
        for digest in [&live, &pending] {
            store.mark_upload(digest).await.unwrap();
            fs::write(store.directory.join(digest), b"x").unwrap();
        }

        let recovery = open_recovery(root.path(), &db_path).await;
        let reopened = Store::open(recovery, &db_path).await.unwrap();
        assert!(!reopened.directory.join(pending).exists());
        assert!(reopened.directory.join(live).is_file());
        assert_eq!(marker_count(&reopened).await, 0);
    }

    #[tokio::test]
    async fn failed_upload_reclaims_its_blob_and_preserves_a_preexisting_blob() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("data/manager.db");
        let recovery = open_recovery(root.path(), &db_path).await;
        let store = Store::open(recovery, &db_path).await.unwrap();
        sqlx::query(
            "CREATE TRIGGER reject_artifact BEFORE INSERT ON firmware_artifacts
             BEGIN SELECT RAISE(ABORT, 'test write failure'); END",
        )
        .execute(&store.database)
        .await
        .unwrap();

        let digest = hex_digest(Sha256::new_with_prefix(b"test"));
        let path = store.directory.join(&digest);
        let mut staged = tempfile::NamedTempFile::new_in(&store.directory).unwrap();
        staged.write_all(b"test").unwrap();

        let actor = InventoryActor::for_test();
        let failed = publish(
            &store,
            crate::firmware::Publication::Upload(&actor),
            staged.into_temp_path(),
            "test.bin",
            &digest,
            4,
        )
        .await;
        assert!(matches!(failed, Err(Error::Database(_))));
        assert_eq!(fs::read(&path).unwrap(), b"test");
        assert_eq!(marker_count(&store).await, 1);
        store.reclaim(Some(&digest)).await.unwrap();
        assert!(!path.exists());

        let request = || {
            axum::http::Request::builder()
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=fw")
                .body(Body::from(format!(
                    "--fw\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.bin\"\r\n\r\ntest\r\n\
                     --fw\r\nContent-Disposition: form-data; name=\"sha256\"\r\n\r\n{digest}\r\n--fw--\r\n"
                )))
                .unwrap()
        };

        for preexisting in [false, true] {
            if preexisting {
                fs::write(&path, b"test").unwrap();
            }
            let result = upload(State(store.clone()), Extension(actor.clone()), request()).await;
            assert!(matches!(result, Err(Error::Database(_))));
            assert_eq!(path.exists(), preexisting);
            assert_eq!(marker_count(&store).await, 0);
        }

        sqlx::query("DROP TRIGGER reject_artifact")
            .execute(&store.database)
            .await
            .unwrap();
        fs::remove_file(&path).unwrap();
        let response = upload(State(store.clone()), Extension(actor), request())
            .await
            .unwrap();
        assert_eq!(response.0["sha256"], digest);
        assert_eq!(fs::read(path).unwrap(), b"test");
        assert_eq!(marker_count(&store).await, 0);
    }
}
