use super::*;

async fn body(response: reqwest::Response) -> Value {
    serde_json::from_slice(&response.bytes().await.unwrap()).unwrap()
}

#[tokio::test]
async fn retry_poll_schedules_once_and_reports_the_deadline_in_topology() {
    let dir = tempfile::tempdir().unwrap();
    let (inventory, actor, site) = inventory(&dir).await;
    let id = inventory
        .change(&actor, Change::SaveDevice(None, device(site)))
        .await
        .unwrap();
    let db = inventory.store.database.clone();
    sqlx::query("UPDATE devices SET next_poll_at = 2000000000, last_error = 'authentication_failed' WHERE id = ?")
        .bind(id).execute(&db).await.unwrap();
    let server = SocketServer::start(inventory).await;
    let origin = format!("http://{}", server.address);
    let (client, cookie) = server.login().await;
    let topology = client
        .get(format!("{origin}/api/topology"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        body(topology).await["sites"][0]["aps"][0]["next_poll_at"],
        2_000_000_000
    );
    let retry = || {
        client
            .post(format!("{origin}/api/devices/{id}/retry-poll"))
            .header(header::ORIGIN, &origin)
            .header(header::COOKIE, &cookie)
            .send()
    };
    let response = retry().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body(response).await,
        json!({"status":"scheduled","device_id":id})
    );
    let limited = retry().await.unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body(limited).await,
        json!({"detail":"Wait 15 seconds between poll retries."})
    );
    let row: (i64, String) =
        sqlx::query_as("SELECT next_poll_at, last_error FROM devices WHERE id = ?")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(row, (0, "authentication_failed".into()));
    let events: Vec<String> = sqlx::query_scalar("SELECT actor FROM audit_events WHERE action = 'device.poll_retry_scheduled' AND target = ?")
        .bind(id.to_string()).fetch_all(&db).await.unwrap();
    assert_eq!(events, ["alex.smith"]);
    sqlx::query("UPDATE devices SET poll_retry_after_ms = 0 WHERE id = ?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(retry().await.unwrap().status(), StatusCode::OK);
    server.stop().await;
}

#[tokio::test]
async fn retry_poll_requires_same_origin_admin_and_eligible_device() {
    let dir = tempfile::tempdir().unwrap();
    let (inventory, actor, site) = inventory(&dir).await;
    let id = inventory
        .change(&actor, Change::SaveDevice(None, device(site)))
        .await
        .unwrap();
    let db = inventory.store.database.clone();
    let server = SocketServer::start(inventory).await;
    let origin = format!("http://{}", server.address);
    let (client, cookie) = server.login().await;
    let post = |id| client.post(format!("{origin}/api/devices/{id}/retry-poll"));
    let retry = |id| {
        post(id)
            .header(header::ORIGIN, &origin)
            .header(header::COOKIE, &cookie)
            .send()
    };
    assert_eq!(
        post(id)
            .header(header::ORIGIN, &origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(id)
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "https://other.example")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(retry(id + 1).await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(retry(id).await.unwrap().status(), StatusCode::CONFLICT);
    sqlx::query("UPDATE devices SET pending_fingerprint = zeroblob(32), last_error = 'trust_pending', next_poll_at = 123 WHERE id = ?")
        .bind(id).execute(&db).await.unwrap();
    assert_eq!(retry(id).await.unwrap().status(), StatusCode::CONFLICT);
    sqlx::query("UPDATE users SET role = 'operator'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(retry(id).await.unwrap().status(), StatusCode::FORBIDDEN);
    let next: i64 = sqlx::query_scalar("SELECT next_poll_at FROM devices WHERE id = ?")
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(next, 123);
    server.stop().await;
}
