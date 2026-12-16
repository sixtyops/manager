use reqwest::header::SET_COOKIE;

use super::{
    Duration, HeaderValue, Json, PollError, ReadError, Response, SESSION_PATH, Value, flag, string,
};

pub(super) fn login_refusal(bytes: &[u8], json: Option<&Json>) -> Option<PollError> {
    let html = String::from_utf8_lossy(bytes);
    let message = match json {
        Some(fields) => string(fields, "msg").unwrap_or_default(),
        None => &html,
    }
    .to_ascii_lowercase();
    if message.contains("max_user_number_reached") {
        return Some(PollError::SessionLimit {
            retry_after: Duration::from_secs(60),
        });
    }
    if let Some((_, timer)) = message.split_once("account is locked") {
        let minutes = lockout_minutes(timer).unwrap_or(1).max(1);
        return Some(PollError::AccountLocked {
            retry_after: Duration::from_secs(u64::from(minutes) * 60),
        });
    }
    if json.map_or_else(|| password_change_message(&message), password_change_fields) {
        return Some(PollError::PasswordChangeRequired);
    }
    json.filter(|fields| flag(fields.get("success"), 0) || flag(fields.get("statusCode"), 401))
        .map(|_| ReadError::Authentication.into())
}

fn lockout_minutes(timer: &str) -> Option<u32> {
    timer.match_indices("minute").find_map(|(index, marker)| {
        let after = &timer[index + marker.len()..];
        if !after
            .strip_prefix('s')
            .unwrap_or(after)
            .trim_start()
            .starts_with("left")
        {
            return None;
        }
        let before = timer[..index].trim_end();
        let digits = before.rsplit(|ch: char| !ch.is_ascii_digit()).next()?;
        digits.parse().ok()
    })
}

fn password_change_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "password_change_required",
        "must change password",
        "change your password",
        "password must be changed",
        "password_expired",
        "changepassword",
        "newpasswordrequired",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

fn password_change_fields(fields: &Json) -> bool {
    fields.iter().any(|(key, value)| {
        if key == "stok" {
            return false;
        }
        let is_flag = [
            "changePassword",
            "newPasswordRequired",
            "password_change_required",
            "password_expired",
        ]
        .iter()
        .any(|name| key.eq_ignore_ascii_case(name));
        (is_flag
            && (value.as_bool() == Some(true)
                || flag(Some(value), 1)
                || value.as_str().is_some_and(|text| {
                    ["true", "yes", "on", "1"]
                        .iter()
                        .any(|flag| text.trim().eq_ignore_ascii_case(flag))
                })))
            || password_change_value(value)
    })
}

fn password_change_value(value: &Value) -> bool {
    match value {
        Value::String(text) => password_change_message(text),
        Value::Object(fields) => password_change_fields(fields),
        Value::Array(values) => values.iter().any(password_change_value),
        _ => false,
    }
}

pub(super) fn redirect_token(path: &str) -> Option<&str> {
    let path = path.strip_prefix(SESSION_PATH)?;
    path.strip_suffix("/admin")
        .or_else(|| path.strip_suffix("/admin/"))
        .filter(|token| safe_token(token))
}

pub(super) fn login_body_token(fields: &Json) -> Option<&str> {
    fields
        .get("stok")?
        .as_str()
        .filter(|token| safe_token(token))
}

/// Read `userRole` from the login reply. The web UI sends it back as a cookie.
pub(super) fn login_role(fields: &Json) -> Option<String> {
    let role = match fields.get("userRole")? {
        Value::String(role) => role.clone(),
        Value::Number(role) => role.to_string(),
        _ => return None,
    };
    safe_token(&role).then_some(role)
}

/// Build the cookies the web UI sends on logout: the session cookie,
/// `stok_<port>` and `usernameType_<port>`.
pub(super) fn logout_cookies(
    session: &super::Session,
    port: u16,
) -> Result<HeaderValue, ReadError> {
    let role = session
        .role
        .as_ref()
        .map_or_default(|role| format!("; usernameType_{port}={role}"));
    let cookies = format!(
        "{}; stok_{port}={}{role}",
        session
            .cookie
            .to_str()
            .map_err(|_| ReadError::InvalidResponse)?,
        session.stok
    );
    let mut cookies = HeaderValue::from_str(&cookies).map_err(|_| ReadError::InvalidResponse)?;
    cookies.set_sensitive(true);
    Ok(cookies)
}

fn safe_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 128
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn safe_cookie_name(name: &str) -> bool {
    name.strip_prefix("sysauth_").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.len() <= 128
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    })
}

pub(super) fn session_cookie(response: &Response) -> Option<HeaderValue> {
    let mut cookies = response.headers().get_all(SET_COOKIE).iter().filter_map(|value| {
        let pair = value.to_str().ok()?.split(';').next()?;
        let (name, value) = pair.split_once('=')?;
        if !safe_cookie_name(name) || value.is_empty()
            || !value.bytes().all(|byte| matches!(byte, b'!' | b'#'..=b'+' | b'-'..=b':' | b'<'..=b'[' | b']'..=b'~'))
        {
            return None;
        }
        let mut cookie = HeaderValue::from_str(pair).ok()?;
        cookie.set_sensitive(true);
        Some(cookie)
    });
    let cookie = cookies.next()?;
    cookies.next().is_none().then_some(cookie)
}
