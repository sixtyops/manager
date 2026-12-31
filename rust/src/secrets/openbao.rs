//! Optional Transit password source. Derivation is used only during staging.

use std::{sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, StatusCode, header::HeaderValue};
use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::Zeroizing;

use super::password::{
    DevicePassword, PasswordError, PasswordSource, SourceKey, SourceKind, encode_message,
};
use crate::{read_contract::tls, recovery::SecretStore};

const TOKEN_SECRET_ID: &str = "openbao-transit-token";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE: usize = 16 * 1024;

pub(crate) struct OpenBaoTransitSource<'a> {
    store: &'a SecretStore,
    client: Client,
    verifier: Arc<tls::PinVerifier>,
    endpoint: Url,
    key_name: String,
    key_version: i64,
    timeout: Duration,
}

#[derive(Serialize)]
struct HmacRequest {
    input: String,
    key_version: i64,
}

#[derive(Deserialize)]
struct HmacResponse {
    data: HmacData,
}

#[derive(Deserialize)]
struct HmacData {
    hmac: Zeroizing<String>,
}

impl<'a> OpenBaoTransitSource<'a> {
    pub(crate) fn new(
        store: &'a SecretStore,
        base_url: &str,
        key_name: &str,
        key_version: i64,
        pin: [u8; 32],
    ) -> Result<Self, PasswordError> {
        let mut endpoint = Url::parse(base_url).map_err(|_| PasswordError::InvalidInput)?;
        if endpoint.scheme() != "https"
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || endpoint.path() != "/"
            || base_url.contains(['@', '\\'])
            || base_url.chars().any(char::is_whitespace)
            || key_name.is_empty()
            || key_name.len() > 128
            || !key_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            || key_version < 1
        {
            return Err(PasswordError::InvalidInput);
        }
        endpoint.set_path(&format!("/v1/transit/hmac/{key_name}/sha2-256"));
        // The pinned client refuses redirects, proxies and automatic retries.
        let (client, verifier) =
            tls::client(Some(pin)).map_err(|_| transit_failure("transport"))?;
        Ok(Self {
            store,
            client,
            verifier,
            endpoint,
            key_name: key_name.to_owned(),
            key_version,
            timeout: TIMEOUT,
        })
    }

    fn request_failure(&self, error: &reqwest::Error) -> PasswordError {
        let reason = if error.is_timeout() {
            "timeout"
        } else if matches!(self.verifier.refusal.get(), Some(tls::Refusal::Changed)) {
            "pin_mismatch"
        } else {
            "transport"
        };
        transit_failure(reason)
    }

    async fn token(&self) -> Result<HeaderValue, PasswordError> {
        let bytes = self
            .store
            .secret_for_device(TOKEN_SECRET_ID, None)
            .await
            .map_err(|_| PasswordError::Unavailable)?;
        let token = Zeroizing::new(
            std::str::from_utf8(&bytes)
                .map_err(|_| PasswordError::Unavailable)?
                .to_owned(),
        );
        if token.is_empty() {
            return Err(PasswordError::Unavailable);
        }
        let mut header = HeaderValue::from_str(&token).map_err(|_| PasswordError::Unavailable)?;
        header.set_sensitive(true);
        Ok(header)
    }
}

impl PasswordSource for OpenBaoTransitSource<'_> {
    fn key(&self) -> SourceKey<'_> {
        SourceKey {
            kind: SourceKind::OpenBaoTransit,
            seed_id: Some(&self.key_name),
            key_version: self.key_version,
        }
    }

    async fn derive(
        &self,
        seed_id: &str,
        key_version: i64,
        slot: &str,
        purpose: &str,
        version: i64,
    ) -> Result<DevicePassword, PasswordError> {
        if seed_id != self.key_name || key_version != self.key_version {
            return Err(PasswordError::InvalidInput);
        }
        let body = serde_json::to_vec(&HmacRequest {
            input: STANDARD.encode(encode_message(slot, purpose, version)?),
            key_version,
        })
        .map_err(|_| PasswordError::InvalidInput)?;
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .timeout(self.timeout)
            .header(
                "X-Vault-Token",
                self.token()
                    .await
                    .map_err(|_| transit_failure("token_unavailable"))?,
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|error| self.request_failure(&error))?;
        if response.status() != StatusCode::OK {
            return Err(transit_failure(if response.status().is_redirection() {
                "redirect"
            } else {
                "http_status"
            }));
        }
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| self.request_failure(&error))?
        {
            if chunk.len() > MAX_RESPONSE - bytes.len() {
                return Err(transit_failure("malformed"));
            }
            bytes.extend_from_slice(&chunk);
        }
        password_from_response(&bytes, key_version)
    }
}

fn transit_failure(reason: &'static str) -> PasswordError {
    tracing::warn!(reason = reason, "OpenBao Transit derivation failed");
    PasswordError::Unavailable
}

fn password_from_response(bytes: &[u8], key_version: i64) -> Result<DevicePassword, PasswordError> {
    let response: HmacResponse =
        serde_json::from_slice(bytes).map_err(|_| transit_failure("malformed"))?;
    let (version, digest) = response
        .data
        .hmac
        .strip_prefix("vault:v")
        .and_then(|value| value.split_once(':'))
        .ok_or_else(|| transit_failure("malformed"))?;
    if version != key_version.to_string() {
        return Err(transit_failure("version_mismatch"));
    }
    let digest = Zeroizing::new(
        STANDARD
            .decode(digest)
            .map_err(|_| transit_failure("malformed"))?,
    );
    DevicePassword::from_digest(&digest).map_err(|_| transit_failure("malformed"))
}

#[cfg(test)]
mod tests {
    use std::{
        convert::Infallible,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use argon2::{Argon2, PasswordHasher, password_hash::SaltString};
    use axum::{
        Extension, ServiceExt,
        body::{Body, to_bytes},
    };
    use hyper::{Response, service::service_fn};
    use hyper_util::rt::TokioIo;
    use ring::hmac;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
    use sha2::{Digest, Sha256};
    use tokio::{net::TcpListener, task::JoinHandle};
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::{
        auth::Admin,
        secrets::rotation::{RotationError, tests as rotation},
    };

    const CERT: &[u8] = include_bytes!("../../../tests/fixtures/tls_probe/probe_cert.pem");
    const KEY: &[u8] = include_bytes!("../../../tests/fixtures/tls_probe/probe_key.pem");
    const TOKEN: &str = "synthetic-transit-token-marker";
    const SEED: &[u8] = b"fixture-seed-not-secret";
    const SERIAL: &str = "SN-FIXTURE-0001";
    const KEY_NAME: &str = "kdf-admin";
    const KEY_VERSION: i64 = 3;
    const GOLDEN: &str = "bwmo7lq7sovipqvxjawnmxtg";

    #[derive(Clone, Copy)]
    enum Reply {
        Success,
        Status(u16),
        Stall,
        WrongVersion,
        Malformed,
        Redirect,
    }

    struct Mock {
        url: String,
        pin: [u8; 32],
        task: JoinHandle<()>,
        received: Arc<AtomicUsize>,
        validated: Arc<AtomicUsize>,
    }

    impl Drop for Mock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Mock {
        fn expect_requests(&self, count: usize) {
            assert_eq!(self.received.load(Ordering::SeqCst), count);
            assert_eq!(self.validated.load(Ordering::SeqCst), count);
        }
    }

    async fn mock(reply: Reply, version: i64) -> Mock {
        let cert = CertificateDer::from_pem_slice(CERT).unwrap();
        let pin = Sha256::digest(&cert).into();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], PrivateKeyDer::from_pem_slice(KEY).unwrap())
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let received = Arc::new(AtomicUsize::new(0));
        let validated = Arc::new(AtomicUsize::new(0));
        let receive_count = Arc::clone(&received);
        let valid_count = Arc::clone(&validated);
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let Ok(stream) = acceptor.accept(socket).await else {
                return;
            };
            let service = service_fn(move |request| {
                let receive_count = Arc::clone(&receive_count);
                let valid_count = Arc::clone(&valid_count);
                async move {
                    receive_count.fetch_add(1, Ordering::SeqCst);
                    let response = mock_response(request, reply, version, &valid_count).await;
                    Ok::<_, Infallible>(response)
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
        Mock {
            url,
            pin,
            task,
            received,
            validated,
        }
    }

    async fn mock_response(
        request: hyper::Request<hyper::body::Incoming>,
        reply: Reply,
        version: i64,
        validated: &AtomicUsize,
    ) -> Response<Body> {
        assert_eq!(request.method(), hyper::Method::POST);
        assert_eq!(request.uri().path(), "/v1/transit/hmac/kdf-admin/sha2-256");
        assert!(
            request
                .headers()
                .get("X-Vault-Token")
                .is_some_and(|value| value == TOKEN)
        );
        let body = to_bytes(Body::new(request.into_body()), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["key_version"], KEY_VERSION);
        let message = STANDARD.decode(body["input"].as_str().unwrap()).unwrap();
        assert_eq!(message, encode_message(SERIAL, "admin", version).unwrap());
        validated.fetch_add(1, Ordering::SeqCst);
        let digest = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, SEED), &message);
        let value = STANDARD.encode(digest.as_ref());
        match reply {
            Reply::Success | Reply::WrongVersion => {
                let version = if matches!(reply, Reply::WrongVersion) {
                    KEY_VERSION + 1
                } else {
                    KEY_VERSION
                };
                Response::new(Body::from(
                    serde_json::json!({"data":{"hmac":format!("vault:v{version}:{value}")}})
                        .to_string(),
                ))
            }
            Reply::Status(code) => Response::builder()
                .status(code)
                .body(Body::from(TOKEN))
                .unwrap(),
            Reply::Stall => std::future::pending().await,
            Reply::Malformed => Response::new(Body::from(
                serde_json::json!({"data":{"hmac":TOKEN}}).to_string(),
            )),
            Reply::Redirect => Response::builder()
                .status(302)
                .header("location", "/redirected")
                .body(Body::from(TOKEN))
                .unwrap(),
        }
    }

    async fn store_token(store: &SecretStore) {
        let version = store
            .stage_secret(TOKEN_SECRET_ID, TOKEN.as_bytes())
            .await
            .unwrap();
        store.verify_secret(TOKEN_SECRET_ID, version).await.unwrap();
    }

    fn source<'a>(store: &'a SecretStore, mock: &Mock) -> OpenBaoTransitSource<'a> {
        OpenBaoTransitSource::new(store, &mock.url, KEY_NAME, KEY_VERSION, mock.pin).unwrap()
    }

    #[tokio::test]
    async fn transit_matches_python_golden_vector_and_local_derivation() {
        let (_root, store) = rotation::fixture().await;
        store_token(&store).await;
        let mock = mock(Reply::Success, 1).await;
        let transit = source(&store, &mock)
            .derive(KEY_NAME, KEY_VERSION, SERIAL, "admin", 1)
            .await
            .unwrap();
        mock.expect_requests(1);
        let version = store.stage_secret("kdf-seed:fixture", SEED).await.unwrap();
        store
            .verify_secret("kdf-seed:fixture", version)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO password_kdf_seeds (purpose, seed_id) VALUES ('admin', 'fixture')",
        )
        .execute(&store.database)
        .await
        .unwrap();
        assert_eq!(transit.expose(), GOLDEN);
        assert_eq!(
            transit.expose(),
            rotation::expected_password(&store, 1).await
        );
    }

    #[tokio::test]
    async fn transit_stages_encrypted_new_and_preserves_old_offline() {
        let (root, store, recovery_key) = rotation::fixture_with_key().await;
        store_token(&store).await;
        let mock = mock(Reply::Success, 1).await;
        let fence = store
            .stage_with_source(
                &rotation::request(2),
                rotation::PROVEN,
                &source(&store, &mock),
            )
            .await
            .unwrap();
        assert_eq!((fence.old_secret_version, fence.new_secret_version), (1, 2));
        assert_eq!(rotation::staged_password(&store, 2).await, GOLDEN);
        let tuple: (String, String, i64, i64, String) = sqlx::query_as("SELECT source, seed_id, key_version, new_version, state FROM password_rotations WHERE id = ?").bind(fence.id).fetch_one(&store.database).await.unwrap();
        assert_eq!(
            tuple,
            (
                "openbao_transit".into(),
                KEY_NAME.into(),
                KEY_VERSION,
                1,
                "staged".into()
            )
        );
        let ciphertext: String = sqlx::query_scalar(
            "SELECT ciphertext FROM secret_versions WHERE secret_id = 'radio' AND version = 2",
        )
        .fetch_one(&store.database)
        .await
        .unwrap();
        assert!(!ciphertext.contains(GOLDEN));
        let active: i64 = sqlx::query_scalar("SELECT secret_version FROM devices WHERE id = 1")
            .fetch_one(&store.database)
            .await
            .unwrap();
        assert_eq!(active, 1);
        mock.expect_requests(1);
        drop(mock);
        let admin = seed_admin(&store).await;
        store.export(11, admin.clone()).await.unwrap();
        let pool = store.database.clone();
        drop(store);
        let offline =
            SecretStore::open(pool, root.path().join("keys"), root.path().join("backups"))
                .await
                .unwrap();
        assert_eq!(rotation::staged_password(&offline, 2).await, GOLDEN);
        let old = offline.secret_for_device("radio", None).await.unwrap();
        assert!(
            std::str::from_utf8(&old)
                .unwrap()
                .contains(rotation::OLD_MARKER)
        );
        // Unresolved rotations must block restore. A proven cutover can be restored offline.
        let session =
            crate::auth::AdminSession::for_test(&offline.database, admin.username()).await;
        let restore = |backup_id, operation_id| {
            let app = crate::recovery::web::router(offline.clone())
                .layer(Extension(admin.clone()))
                .layer(Extension(session.clone()));
            let body = serde_json::json!({"backup_id":backup_id,"operation_id":operation_id,"recovery_key": &*recovery_key});
            send_request(
                app,
                hyper::Request::post(crate::recovery::web::ACTIVATE_PATH)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
        };
        assert_eq!(restore(11, 21).await.status(), StatusCode::CONFLICT);
        offline
            .mark_password_dispatched(&fence, "test-admin")
            .await
            .unwrap();
        offline
            .commit_password_cutover(&fence, "test-admin")
            .await
            .unwrap();
        offline.export(12, admin.clone()).await.unwrap();
        assert_eq!(restore(12, 22).await.status(), StatusCode::OK);
        let login = offline.secret_for_device("radio", None).await.unwrap();
        assert!(std::str::from_utf8(&login).unwrap().contains(GOLDEN));
        let preserved: (String, String, i64, i64, String) = sqlx::query_as(
            "SELECT source, seed_id, key_version, new_version, state FROM password_rotations WHERE id = ?"
        ).bind(fence.id).fetch_one(&offline.database).await.unwrap();
        assert_eq!(
            preserved,
            (
                "openbao_transit".into(),
                KEY_NAME.into(),
                KEY_VERSION,
                1,
                "succeeded".into()
            )
        );
    }

    async fn seed_admin(store: &SecretStore) -> Admin {
        let admin = Admin::for_test();
        let salt = SaltString::encode_b64(&[7; 16]).unwrap();
        let hash = Argon2::default()
            .hash_password(b"fixture-password", &salt)
            .unwrap()
            .to_string();
        sqlx::query(
            "INSERT INTO users (username, password_hash, role) VALUES ('test-admin', ?, 'admin')",
        )
        .bind(hash)
        .execute(&store.database)
        .await
        .unwrap();
        admin
    }

    async fn send_request(
        mut app: impl ServiceExt<hyper::Request<Body>, Response = Response<Body>, Error = Infallible>,
        request: hyper::Request<Body>,
    ) -> Response<Body> {
        app.call(request).await.unwrap()
    }

    async fn fails_closed(reply: Reply, bad_pin: bool) {
        let (_root, store) = rotation::fixture().await;
        store_token(&store).await;
        let server = mock(reply, 1).await;
        let mut source = OpenBaoTransitSource::new(
            &store,
            &server.url,
            KEY_NAME,
            KEY_VERSION,
            if bad_pin { [0; 32] } else { server.pin },
        )
        .unwrap();
        if matches!(reply, Reply::Stall) {
            source.timeout = Duration::from_secs(1);
        }
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(log.reopen().unwrap())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let error = store
            .stage_with_source(&rotation::request(2), rotation::PROVEN, &source)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            RotationError::Password(PasswordError::Unavailable)
        ));
        drop(guard);
        let reason = match reply {
            Reply::Success => "pin_mismatch",
            Reply::Status(_) => "http_status",
            Reply::Stall => "timeout",
            Reply::WrongVersion => "version_mismatch",
            Reply::Malformed => "malformed",
            Reply::Redirect => "redirect",
        };
        let output = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(
            output.matches("OpenBao Transit derivation failed").count(),
            1
        );
        assert!(output.contains(&format!("reason=\"{reason}\"")));
        assert!(!output.contains(TOKEN) && !output.contains("vault:v") && !output.contains(GOLDEN));
        assert!(!format!("{error:?} {error}").contains(TOKEN));
        let counter: (String, String, i64, i64) = sqlx::query_as(
            "SELECT source, seed_id, key_version, last_version FROM password_kdf_versions",
        )
        .fetch_one(&store.database)
        .await
        .unwrap();
        assert_eq!(
            counter,
            ("openbao_transit".into(), KEY_NAME.into(), KEY_VERSION, 1)
        );
        let counts: (i64, i64, i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM password_rotations), (SELECT count(*) FROM password_kdf_seeds), (SELECT count(*) FROM secret_versions WHERE secret_id = 'radio'), (SELECT secret_version FROM devices WHERE id = 1)").fetch_one(&store.database).await.unwrap();
        assert_eq!(counts, (0, 0, 1, 1));
        server.expect_requests(usize::from(!bad_pin));
        drop(server);
        let success = mock(Reply::Success, 2).await;
        let retry =
            OpenBaoTransitSource::new(&store, &success.url, KEY_NAME, KEY_VERSION, success.pin)
                .unwrap();
        store
            .stage_with_source(&rotation::request(2), rotation::PROVEN, &retry)
            .await
            .unwrap();
        success.expect_requests(1);
        let version: i64 = sqlx::query_scalar("SELECT new_version FROM password_rotations")
            .fetch_one(&store.database)
            .await
            .unwrap();
        assert_eq!(version, 2);
        assert_eq!(
            rotation::staged_password(&store, 2).await,
            "wvsx3jlo33m6qfojcmofy7cv"
        );
    }

    #[tokio::test]
    async fn invalid_endpoint_and_key_are_rejected() {
        let (_root, store) = rotation::fixture().await;
        for url in [
            "http://127.0.0.1",
            "https://user:pass@127.0.0.1",
            "https://@127.0.0.1",
            "https://127.0.0.1/?token=marker",
            "https://127.0.0.1/#marker",
            "https://127.0.0.1/path",
        ] {
            assert!(matches!(
                OpenBaoTransitSource::new(&store, url, KEY_NAME, KEY_VERSION, [1; 32]),
                Err(PasswordError::InvalidInput)
            ));
        }
        for key in ["", "../admin", "kdf/admin", "key%2fadmin"] {
            assert!(matches!(
                OpenBaoTransitSource::new(&store, "https://127.0.0.1", key, KEY_VERSION, [1; 32]),
                Err(PasswordError::InvalidInput)
            ));
        }
    }

    #[test]
    fn malformed_hmac_format_and_digest_are_rejected() {
        for value in [
            "vault:v03:AAAA",
            "vault:v3:bad!",
            "vault:v3:AAAA",
            "vault:v3:AAAA:AAAA",
            "vault:3:AAAA",
            "vault:v3:",
        ] {
            let reply = serde_json::json!({"data":{"hmac":value}}).to_string();
            assert_eq!(
                password_from_response(reply.as_bytes(), KEY_VERSION).err(),
                Some(PasswordError::Unavailable)
            );
        }
    }

    #[tokio::test]
    async fn http_500_burns_version_without_fallback() {
        fails_closed(Reply::Status(500), false).await;
    }
    #[tokio::test]
    async fn http_403_burns_version_without_fallback() {
        fails_closed(Reply::Status(403), false).await;
    }
    #[tokio::test]
    async fn timeout_burns_version_without_fallback() {
        fails_closed(Reply::Stall, false).await;
    }
    #[tokio::test]
    async fn wrong_key_version_burns_version_without_fallback() {
        fails_closed(Reply::WrongVersion, false).await;
    }
    #[tokio::test]
    async fn malformed_response_burns_version_without_fallback() {
        fails_closed(Reply::Malformed, false).await;
    }
    #[tokio::test]
    async fn redirect_burns_version_without_fallback() {
        fails_closed(Reply::Redirect, false).await;
    }
    #[tokio::test]
    async fn wrong_pin_burns_version_without_fallback() {
        fails_closed(Reply::Success, true).await;
    }
}
