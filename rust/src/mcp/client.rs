//! HTTP client for the Manager public API, env auth, and secret scrubbing.

use std::sync::Mutex;

use serde_json::Value;
use thiserror::Error;
use zeroize::Zeroizing;

pub(crate) const REDACTED: &str = "[redacted]";

/// How this server authenticates to Manager. Secrets live here only and
/// never travel through MCP tool arguments.
pub(crate) enum Auth {
    Cookie(Zeroizing<String>),
    Login {
        username: String,
        password: Zeroizing<String>,
        session: Mutex<Option<Zeroizing<String>>>,
    },
    None,
}

impl Auth {
    fn secrets(&self) -> Vec<String> {
        let mut secrets = match self {
            Self::Cookie(cookie) => vec![cookie.as_str().to_owned(), cookie_pair(cookie)],
            Self::Login { password, .. } => vec![password.as_str().to_owned()],
            Self::None => Vec::new(),
        };
        if let Some(cookie) = self.current_cookie() {
            secrets.push(cookie.as_str().to_owned());
            secrets.push(cookie_pair(&cookie));
            // Also scrub the bare session value after `session_id=`.
            let pair = cookie_pair(&cookie);
            if let Some(value) = pair
                .strip_prefix(SECURE_SESSION_COOKIE_PREFIX)
                .or_else(|| pair.strip_prefix(SESSION_COOKIE_PREFIX))
            {
                secrets.push(value.to_owned());
            }
        }
        secrets
    }

    fn current_cookie(&self) -> Option<Zeroizing<String>> {
        match self {
            Self::None => None,
            Self::Cookie(value) => Some(value.clone()),
            Self::Login { session, .. } => session.lock().ok().and_then(|guard| guard.clone()),
        }
    }
}

const SESSION_COOKIE_PREFIX: &str = "session_id=";
const SECURE_SESSION_COOKIE_PREFIX: &str = "__Host-session_id=";

/// True for the Manager session cookie pair, plain or `__Host-` prefixed.
fn is_session_pair(pair: &str) -> bool {
    pair.starts_with(SESSION_COOKIE_PREFIX) || pair.starts_with(SECURE_SESSION_COOKIE_PREFIX)
}

/// Name a bare session value with the cookie name Manager uses for the scheme.
fn session_cookie_header(value: String, https: bool) -> String {
    if value.contains(SESSION_COOKIE_PREFIX) {
        value
    } else if https {
        format!("{SECURE_SESSION_COOKIE_PREFIX}{value}")
    } else {
        format!("{SESSION_COOKIE_PREFIX}{value}")
    }
}

pub(crate) fn cookie_pair(cookie: &str) -> String {
    cookie
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Errors that stop the MCP server before it serves requests.
#[derive(Debug, Error)]
pub enum McpError {
    /// `MANAGER_URL` is missing or is not a valid HTTP origin.
    #[error("MANAGER_URL must be set to the Manager base URL, for example http://127.0.0.1:8080")]
    MissingUrl,
    /// Reading stdin or writing stdout failed.
    #[error("MCP stdio transport failed.")]
    Io(#[from] std::io::Error),
}

/// HTTP client for the Manager public API.
pub struct ManagerClient {
    http: reqwest::Client,
    base_url: String,
    origin: String,
    auth: Auth,
}

impl ManagerClient {
    pub(crate) fn new(base_url: &str, auth: Auth) -> Self {
        let base_url = base_url.trim_end_matches('/').to_owned();
        let origin = origin_of(&base_url);
        Self {
            http: manager_http_client(),
            base_url,
            origin,
            auth,
        }
    }

    /// Build a client from environment variables only.
    ///
    /// # Errors
    ///
    /// Returns an error when `MANAGER_URL` is unset or malformed.
    pub fn from_env() -> Result<Self, McpError> {
        let url = std::env::var("MANAGER_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .ok_or(McpError::MissingUrl)?;
        let parsed = url::Url::parse(url.trim()).map_err(|_| McpError::MissingUrl)?;
        let local_host = match parsed.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host().is_none()
            || (parsed.scheme() == "http" && !local_host)
        {
            return Err(McpError::MissingUrl);
        }
        let auth = if let Ok(cookie) = std::env::var("MANAGER_SESSION_COOKIE")
            && !cookie.trim().is_empty()
        {
            Auth::Cookie(Zeroizing::new(session_cookie_header(
                cookie,
                parsed.scheme() == "https",
            )))
        } else if let (Ok(username), Ok(password)) = (
            std::env::var("MANAGER_USERNAME"),
            std::env::var("MANAGER_PASSWORD"),
        ) && !username.trim().is_empty()
        {
            Auth::Login {
                username,
                password: Zeroizing::new(password),
                session: Mutex::new(None),
            }
        } else {
            Auth::None
        };
        Ok(Self::new(&url, auth))
    }

    pub(crate) fn secrets(&self) -> Vec<String> {
        let mut secrets = self.auth.secrets();
        secrets.retain(|secret| !secret.is_empty());
        secrets
    }
}

/// Build the HTTP client the way the rest of the crate does: ring provider,
/// system CA roots when present, no proxy, and no redirects (login needs the
/// raw 303 Set-Cookie response).
#[expect(
    deprecated,
    reason = "Use the ring provider for the static build, as the crate does elsewhere."
)]
fn manager_http_client() -> reqwest::Client {
    use rustls::pki_types::pem::PemObject as _;
    let mut roots = rustls::RootCertStore::empty();
    for path in ["/etc/ssl/certs/ca-certificates.crt", "/etc/ssl/cert.pem"] {
        if let Ok(bundle) = std::fs::read(path) {
            roots.add_parsable_certificates(
                rustls::pki_types::CertificateDer::pem_slice_iter(&bundle).filter_map(Result::ok),
            );
            if !roots.is_empty() {
                break;
            }
        }
    }
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map(|builder| builder.with_root_certificates(roots).with_no_client_auth());
    let Ok(tls) = tls else {
        return reqwest::Client::new();
    };
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .http1_only()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .unwrap_or_default()
}

fn origin_of(base_url: &str) -> String {
    url::Url::parse(base_url).map_or_else(
        |_| base_url.to_owned(),
        |url| url.origin().ascii_serialization(),
    )
}

/// Keys whose values are always replaced before output leaves this server.
pub(crate) fn is_sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect();
    normalized.contains("password")
        || normalized.contains("passwd")
        || normalized.contains("token")
        || normalized.contains("apikey")
        || normalized.contains("cookie")
        || normalized.contains("secret")
        || normalized.contains("credential")
        || normalized.contains("community")
        || normalized.contains("psk")
        || normalized.contains("webhook")
        || normalized.contains("privatekey")
        || normalized.contains("passphrase")
        || matches!(
            normalized.as_str(),
            "sessionid" | "authorization" | "auth" | "session"
        )
}

/// Replace every known secret substring in `text`, plus values that follow
/// `session_id=` or `Bearer ` markers even when the exact secret is unknown.
pub(crate) fn scrub_text(text: &str, secrets: &[String]) -> String {
    let mut scrubbed = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            scrubbed = scrubbed.replace(secret.as_str(), REDACTED);
        }
    }
    for marker in ["session_id=", "Bearer "] {
        let mut cursor = 0;
        while let Some(rel) = scrubbed[cursor..].find(marker) {
            let start = cursor + rel;
            let value_start = start + marker.len();
            let value_end = scrubbed[value_start..]
                .find(|ch: char| {
                    ch.is_whitespace() || ch == '"' || ch == '\'' || ch == ';' || ch == '&'
                })
                .map_or(scrubbed.len(), |offset| value_start + offset);
            if value_end > value_start {
                scrubbed.replace_range(value_start..value_end, REDACTED);
                cursor = value_start + REDACTED.len();
            } else {
                cursor = value_start;
            }
        }
    }
    scrubbed
}

/// Recursively redact sensitive keys and known secret substrings.
pub(crate) fn scrub_value(value: &mut Value, secrets: &[String]) {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if is_sensitive_key(key) {
                    *item = Value::String(REDACTED.to_owned());
                } else {
                    scrub_value(item, secrets);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_value(item, secrets);
            }
        }
        Value::String(text) => {
            *text = scrub_text(text, secrets);
        }
        _ => {}
    }
}

/// A Manager API call failure. Messages never carry secrets or raw bodies.
pub(crate) struct CallError(pub(crate) String);

impl ManagerClient {
    /// Log in with `MANAGER_USERNAME` and `MANAGER_PASSWORD` and keep the
    /// session cookie in memory for later calls.
    async fn ensure_session(&self) -> Result<(), CallError> {
        let Auth::Login {
            username,
            password,
            session,
        } = &self.auth
        else {
            return Ok(());
        };
        if session.lock().is_ok_and(|guard| guard.is_some()) {
            return Ok(());
        }
        let response = self
            .http
            .post(format!("{}/login", self.base_url))
            .header(reqwest::header::ORIGIN, &self.origin)
            .form(&[
                ("username", username.as_str()),
                ("password", password.as_str()),
            ])
            .send()
            .await
            .map_err(|_| CallError("Could not reach Manager to sign in.".into()))?;
        let status = response.status();
        let cookie = response
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .map(cookie_pair)
            .filter(|pair| is_session_pair(pair));
        match (status.is_success() || status.is_redirection(), cookie) {
            (true, Some(pair)) => {
                if let Ok(mut guard) = session.lock() {
                    *guard = Some(Zeroizing::new(pair));
                }
                Ok(())
            }
            _ => Err(CallError(format!(
                "Manager sign-in failed with HTTP {}. Check MANAGER_USERNAME and MANAGER_PASSWORD.",
                status.as_u16()
            ))),
        }
    }

    fn is_login(&self) -> bool {
        matches!(self.auth, Auth::Login { .. })
    }

    fn clear_session(&self) {
        if let Auth::Login { session, .. } = &self.auth
            && let Ok(mut guard) = session.lock()
        {
            *guard = None;
        }
    }

    fn apply_auth(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth {
            Auth::Cookie(cookie) => request.header(reqwest::header::COOKIE, cookie.as_str()),
            Auth::Login { session, .. } => match session.lock() {
                Ok(guard) => match guard.as_deref() {
                    Some(cookie) => request.header(reqwest::header::COOKIE, cookie.as_str()),
                    None => request,
                },
                Err(_) => request,
            },
            Auth::None => request,
        }
    }

    async fn send_once(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(reqwest::StatusCode, String), CallError> {
        self.ensure_session().await?;
        let url = format!("{}{}", self.base_url, path);
        let mut request = self
            .http
            .request(method, &url)
            .header(reqwest::header::ORIGIN, &self.origin);
        request = self.apply_auth(request);
        if let Some(body) = body {
            // reqwest is built without its `json` feature in this crate, so
            // serialize the body here and set the content type explicitly.
            let serialized = serde_json::to_string(body)
                .map_err(|_| CallError("Could not encode the Manager request.".into()))?;
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(serialized);
        }
        let response = request
            .send()
            .await
            .map_err(|_| CallError(format!("Could not reach Manager at {path}.")))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|_| CallError(format!("Manager at {path} returned unreadable output.")))?;
        Ok((status, text))
    }

    /// Call a Manager route and return the scrubbed JSON body.
    pub(crate) async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, CallError> {
        let (status, text) = self.send_once(method.clone(), path, body).await?;
        let (status, text) = if status == reqwest::StatusCode::UNAUTHORIZED && self.is_login() {
            self.clear_session();
            self.send_once(method, path, body).await?
        } else {
            (status, text)
        };
        let degraded = path == "/healthz" && status == reqwest::StatusCode::SERVICE_UNAVAILABLE;
        if !status.is_success() && !degraded {
            return Err(CallError(format!(
                "Manager {path} failed with HTTP {}",
                status.as_u16()
            )));
        }
        let mut parsed: Value = serde_json::from_str(&text)
            .map_err(|_| CallError(format!("Manager {path} returned invalid JSON.")))?;
        if degraded && parsed["status"] != "degraded" {
            return Err(CallError("Manager /healthz failed with HTTP 503".into()));
        }
        scrub_value(&mut parsed, &self.secrets());
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::{is_session_pair, session_cookie_header};

    #[test]
    fn bare_cookie_uses_scheme_cookie_name() {
        assert_eq!(
            session_cookie_header("abc".into(), true),
            "__Host-session_id=abc"
        );
        assert_eq!(session_cookie_header("abc".into(), false), "session_id=abc");
    }

    #[test]
    fn named_cookie_is_kept_as_given() {
        for https in [true, false] {
            assert_eq!(
                session_cookie_header("__Host-session_id=abc".into(), https),
                "__Host-session_id=abc"
            );
            assert_eq!(
                session_cookie_header("session_id=abc".into(), https),
                "session_id=abc"
            );
        }
    }

    #[test]
    fn login_filter_accepts_both_session_cookie_names() {
        assert!(is_session_pair("session_id=abc"));
        assert!(is_session_pair("__Host-session_id=abc"));
        assert!(!is_session_pair("other=abc"));
    }
}
