use super::*;

#[tokio::test]
async fn restore_during_a_download_blocks_publication() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let gate = RwLock::new(());
    let scheduled = ScheduledSync::capture(&gate, &store).await.unwrap();
    let source = Feed::TACHYON_FEED.0;
    let mut rows = source.parse(&source.families()[0], TNA).unwrap();
    let row = &mut rows[0];
    row.checksum = hex_digest(Sha256::new_with_prefix(b"abc"));
    let name = binary_name(source, &row.url).unwrap();
    let (started, streaming) = tokio::sync::oneshot::channel();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let stream = futures_util::stream::once(async move {
        started.send(()).unwrap();
        finished.await.unwrap();
        Ok::<_, std::io::Error>("abc")
    });
    let remote = axum::http::Response::new(reqwest::Body::wrap_stream(stream)).into();
    let install = row.install(&store, None, name, remote, Some(&scheduled));
    let restore = async {
        streaming.await.unwrap();
        let _restore = gate.try_write().unwrap();
        let _io = store.io_permit.try_acquire().unwrap();
        sqlx::query(
            "INSERT INTO recovery_restores(operation_id,backup_id,generation) VALUES(1,1,1)",
        )
        .execute(&store.database)
        .await
        .unwrap();
        finish.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(install, restore);
    assert!(matches!(result, Err(Error::Busy)));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM firmware_artifacts")
        .fetch_one(&store.database)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let scheduled = ScheduledSync::capture(&gate, &store).await.unwrap();
    row.install(&store, None, name, response("abc"), Some(&scheduled))
        .await
        .unwrap();
}
