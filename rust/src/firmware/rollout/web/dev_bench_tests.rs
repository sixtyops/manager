use super::*;
use crate::{bootstrap::storage::Database, recovery::SecretStore};
use sha2::{Digest, Sha256};

async fn bench_store() -> (tempfile::TempDir, Store) {
    let root = tempfile::tempdir().unwrap();
    let db_path = root.path().join("data/manager.db");
    let database = Database::open(&db_path).await.unwrap();
    let recovery = SecretStore::open(
        database.pool().clone(),
        root.path().join("keys"),
        root.path().join("backups"),
    )
    .await
    .unwrap();
    let store = Store::open(recovery, &db_path).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO sites(id,name) VALUES(1,'lab');
         INSERT INTO secret_versions VALUES ('fixture-ap',1,'verified',1,'fixture'),('fixture-cpe',1,'verified',1,'fixture');
         INSERT INTO devices(id,site_id,ip,vendor,model,role,verified_serial,pinned_fingerprint,firmware_version,secret_id,secret_version)
            VALUES (4,1,'192.0.2.4','cambium','ePMP AC','ap','ap',zeroblob(32),'4.6.2STA','fixture-ap',1);
         INSERT INTO devices(id,site_id,ip,vendor,model,role,parent_device_id,verified_serial,pinned_fingerprint,firmware_version,secret_id,secret_version)
            VALUES (6,1,'192.0.2.6','cambium','ePMP AC','cpe',4,'cpe',zeroblob(32),'5.11.1','fixture-cpe',1);
         INSERT INTO settings(key,value) VALUES ('schedule_enabled','true'),
            ('schedule_days','mon,tue,wed,thu,fri,sat,sun'),('timezone','UTC'),
            ('schedule_start_hour','3'),('schedule_end_hour','5');",
    )
    .execute(&store.database)
    .await
    .unwrap();
    (root, store)
}

#[tokio::test]
async fn explicit_dev_bench_can_plan_two_ap_hops_in_one_window() {
    let (_root, store) = bench_store().await;
    let mut previous_window = None;
    for (running, version) in [("4.6.2STA", "4.7.1"), ("4.7.1", "4.8.0")] {
        let sha = super::super::super::hex_digest(Sha256::new_with_prefix(version));
        tokio::fs::write(store.directory.join(&sha), version)
            .await
            .unwrap();
        sqlx::query("INSERT INTO firmware_artifacts(sha256,filename,size) VALUES(?,?,?)")
            .bind(&sha)
            .bind(format!("ePMP-AC-v{version}.img"))
            .bind(i64::try_from(version.len()).unwrap())
            .execute(&store.database)
            .await
            .unwrap();
        sqlx::query("INSERT INTO firmware_approvals(sha256,vendor,model,running_version,target_version) VALUES(?,'cambium','ePMP AC',?,?)")
            .bind(&sha).bind(running).bind(version).execute(&store.database).await.unwrap();
        sqlx::query("UPDATE devices SET firmware_version=? WHERE id=4")
            .bind(running)
            .execute(&store.database)
            .await
            .unwrap();

        let request = || {
            Json(CreateRollout {
                sha256: sha.clone(),
                device_ids: vec![4],
                window_key: String::new(),
                cutoff_utc_ms: 0,
                ramp_ordinal: 1,
                scheduled: true,
            })
        };
        let admin = Extension(Admin::for_test());
        assert!(
            create_rollout(State(store.clone()), admin.clone(), request())
                .await
                .is_err()
        );
        let (status, Json(rollout)) = create_rollout(
            State(store.clone().with_dev_firmware_bench(true)),
            admin,
            request(),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(rollout["scheduled"], true);
        assert_eq!(rollout["members"].as_array().unwrap().len(), 1);
        assert_eq!(rollout["members"][0]["device_id"], 4);
        let id = rollout["id"].as_i64().unwrap();
        let versions: (String, String) = sqlx::query_as(
            "SELECT starting_version,target_version FROM firmware_rollout_devices WHERE rollout_id=? AND device_id=4",
        ).bind(id).fetch_one(&store.database).await.unwrap();
        assert_eq!(versions, (running.to_owned(), version.to_owned()));

        if let Some(window) = &previous_window {
            assert_eq!(&rollout["window_key"], window);
        }
        previous_window = Some(rollout["window_key"].clone());
        if version == "4.8.0" {
            sqlx::query(
                "UPDATE firmware_rollouts SET status='cancelled',held_reason='failed' WHERE id=?",
            )
            .bind(id)
            .execute(&store.database)
            .await
            .unwrap();
            let (status, Json(error)) = create_rollout(
                State(store.clone().with_dev_firmware_bench(true)),
                Extension(Admin::for_test()),
                request(),
            )
            .await
            .unwrap_err();
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(
                error["detail"],
                "A prior scheduled firmware failure needs resolution."
            );
            break;
        }
        sqlx::query("UPDATE firmware_rollouts SET status='complete' WHERE id=?")
            .bind(id)
            .execute(&store.database)
            .await
            .unwrap();
    }
}
