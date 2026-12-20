use axum::{
    Router, ServiceExt, body::Body, extract::Request, http::StatusCode, response::Response,
};
use serde_json::Value;

use super::{
    Digest, Sha256, SigningKey, URL_SAFE_NO_PAD, Url, assertion_body, insert_test_key, json,
    response_json, signed_assertion, verify_assertion,
};
use crate::{
    arming::reveal_router, auth, recovery::SecretStore, secrets::rotation::tests as rotation,
};
use base64::Engine;

const ORIGIN: &str = "https://manager.example";
const PATH: &str = "/api/devices/1/credential/reveal";
const CHALLENGE: &str = "/api/devices/1/credential/reveal/challenge";
const REASON: &str = "Recover field access";

struct Fixture {
    _root: tempfile::TempDir,
    store: SecretStore,
    key: SigningKey,
    key_id: i64,
    app: Router,
}

impl Fixture {
    async fn new() -> Self {
        let (root, store) = rotation::fixture().await;
        let pool = &store.database;
        sqlx::query(
            "INSERT INTO users(id,username,password_hash,role) VALUES
            (1,'first-admin','','admin'), (2,'second-admin','','admin'), (3,'viewer','','viewer')",
        )
        .execute(pool)
        .await
        .unwrap();
        for id in 1..=3 {
            sqlx::query("INSERT INTO sessions VALUES (?,?,unixepoch()+60,NULL)")
                .bind(Sha256::digest(id.to_string().repeat(43)).to_vec())
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }
        let key = SigningKey::from_bytes((&[17u8; 32]).into()).unwrap();
        let key_id = insert_test_key(pool, 1, b"primary", &key).await;
        let origin = Url::parse(ORIGIN).unwrap();
        let app = auth::router(
            pool.clone(),
            &origin,
            false,
            reveal_router(store.clone(), &origin),
            Router::new().route("/inventory", axum::routing::get(|| async {})),
        );
        Self {
            _root: root,
            store,
            key,
            key_id,
            app,
        }
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement)
            .execute(&self.store.database)
            .await
            .unwrap();
    }

    async fn send(&self, path: &str, input: &Value, user: i64, origin: &str) -> Response {
        async fn dispatch(
            mut app: impl ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
            request: Request,
        ) -> Response {
            app.call(request).await.unwrap()
        }
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header(
                "cookie",
                format!("__Host-session_id={}", user.to_string().repeat(43)),
            )
            .header("origin", origin)
            .header("content-type", "application/json")
            .body(Body::from(input.to_string()))
            .unwrap();
        dispatch(self.app.clone(), request).await
    }

    async fn post(&self, path: &str, input: &Value) -> Response {
        self.send(path, input, 1, ORIGIN).await
    }

    async fn proof(&self, count: u32) -> Value {
        let response = self
            .post(CHALLENGE, &json!({"reason":format!("  {REASON}  ")}))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let challenge = response_json(response).await;
        assert_eq!(
            challenge["allow_credentials"],
            json!([URL_SAFE_NO_PAD.encode(b"primary")])
        );
        json!({"reason":REASON, "assertion":assertion_body(&challenge, b"primary", &self.key, count)})
    }

    async fn events(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT detail_json FROM audit_events WHERE action='secret.revealed' ORDER BY id",
        )
        .fetch_all(&self.store.database)
        .await
        .unwrap()
    }

    async fn refused(&self, response: Response, status: StatusCode) {
        assert_eq!(response.status(), status);
        let body = response_json(response).await;
        assert!(!body.to_string().contains(rotation::OLD_MARKER));
        assert!(body.get("password").is_none() && body.get("pending_new_password").is_none());
        assert_eq!(self.events().await.len(), 0);
    }
}

#[tokio::test]
async fn active_only_commits_signed_chain_and_rejects_replay() {
    let f = Fixture::new().await;
    f.store
        .stage_secret("radio", b"unrelated pending")
        .await
        .unwrap();
    let proof = f.proof(0).await;
    let response = f.post(PATH, &proof).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["pragma"], "no-cache");
    let result = response_json(response).await;
    let matches_expected = result
        == json!({"device_id":1,"ip":"127.0.0.1","secret_id":"radio","active_version":1,
        "username":"admin","password":rotation::OLD_MARKER});
    assert!(matches_expected);
    let events = f.events().await;
    assert_eq!(events.len(), 1);
    assert!(!events[0].contains(rotation::OLD_MARKER));
    let mut detail: Value = serde_json::from_str(&events[0]).unwrap();
    assert_eq!(detail["actor"], "first-admin");
    assert_eq!(detail["device_id"], 1);
    assert_eq!(detail["ip"], "127.0.0.1");
    assert_eq!(detail["secret_id"], "radio");
    assert_eq!(detail["active_version"], 1);
    assert!(detail["pending_new_version"].is_null());
    assert_eq!(detail["reason"], REASON);
    assert_eq!(
        detail.as_object_mut().unwrap().remove("key_id"),
        Some(json!(f.key_id))
    );
    let assertion = detail.as_object_mut().unwrap().remove("assertion").unwrap();
    let decode = |v: &Value| URL_SAFE_NO_PAD.decode(v.as_str().unwrap()).unwrap();
    let client = decode(&assertion["client_data_json"]);
    let data: Value = serde_json::from_slice(&client).unwrap();
    let challenge = decode(&data["challenge"]);
    assert_eq!(
        &challenge[32..],
        Sha256::digest(detail.to_string()).as_slice()
    );
    verify_assertion(
        &Url::parse(ORIGIN).unwrap(),
        &challenge,
        &client,
        &decode(&assertion["authenticator_data"]),
        &decode(&assertion["signature"]),
        f.key.verifying_key().to_sec1_point(false).as_bytes(),
        0,
    )
    .unwrap();
    assert_eq!(f.post(PATH, &proof).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(f.events().await.len(), 1);
    assert_eq!(
        f.post(PATH, &f.proof(1).await).await.status(),
        StatusCode::OK
    );
    let next: Value = serde_json::from_str(&f.events().await[1]).unwrap();
    assert_eq!(
        next["previous_sha256"],
        URL_SAFE_NO_PAD.encode(Sha256::digest(&events[0]))
    );
    let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM armed_grants")
        .fetch_one(&f.store.database)
        .await
        .unwrap();
    assert_eq!(grants, 0);
}

#[tokio::test]
async fn quarantine_requires_fresh_touch_for_both_versions_and_ends_at_resolution() {
    let f = Fixture::new().await;
    let stale = f.proof(1).await;
    let fence = f
        .store
        .stage_with_profile(&rotation::request(2), rotation::PROVEN)
        .await
        .unwrap();
    f.store
        .mark_password_dispatched(&fence, "first-admin")
        .await
        .unwrap();
    f.sql("UPDATE password_rotations SET state='recovery_pending'")
        .await;
    f.refused(f.post(PATH, &stale).await, StatusCode::FORBIDDEN)
        .await;
    let expected = rotation::staged_password(&f.store, 2).await;
    let response = f.post(PATH, &f.proof(2).await).await;
    assert_eq!(response.status(), StatusCode::OK);
    let result = response_json(response).await;
    assert!(
        result["password"] == rotation::OLD_MARKER && result["pending_new_password"] == expected
    );
    assert_eq!(result["active_version"], 1);
    assert_eq!(result["pending_new_version"], 2);
    let events = f.events().await;
    assert_eq!(events.len(), 1);
    assert!(!events[0].contains(rotation::OLD_MARKER) && !events[0].contains(&expected));
    let detail: Value = serde_json::from_str(&events[0]).unwrap();
    assert_eq!(detail["active_version"], 1);
    assert_eq!(detail["pending_new_version"], 2);
    f.store
        .commit_password_no_effect(&fence, "first-admin")
        .await
        .unwrap();
    let result = response_json(f.post(PATH, &f.proof(3).await).await).await;
    assert!(
        result["password"] == rotation::OLD_MARKER && result.get("pending_new_password").is_none()
    );
}

#[tokio::test]
async fn requires_admin_origin_reason_and_assertion() {
    let f = Fixture::new().await;
    let proof = f.proof(1).await;
    for path in [PATH, CHALLENGE] {
        for (user, origin, status) in [
            (0, ORIGIN, StatusCode::UNAUTHORIZED),
            (3, ORIGIN, StatusCode::FORBIDDEN),
            (1, "https://wrong.example", StatusCode::FORBIDDEN),
        ] {
            f.refused(f.send(path, &proof, user, origin).await, status)
                .await;
        }
        for reason in ["  \t ".to_string(), "a".repeat(513)] {
            let mut invalid = proof.clone();
            invalid["reason"] = json!(reason);
            f.refused(f.post(path, &invalid).await, StatusCode::BAD_REQUEST)
                .await;
        }
    }
    f.refused(
        f.post(PATH, &json!({"reason":REASON})).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    f.refused(f.send(PATH, &proof, 2, ORIGIN).await, StatusCode::FORBIDDEN)
        .await;
}

#[tokio::test]
async fn rejects_wrong_device_reason_version_and_expiry() {
    let f = Fixture::new().await;
    let proof = f.proof(1).await;
    f.store.stage_secret("other", b"{}").await.unwrap();
    f.store.verify_secret("other", 1).await.unwrap();
    f.sql(
        "INSERT INTO devices(ip,site_id,vendor,model,role,secret_id,secret_version)
        VALUES('127.0.0.2',1,'test','test','ap','other',1)",
    )
    .await;
    f.refused(
        f.post("/api/devices/2/credential/reveal", &proof).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    let mut wrong = proof.clone();
    wrong["reason"] = json!("Another reason");
    f.refused(f.post(PATH, &wrong).await, StatusCode::FORBIDDEN)
        .await;
    f.sql("UPDATE arming_challenges SET expires_at=unixepoch()")
        .await;
    f.refused(f.post(PATH, &proof).await, StatusCode::FORBIDDEN)
        .await;
    let proof = f.proof(1).await;
    f.store.stage_secret("radio", b"{}").await.unwrap();
    f.store.verify_secret("radio", 2).await.unwrap();
    f.sql("UPDATE devices SET secret_version=2 WHERE id=1")
        .await;
    f.refused(f.post(PATH, &proof).await, StatusCode::FORBIDDEN)
        .await;
}

#[tokio::test]
async fn rejects_revoked_unattested_foreign_backup_and_bench_keys() {
    let f = Fixture::new().await;
    let proof = f.proof(1).await;
    let mut backup = proof.clone();
    let assertion = &mut backup["assertion"];
    let challenge: Vec<u8> = sqlx::query_scalar("SELECT challenge FROM arming_challenges")
        .fetch_one(&f.store.database)
        .await
        .unwrap();
    let (_, auth, sig) = signed_assertion(0x0d, 1, ORIGIN, &challenge, &f.key);
    assertion["authenticator_data"] = json!(URL_SAFE_NO_PAD.encode(auth));
    assertion["signature"] = json!(URL_SAFE_NO_PAD.encode(sig));
    f.refused(f.post(PATH, &backup).await, StatusCode::FORBIDDEN)
        .await;
    for sql in [
        "UPDATE hardware_keys SET user_id=2",
        "UPDATE hardware_keys SET user_id=1,hardware_attested=0",
        "UPDATE hardware_keys SET dev_bench_key=1",
        "UPDATE hardware_keys SET dev_bench_key=0,hardware_attested=1,revoked_at=unixepoch()",
    ] {
        f.sql(sql).await;
        f.refused(f.post(PATH, &proof).await, StatusCode::FORBIDDEN)
            .await;
        f.refused(
            f.post(CHALLENGE, &json!({"reason":REASON})).await,
            StatusCode::FORBIDDEN,
        )
        .await;
    }
}

#[tokio::test]
async fn audit_failure_never_returns_password() {
    let f = Fixture::new().await;
    let proof = f.proof(1).await;
    f.sql(
        "CREATE TRIGGER reject_reveal BEFORE INSERT ON audit_events
         WHEN NEW.action='secret.revealed' BEGIN SELECT RAISE(ABORT,'audit unavailable'); END",
    )
    .await;
    f.refused(f.post(PATH, &proof).await, StatusCode::SERVICE_UNAVAILABLE)
        .await;
}

#[tokio::test]
async fn simultaneous_replay_commits_only_once() {
    let f = Fixture::new().await;
    let proof = f.proof(0).await;
    let (a, b) = tokio::join!(f.post(PATH, &proof), f.post(PATH, &proof));
    let mut statuses = [a.status(), b.status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::FORBIDDEN]);
    assert_eq!(f.events().await.len(), 1);
}

#[tokio::test]
async fn reason_cannot_copy_the_password_to_audit() {
    let f = Fixture::new().await;
    let reason = format!("Check {}", rotation::OLD_MARKER);
    let challenge = response_json(f.post(CHALLENGE, &json!({"reason":reason})).await).await;
    let proof =
        json!({"reason":reason,"assertion":assertion_body(&challenge, b"primary", &f.key, 1)});
    f.refused(f.post(PATH, &proof).await, StatusCode::BAD_REQUEST)
        .await;
}
