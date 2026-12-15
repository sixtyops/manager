use std::net::{IpAddr, SocketAddr};

use axum::{
    Form, Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, patch, post},
};
use serde::de::DeserializeOwned;
use serde_json::json;
use sqlx::SqlitePool;
use url::{Origin, Url};

use super::{
    Admin, AuthError, AuthService, InventoryActor, Login, NewUser, SESSION_TTL, Setup,
    authenticate,
    settings::{Patch, Settings, SettingsService},
};

#[path = "../standards/mod.rs"]
pub(crate) mod standards;

const SECURITY_POLICY: &str = "default-src 'none'; script-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
const DASHBOARD_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
const SETUP: &str = r#"
<form method="post" action="/setup">
  <div><label for="username">Your username</label>
  <input id="username" name="username" autocomplete="username" required>
  <small>Use your own name, such as alex.smith or jdoe. Shared accounts are blocked so every approval names a real person.</small></div>
  <div><label for="new_password">New password</label>
  <input id="new_password" name="new_password" type="password" autocomplete="new-password" minlength="12" required></div>
  <div><label for="confirm_password">Confirm password</label>
  <input id="confirm_password" name="confirm_password" type="password" autocomplete="new-password" minlength="12" required></div>
  <button>Set password</button>
</form>"#;
const LOGIN: &str = r#"
<form method="post" action="/login">
  <div><label for="username">Username</label>
  <input id="username" name="username" autocomplete="username" required></div>
  <div><label for="password">Password</label>
  <input id="password" name="password" type="password" autocomplete="current-password" required></div>
  <button>Sign in</button>
</form>"#;
#[derive(Clone)]
struct Web {
    auth: AuthService,
    settings: SettingsService,
    origin: Origin,
    secure: bool,
}

pub(crate) fn router(
    db: SqlitePool,
    public_origin: &Url,
    admin_routes: Router,
    inventory_routes: Router,
) -> Router {
    let web = Web {
        auth: AuthService::new(db.clone()),
        settings: SettingsService::new(db, public_origin.clone()),
        origin: public_origin.origin(),
        secure: public_origin.scheme() == "https",
    };
    let router = Router::new();
    #[cfg(manager_web)]
    let router = router
        .route("/next", get(next_console))
        .route("/next/", get(next_console))
        .route("/next/{asset}", get(next_asset));
    router
        .route("/", get(home))
        .route("/static/v2.css", get(ui_css))
        .route("/static/v2.js", get(ui_js))
        .route("/static/favicon.svg", get(ui_favicon))
        .route("/setup", get(setup_page).post(setup))
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/api/users/me", get(me))
        .route("/api/users", get(list_users).post(create_user))
        .route("/api/users/{id}", patch(update_user))
        .route("/api/settings", get(read_settings).put(update_settings))
        .with_state(web.clone())
        .merge(admin_routes.route_layer(middleware::from_fn_with_state(web.clone(), require_admin)))
        .merge(
            inventory_routes
                .route_layer(middleware::from_fn_with_state(web.clone(), require_session)),
        )
        .merge(standards::router(web.clone()))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(middleware::from_fn_with_state(web, protect))
}

async fn require_admin(
    State(web): State<Web>,
    mut req: Request,
    next: Next,
) -> Result<Response, AuthError> {
    let mut conn = web.auth.db.acquire().await?;
    let user = authenticate(&mut conn, session(req.headers()), true).await?;
    drop(conn);
    req.extensions_mut().insert(Admin::new(user.username)?);
    Ok(next.run(req).await)
}

async fn require_session(
    State(web): State<Web>,
    mut req: Request,
    next: Next,
) -> Result<Response, AuthError> {
    if req.uri().path() == "/ws" {
        if req.headers().contains_key(header::ORIGIN) && !matches_origin(req.headers(), &web.origin)
        {
            return Err(AuthError::Origin);
        }
        let token = session(req.headers()).ok_or(AuthError::Forbidden)?;
        let socket = web
            .auth
            .socket_session(token)
            .await
            .map_err(|err| match err {
                AuthError::Unauthenticated => AuthError::Forbidden,
                err => err,
            })?;
        req.extensions_mut().insert(socket);
        return Ok(next.run(req).await);
    }
    let user = web.auth.me(session(req.headers())).await?;
    req.extensions_mut().insert(InventoryActor(user));
    Ok(next.run(req).await)
}

async fn protect(State(web): State<Web>, req: Request, next: Next) -> Response {
    let dashboard = matches!(req.uri().path(), "/" | "/next" | "/next/")
        && req.method() == axum::http::Method::GET;
    let mut response = if !req.method().is_safe() && !matches_origin(req.headers(), &web.origin) {
        AuthError::Origin.into_response()
    } else {
        next.run(req).await
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(if dashboard {
            DASHBOARD_POLICY
        } else {
            SECURITY_POLICY
        }),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    response
}

fn matches_origin(headers: &HeaderMap, expected: &Origin) -> bool {
    if let Some(origin) = headers.get(header::ORIGIN) {
        return origin.as_bytes() == expected.ascii_serialization().as_bytes();
    }
    headers
        .get(header::REFERER)
        .and_then(|referer| Url::parse(referer.to_str().ok()?).ok())
        .is_some_and(|url| matches!(url.scheme(), "http" | "https") && url.origin() == *expected)
}

fn session(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix("session_id="))
        .filter(|token| token.len() == 43)
}

fn client_ip(secure: bool, peer: IpAddr, headers: &HeaderMap) -> Result<IpAddr, AuthError> {
    if !secure {
        return Ok(peer.to_canonical());
    }
    let mut forwarded = headers.get_all("x-forwarded-for").iter();
    let ip = forwarded
        .next()
        .and_then(|header| header.to_str().ok())
        .and_then(|address| address.trim().parse::<IpAddr>().ok())
        .ok_or(AuthError::ClientIp)?;
    if !peer.is_loopback() || forwarded.next().is_some() {
        return Err(AuthError::ClientIp);
    }
    Ok(ip.to_canonical())
}

impl Web {
    fn cookie_response(
        &self,
        token: &str,
        max_age: i64,
        location: &'static str,
    ) -> Result<Response, AuthError> {
        let secure = if self.secure { "; Secure" } else { "" };
        let cookie = HeaderValue::from_str(&format!(
            "session_id={token}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}"
        ))
        .map_err(|_| AuthError::Crypto)?;
        Ok(([(header::SET_COOKIE, cookie)], Redirect::to(location)).into_response())
    }
}

pub(crate) struct Submission<T> {
    pub(crate) input: T,
    form: bool,
}

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Submission<T> {
    type Rejection = AuthError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let form = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/x-www-form-urlencoded"));
        let input = if form {
            Form::<T>::from_request(req, state)
                .await
                .map_err(|_| AuthError::Input)?
                .0
        } else {
            Json::<T>::from_request(req, state)
                .await
                .map_err(|_| AuthError::Input)?
                .0
        };
        Ok(Self { input, form })
    }
}

async fn setup_page(State(web): State<Web>) -> Result<Response, AuthError> {
    if web.auth.configured().await? {
        return Ok(found("/login"));
    }
    Ok(page("Create admin password", SETUP, None).into_response())
}

async fn login_page(State(web): State<Web>) -> Result<Response, AuthError> {
    if !web.auth.configured().await? {
        return Ok(found("/setup"));
    }
    Ok(page("Sign in", LOGIN, None).into_response())
}

async fn home(State(web): State<Web>, headers: HeaderMap) -> Result<Response, AuthError> {
    const HOME: &str = include_str!("../ui/assets/index.html");
    #[cfg(manager_web)]
    static DASHBOARD: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| HOME.replace(r#"href="/next" hidden"#, r#"href="/next""#));
    #[cfg(not(manager_web))]
    let dashboard = HOME;
    #[cfg(manager_web)]
    let dashboard = DASHBOARD.as_str();
    console(&web, &headers, dashboard).await
}

#[cfg(manager_web)]
async fn next_console(State(web): State<Web>, headers: HeaderMap) -> Result<Response, AuthError> {
    console(
        &web,
        &headers,
        include_str!("../../../web/build/index.html"),
    )
    .await
}

async fn console(
    web: &Web,
    headers: &HeaderMap,
    html: &'static str,
) -> Result<Response, AuthError> {
    match web.auth.me(session(headers)).await {
        Ok(_) => Ok(Html(html).into_response()),
        Err(AuthError::Unauthenticated) => Ok(found("/login")),
        Err(error) => Err(error),
    }
}

#[cfg(manager_web)]
async fn next_asset(Path(asset): Path<String>) -> Response {
    let (mime, content) = match asset.as_str() {
        "start.js" => (
            "text/javascript",
            include_str!("../../../web/build/start.js"),
        ),
        "app.js" => ("text/javascript", include_str!("../../../web/build/app.js")),
        "app.css" => ("text/css", include_str!("../../../web/build/app.css")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, mime)], content).into_response()
}

async fn ui_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../ui/assets/v2.css"),
    )
}

async fn ui_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        include_str!("../ui/assets/v2.js"),
    )
}

async fn ui_favicon() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/svg+xml")],
        include_str!("../../../static/favicon.svg"),
    )
}

async fn setup(
    State(web): State<Web>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    submission: Submission<Setup>,
) -> Result<Response, AuthError> {
    let ip = client_ip(web.secure, peer.ip(), &headers)?;
    Ok(match web.auth.setup(submission.input, ip).await {
        Ok(()) => Redirect::to("/login").into_response(),
        Err(AuthError::Configured) if submission.form => found("/login"),
        Err(error) if submission.form => page_error("Create admin password", SETUP, &error),
        Err(error) => error.into_response(),
    })
}

async fn login(
    State(web): State<Web>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    submission: Submission<Login>,
) -> Result<Response, AuthError> {
    let ip = client_ip(web.secure, peer.ip(), &headers)?;
    match web.auth.login(submission.input, ip).await {
        Ok(token) => web.cookie_response(&token, SESSION_TTL, "/"),
        Err(error) if submission.form => Ok(page_error("Sign in", LOGIN, &error)),
        Err(error) => Err(error),
    }
}

async fn logout(State(web): State<Web>, headers: HeaderMap) -> Result<Response, AuthError> {
    web.auth.logout(session(&headers)).await?;
    web.cookie_response("", 0, "/login")
}

async fn me(State(web): State<Web>, headers: HeaderMap) -> Result<impl IntoResponse, AuthError> {
    let user = web.auth.me(session(&headers)).await?;
    Ok(Json(
        json!({ "username": user.username, "role": user.role }),
    ))
}

async fn list_users(
    State(web): State<Web>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, AuthError> {
    let users = web.auth.list_users(session(&headers)).await?;
    Ok(Json(
        json!({ "users": users, "oidc_admin_group_configured": false }),
    ))
}

async fn create_user(
    State(web): State<Web>,
    headers: HeaderMap,
    input: Result<Json<NewUser>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, AuthError> {
    let input = input.map(|Json(input)| input).map_err(|_| AuthError::Input);
    let user = web.auth.create_user(session(&headers), input).await?;
    Ok(Json(
        json!({ "id": user.id, "username": user.username, "role": user.role }),
    ))
}

async fn update_user(
    State(web): State<Web>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    input: Result<Json<super::users::PatchUser>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, AuthError> {
    let input = input.map(|Json(input)| input).map_err(|_| AuthError::Input);
    let user = web.auth.update_user(session(&headers), id, input).await?;
    Ok(Json(json!({
        "id": user.id,
        "username": user.username,
        "role": user.role,
        "disabled": user.disabled,
        "enabled": user.enabled,
    })))
}

async fn read_settings(
    State(web): State<Web>,
    headers: HeaderMap,
) -> Result<Json<Settings>, AuthError> {
    Ok(Json(web.settings.read(session(&headers)).await?))
}

async fn update_settings(
    State(web): State<Web>,
    headers: HeaderMap,
    input: Result<Json<Patch>, axum::extract::rejection::JsonRejection>,
) -> Result<impl IntoResponse, AuthError> {
    let patch = input.map(|Json(patch)| patch).map_err(|_| AuthError::Input);
    web.settings.update(session(&headers), patch).await?;
    Ok(Json(json!({ "success": true })))
}

fn found(location: &'static str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
}

fn page(title: &str, form: &str, error: Option<&AuthError>) -> Html<String> {
    let error = error.map_or_else(String::new, |error| {
        format!(r#"<p role="alert">{error}</p>"#)
    });
    Html(format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1"><title>{title}</title>
<link rel="stylesheet" href="/static/v2.css">
</head><body class="auth-page"><main class="auth-shell"><section class="auth-card" aria-label="{title}">
<h1>{title}</h1>{error}{form}</section></main></body></html>"#
    ))
}

fn page_error(title: &str, form: &str, error: &AuthError) -> Response {
    (
        error.status(),
        error.response_headers(),
        page(title, form, Some(error)),
    )
        .into_response()
}

impl AuthError {
    fn status(&self) -> StatusCode {
        match self {
            Self::Input | Self::PasswordLength | Self::PasswordMismatch | Self::ClientIp => {
                StatusCode::BAD_REQUEST
            }
            Self::Duplicate | Self::Configured | Self::SelfAccount | Self::LastAdmin => {
                StatusCode::CONFLICT
            }
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Unauthenticated | Self::BadCredentials => StatusCode::UNAUTHORIZED,
            Self::Forbidden
            | Self::Origin
            | Self::AttestationRootsUnconfigured
            | Self::ArmingKeyProofRequired => StatusCode::FORBIDDEN,
            Self::Limited(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::Crypto | Self::Storage(_) => {
                tracing::error!("auth.unavailable");
                StatusCode::SERVICE_UNAVAILABLE
            }
        }
    }

    fn response_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Self::Limited(seconds) = self {
            headers.insert(header::RETRY_AFTER, HeaderValue::from(*seconds));
        }
        headers
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let mut body = json!({ "detail": self.to_string() });
        if matches!(self, Self::ArmingKeyProofRequired) {
            body["code"] = json!("arming_key_proof_required");
        }
        (self.status(), self.response_headers(), Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{Future, poll_fn},
        task::Poll,
        time::Duration,
    };

    use super::*;
    use crate::{auth::password, bootstrap::storage::Database};

    #[tokio::test]
    async fn cancelled_login_finishes_dispatched_lockout() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("data/manager.db");
        let database = Database::open(&path).await?;
        let auth = AuthService::new(database.pool().clone());
        let ip = IpAddr::from([127, 0, 0, 1]);
        let other_ip = IpAddr::from([127, 0, 0, 2]);
        let name = "alex.smith";
        let password = password::random_id()?;
        auth.setup(
            Setup {
                username: Some("alex.smith".into()),
                new_password: password.clone(),
                confirm_password: password.clone(),
            },
            ip,
        )
        .await?;
        for _ in 0..9 {
            let mut limits = auth.limits()?;
            let attempt = limits.reserve(ip, name.into())?;
            assert!(limits.reject(ip, name, attempt)?.is_none());
        }
        let origin = Url::parse("http://127.0.0.1")?;
        let web = Web {
            auth: auth.clone(),
            settings: SettingsService::new(database.pool().clone(), origin.clone()),
            origin: origin.origin(),
            secure: false,
        };
        {
            let mut request = std::pin::pin!(login(
                State(web),
                ConnectInfo(SocketAddr::from((ip, 12345))),
                HeaderMap::new(),
                Submission {
                    input: Login {
                        username: name.into(),
                        password: password::random_id()?,
                    },
                    form: false,
                },
            ));
            // Poll on one thread so cancellation happens before the detached task can run.
            tokio::time::timeout(
                Duration::from_secs(5),
                poll_fn(|cx| {
                    assert!(request.as_mut().poll(cx).is_pending());
                    if matches!(
                        auth.limits()?.reserve(other_ip, name.into()),
                        Err(AuthError::Limited(1))
                    ) {
                        Poll::Ready(Ok::<_, AuthError>(()))
                    } else {
                        Poll::Pending
                    }
                }),
            )
            .await??;
        }
        tokio::time::timeout(Duration::from_secs(5), database.pool().close()).await?;
        assert!(matches!(
            auth.login(Login { username: name.into(), password }, other_ip).await,
            Err(AuthError::Limited(seconds)) if seconds > 1
        ));
        let database = Database::open(&path).await?;
        let lockouts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'auth.lockout'")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(lockouts, 1);
        Ok(())
    }

    #[test]
    fn https_uses_one_forwarded_address_from_a_loopback_peer() -> Result<(), AuthError> {
        let local = IpAddr::from([127, 0, 0, 1]);
        let remote = IpAddr::from([192, 0, 2, 1]);
        let mut headers = HeaderMap::new();
        assert!(matches!(
            client_ip(true, local, &headers),
            Err(AuthError::ClientIp)
        ));
        headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.1"));
        assert_eq!(client_ip(false, local, &headers)?, local);
        assert_eq!(client_ip(true, local, &headers)?, remote);
        assert!(matches!(
            client_ip(true, remote, &headers),
            Err(AuthError::ClientIp)
        ));
        headers.append("x-forwarded-for", HeaderValue::from_static("192.0.2.2"));
        assert!(matches!(
            client_ip(true, local, &headers),
            Err(AuthError::ClientIp)
        ));
        Ok(())
    }

    #[test]
    fn browser_mutations_require_the_configured_origin() -> Result<(), url::ParseError> {
        let origin = Url::parse("https://manager.example:8443")?.origin();
        let mut headers = HeaderMap::new();
        assert!(!matches_origin(&headers, &origin));
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("https://manager.example:8443/login"),
        );
        assert!(matches_origin(&headers, &origin));
        for invalid in [
            "null",
            "http://manager.example:8443",
            "https://manager.example",
            "https://untrusted.example",
        ] {
            headers.insert(header::ORIGIN, HeaderValue::from_static(invalid));
            assert!(!matches_origin(&headers, &origin));
        }
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://manager.example:8443"),
        );
        assert!(matches_origin(&headers, &origin));
        Ok(())
    }
}
