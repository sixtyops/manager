//! Tachyon `system.users` edits and fresh-session proof (B8h part 3).
//!
//! Pure edits operate on the whole document returned by
//! `GET /cgi.lua/config`. The proof opens a new session from an empty
//! cookie jar on every call; a cached session never counts. Real writes
//! stay closed (`DISPATCH_OPEN`): no `dry_run=true` POST is ever sent,
//! because some firmware applies it. Secrets, hashes, cookies and whole
//! configs never appear in logs, errors, `Display` or `Debug`.

use std::fmt;

use serde_json::{Value, json};

use super::CallOutcome;

/// Closed until credential rotation is proven on this firmware.
pub(crate) const DISPATCH_OPEN: bool = false;

/// Why an edit or dispatch was held. Unit variants only, so `Debug` and
/// `Display` can never carry a username, hash, cookie or config.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hold {
    DuplicateUsername,
    InvalidUsername,
    UsersMissing,
    UsersNotArray,
    UserNotFound,
    NoAdminLeft,
    DispatchClosed,
    DispatchFailed,
    ProbeUnknown,
}

impl fmt::Debug for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DuplicateUsername => "Hold::DuplicateUsername",
            Self::InvalidUsername => "Hold::InvalidUsername",
            Self::UsersMissing => "Hold::UsersMissing",
            Self::UsersNotArray => "Hold::UsersNotArray",
            Self::UserNotFound => "Hold::UserNotFound",
            Self::NoAdminLeft => "Hold::NoAdminLeft",
            Self::DispatchClosed => "Hold::DispatchClosed",
            Self::DispatchFailed => "Hold::DispatchFailed",
            Self::ProbeUnknown => "Hold::ProbeUnknown",
        })
    }
}

impl fmt::Display for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DuplicateUsername => "username already exists",
            Self::InvalidUsername => "invalid username",
            Self::UsersMissing => "system.users missing",
            Self::UsersNotArray => "system.users is not an array",
            Self::UserNotFound => "no exact username match",
            Self::NoAdminLeft => "removal would leave no admin",
            Self::DispatchClosed => "credential rotation unproven on this firmware",
            Self::DispatchFailed => "credential write rejected",
            Self::ProbeUnknown => "credential outcome unknown",
        })
    }
}

fn users_mut(config: &mut Value) -> Result<&mut Vec<Value>, Hold> {
    let users = config
        .get_mut("system")
        .and_then(|s| s.get_mut("users"))
        .ok_or(Hold::UsersMissing)?;
    users.as_array_mut().ok_or(Hold::UsersNotArray)
}

fn username_of(entry: &Value) -> Option<&str> {
    let obj = entry.as_object()?;
    ["username", "user", "name"]
        .iter()
        .find_map(|key| obj.get(*key).and_then(Value::as_str))
}

fn is_admin(entry: &Value) -> bool {
    match entry.get("level") {
        Some(Value::Number(n)) => n.as_i64() == Some(0) || n.as_u64() == Some(0),
        Some(Value::String(s)) => s.trim() == "0",
        _ => false,
    }
}

/// Append one `system.users` entry with `level: 0`. Refuses a duplicate
/// username, or a missing or non-array `system.users`. The input value
/// is left untouched and every other entry and setting is preserved.
pub(crate) fn add_user(config: &Value, username: &str, password_hash: &str) -> Result<Value, Hold> {
    if username.trim().is_empty() {
        return Err(Hold::InvalidUsername);
    }
    let mut out = config.clone();
    let users = users_mut(&mut out)?;
    if users.iter().any(|e| username_of(e) == Some(username)) {
        return Err(Hold::DuplicateUsername);
    }
    users.push(json!({
        "username": username,
        "password": password_hash,
        "level": 0,
    }));
    Ok(out)
}

/// Remove only the entry whose username matches exactly. Every other
/// entry and setting is preserved. Refuses when there is no exact
/// match, or when the removal would leave no admin (`level: 0`).
pub(crate) fn remove_user(config: &Value, old_username: &str) -> Result<Value, Hold> {
    let mut out = config.clone();
    let users = users_mut(&mut out)?;
    let Some(pos) = users
        .iter()
        .position(|e| username_of(e) == Some(old_username))
    else {
        return Err(Hold::UserNotFound);
    };
    let mut remaining = users.clone();
    remaining.remove(pos);
    if !remaining.iter().any(is_admin) {
        return Err(Hold::NoAdminLeft);
    }
    users.remove(pos);
    Ok(out)
}

/// Transport failure with no device data attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeError {
    Rejected,
    Timeout,
}

/// Login result reduced to whether a new token was issued. The token
/// itself lives in the transport cookie jar and is never copied here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoginAck {
    pub(crate) token_issued: bool,
}

/// Status reply. `Debug` redacts the body: it never dumps device data.
#[derive(Clone)]
pub(crate) struct StatusAck {
    pub(crate) http_status: u16,
    pub(crate) body: Value,
}

impl fmt::Debug for StatusAck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StatusAck")
            .field("http_status", &self.http_status)
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Fresh-session surface. `has_empty_cookie_jar` must be true before
/// proof: a transport carrying a cached session must never be used.
pub(crate) trait FreshLoginTransport: Send + Sync {
    fn has_empty_cookie_jar(&self) -> bool;
    async fn post_login(&self, username: &str, password: &[u8]) -> Result<LoginAck, ProbeError>;
    async fn get_system_status(&self) -> Result<StatusAck, ProbeError>;
}

/// Whole-config write surface, used only behind `DISPATCH_OPEN`.
pub(crate) trait ConfigWriter: Send + Sync {
    async fn put_config(&self, config: &Value) -> Result<(), ProbeError>;
}

const AUTH_MARKERS: [&str; 10] = [
    "auth failed",
    "authentication failed",
    "not authenticated",
    "unauthenticated",
    "unauthorized",
    "invalid password",
    "login failed",
    "access denied",
    "session expired",
    "invalid credentials",
];

fn truthy_error(value: &Value) -> bool {
    match value {
        Value::String(s) => !s.trim().is_empty(),
        Value::Bool(b) => *b,
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_i64() != Some(0),
        Value::Null => false,
    }
}

fn contains_auth_error(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, val)| {
            let k = key.to_ascii_lowercase();
            let flag_off = matches!(
                k.as_str(),
                "authenticated" | "authorized" | "logged_in" | "loggedin"
            ) && *val == Value::Bool(false);
            let error_key = matches!(
                k.as_str(),
                "error"
                    | "err"
                    | "auth_error"
                    | "authentication_error"
                    | "login_error"
                    | "autherror"
            ) && truthy_error(val);
            flag_off || error_key || contains_auth_error(val)
        }),
        Value::Array(items) => items.iter().any(contains_auth_error),
        Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            AUTH_MARKERS.iter().any(|m| lower.contains(m))
        }
        _ => false,
    }
}

/// Success needs a newly issued token, a 2xx reply, and a body with no
/// auth error. HTTP 200 alone is never proof.
pub(crate) fn classify_proof(token_issued: bool, http_status: u16, body: &Value) -> CallOutcome {
    if !token_issued || !(200..300).contains(&http_status) {
        return CallOutcome::Failed;
    }
    if contains_auth_error(body) {
        return CallOutcome::Failed;
    }
    CallOutcome::Ok
}

/// Prove the pending credential with a brand-new session: `POST
/// /cgi.lua/login` with only the pending username and password, then
/// `GET /cgi.lua/status?type=system`. Rejection is `Failed`; a timeout
/// proves nothing and is `Unknown`.
pub(crate) async fn prove_fresh_login<T: FreshLoginTransport>(
    transport: &T,
    username: &str,
    password: &[u8],
) -> CallOutcome {
    if !transport.has_empty_cookie_jar() {
        tracing::warn!(
            event = "credential.proof_refused_cached_session",
            "fresh-login proof refused a non-empty cookie jar; nothing sent"
        );
        return CallOutcome::Failed;
    }
    let login = match transport.post_login(username, password).await {
        Ok(ack) => ack,
        Err(ProbeError::Timeout) => return CallOutcome::Unknown,
        Err(ProbeError::Rejected) => return CallOutcome::Failed,
    };
    if !login.token_issued {
        return CallOutcome::Failed;
    }
    match transport.get_system_status().await {
        Ok(status) => classify_proof(true, status.http_status, &status.body),
        Err(ProbeError::Timeout) => CallOutcome::Unknown,
        Err(ProbeError::Rejected) => CallOutcome::Failed,
    }
}

async fn dispatch_edited<W: ConfigWriter>(
    writer: &W,
    edited: Result<Value, Hold>,
) -> Result<Value, Hold> {
    // Held before any bytes while DISPATCH_OPEN is false. No
    // `dry_run=true` POST is sent on any path.
    #[allow(unreachable_code)]
    if !DISPATCH_OPEN {
        return Err(Hold::DispatchClosed);
    }
    #[allow(unreachable_code)]
    {
        let edited = edited?;
        match writer.put_config(&edited).await {
            Ok(()) => Ok(edited),
            Err(ProbeError::Timeout) => Err(Hold::ProbeUnknown),
            Err(ProbeError::Rejected) => Err(Hold::DispatchFailed),
        }
    }
}

/// Add-user write path. Closed while `DISPATCH_OPEN` is false.
pub(crate) async fn dispatch_add_user<W: ConfigWriter>(
    writer: &W,
    config: &Value,
    username: &str,
    password_hash: &str,
) -> Result<Value, Hold> {
    dispatch_edited(writer, add_user(config, username, password_hash)).await
}

/// Remove-user write path. Closed while `DISPATCH_OPEN` is false.
pub(crate) async fn dispatch_remove_user<W: ConfigWriter>(
    writer: &W,
    config: &Value,
    old_username: &str,
) -> Result<Value, Hold> {
    dispatch_edited(writer, remove_user(config, old_username)).await
}

#[cfg(test)]
#[expect(
    clippy::unused_async_trait_impl,
    reason = "Fakes satisfy the production async traits in tests"
)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn config() -> Value {
        json!({
            "system": {
                "hostname": "fixture-host",
                "users": [
                    {"username": "alice", "password": "hash-a", "level": 0},
                    {"username": "alice2", "password": "hash-b", "level": 1},
                    {"username": "Alice", "password": "hash-c", "level": 2},
                ],
            },
            "other": {"keep": true},
        })
    }

    fn usernames(v: &Value) -> Vec<&str> {
        v["system"]["users"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["username"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn add_appends_level_zero_and_keeps_others() {
        let before = config();
        let after = add_user(&before, "bob", "hash-new").unwrap();
        assert_eq!(usernames(&after), ["alice", "alice2", "Alice", "bob"]);
        let added = &after["system"]["users"][3];
        assert_eq!(added["password"], "hash-new");
        assert_eq!(added["level"], 0);
        assert_eq!(after["system"]["hostname"], "fixture-host");
        assert_eq!(after["other"]["keep"], true);
        assert_eq!(usernames(&before), ["alice", "alice2", "Alice"]);
    }

    #[test]
    fn add_duplicate_username_holds() {
        assert_eq!(
            add_user(&config(), "alice", "hash-x"),
            Err(Hold::DuplicateUsername)
        );
        assert_eq!(
            add_user(&config(), "alice2", "hash-x"),
            Err(Hold::DuplicateUsername)
        );
    }

    #[test]
    fn add_missing_or_non_array_users_holds() {
        assert_eq!(
            add_user(&json!({"system": {}}), "bob", "h"),
            Err(Hold::UsersMissing)
        );
        assert_eq!(
            add_user(&json!({"system": {"users": {}}}), "bob", "h"),
            Err(Hold::UsersNotArray)
        );
        assert_eq!(
            remove_user(&json!({"system": {"users": {}}}), "alice"),
            Err(Hold::UsersNotArray)
        );
    }

    #[test]
    fn remove_exact_match_only() {
        let after = remove_user(&config(), "alice2").unwrap();
        assert_eq!(usernames(&after), ["alice", "Alice"]);
        assert_eq!(after["system"]["users"][0]["password"], "hash-a");
        assert_eq!(after["system"]["users"][1]["password"], "hash-c");
        assert_eq!(after["other"]["keep"], true);
        assert_eq!(remove_user(&config(), "ali"), Err(Hold::UserNotFound));
        assert_eq!(remove_user(&config(), "ALICE"), Err(Hold::UserNotFound));
    }

    #[test]
    fn remove_last_admin_holds() {
        // alice is the only level-0 entry.
        assert_eq!(remove_user(&config(), "alice"), Err(Hold::NoAdminLeft));
        // Removing a non-admin is fine while an admin remains.
        assert!(remove_user(&config(), "alice2").is_ok());
        // With a second admin, removing the first succeeds.
        let two_admins = json!({"system": {"users": [
            {"username": "a", "level": 0},
            {"username": "b", "level": 0},
        ]}});
        let after = remove_user(&two_admins, "a").unwrap();
        assert_eq!(usernames(&after), ["b"]);
    }

    struct FakeTransport {
        empty_jar: bool,
        login: Result<LoginAck, ProbeError>,
        status: Option<Result<StatusAck, ProbeError>>,
        sent: AtomicUsize,
        order: Mutex<Vec<&'static str>>,
    }

    impl FakeTransport {
        fn new(
            login: Result<LoginAck, ProbeError>,
            status: Option<Result<StatusAck, ProbeError>>,
        ) -> Self {
            Self {
                empty_jar: true,
                login,
                status,
                sent: AtomicUsize::new(0),
                order: Mutex::new(Vec::new()),
            }
        }
    }

    impl FreshLoginTransport for FakeTransport {
        fn has_empty_cookie_jar(&self) -> bool {
            self.empty_jar
        }
        async fn post_login(
            &self,
            _username: &str,
            _password: &[u8],
        ) -> Result<LoginAck, ProbeError> {
            self.sent.fetch_add(1, Ordering::SeqCst);
            self.order.lock().unwrap().push("login");
            self.login
        }
        async fn get_system_status(&self) -> Result<StatusAck, ProbeError> {
            self.sent.fetch_add(1, Ordering::SeqCst);
            self.order.lock().unwrap().push("status");
            self.status.clone().unwrap()
        }
    }

    struct FakeWriter {
        writes: AtomicUsize,
    }

    impl ConfigWriter for FakeWriter {
        async fn put_config(&self, _config: &Value) -> Result<(), ProbeError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn proof_ok_after_login_then_status() {
        let t = FakeTransport::new(
            Ok(LoginAck { token_issued: true }),
            Some(Ok(StatusAck {
                http_status: 200,
                body: json!({"system": {"uptime": 12}}),
            })),
        );
        assert_eq!(
            prove_fresh_login(&t, "bob", b"fixture-pass").await,
            CallOutcome::Ok
        );
        assert_eq!(t.order.lock().unwrap().as_slice(), ["login", "status"]);
    }

    #[tokio::test]
    async fn proof_http200_auth_error_body_is_failed() {
        let t = FakeTransport::new(
            Ok(LoginAck { token_issued: true }),
            Some(Ok(StatusAck {
                http_status: 200,
                body: json!({"error": "unauthorized"}),
            })),
        );
        assert_eq!(
            prove_fresh_login(&t, "bob", b"fixture-pass").await,
            CallOutcome::Failed
        );
        assert_eq!(
            classify_proof(true, 200, &json!({"authenticated": false})),
            CallOutcome::Failed
        );
        assert_eq!(
            classify_proof(true, 200, &json!({"error": ""})),
            CallOutcome::Ok
        );
        assert_eq!(classify_proof(false, 200, &json!({})), CallOutcome::Failed);
    }

    #[tokio::test]
    async fn proof_timeout_is_unknown_and_rejection_is_failed() {
        let t = FakeTransport::new(Err(ProbeError::Timeout), None);
        assert_eq!(
            prove_fresh_login(&t, "bob", b"fixture-pass").await,
            CallOutcome::Unknown
        );
        let t = FakeTransport::new(Err(ProbeError::Rejected), None);
        assert_eq!(
            prove_fresh_login(&t, "bob", b"fixture-pass").await,
            CallOutcome::Failed
        );
        let t = FakeTransport::new(
            Ok(LoginAck {
                token_issued: false,
            }),
            None,
        );
        assert_eq!(
            prove_fresh_login(&t, "bob", b"fixture-pass").await,
            CallOutcome::Failed
        );
        assert_eq!(t.sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn proof_refuses_cached_session_without_sending() {
        let mut t = FakeTransport::new(
            Ok(LoginAck { token_issued: true }),
            Some(Ok(StatusAck {
                http_status: 200,
                body: json!({}),
            })),
        );
        t.empty_jar = false;
        assert_eq!(
            prove_fresh_login(&t, "bob", b"fixture-pass").await,
            CallOutcome::Failed
        );
        assert_eq!(t.sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn dispatch_closed_sends_zero_bytes() {
        const { assert!(!DISPATCH_OPEN) };
        let w = FakeWriter {
            writes: AtomicUsize::new(0),
        };
        let err = dispatch_add_user(&w, &config(), "bob", "hash-new")
            .await
            .unwrap_err();
        assert_eq!(err, Hold::DispatchClosed);
        assert_eq!(
            err.to_string(),
            "credential rotation unproven on this firmware"
        );
        assert_eq!(
            dispatch_remove_user(&w, &config(), "alice2")
                .await
                .unwrap_err(),
            Hold::DispatchClosed
        );
        assert_eq!(w.writes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn errors_and_debug_never_carry_secrets() {
        let debug = format!("{:?}", Hold::DispatchClosed);
        assert!(!debug.contains("fixture"));
        let ack = StatusAck {
            http_status: 200,
            body: json!({"password": "fixture-pass"}),
        };
        let debug = format!("{ack:?}");
        assert!(!debug.contains("fixture-pass"));
        assert!(!debug.contains("password"));
    }
}
