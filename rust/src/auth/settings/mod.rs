use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;
use sqlx::SqlitePool;
use url::Url;

use super::{Audit, AuthError, authenticate};

#[cfg(test)]
mod tests;

const CHANGED: &str = "settings.changed";
const SLACK_WEBHOOK: &str = "slack_webhook_url";

pub(super) type Patch = BTreeMap<String, Value>;

#[derive(Serialize)]
pub(super) struct Settings {
    settings: BTreeMap<String, String>,
    resolved_temperature_unit: &'static str,
}

#[derive(Clone)]
pub(super) struct SettingsService(SqlitePool);

impl SettingsService {
    pub(super) fn new(db: SqlitePool) -> Self {
        Self(db)
    }

    pub(super) async fn read(&self, token: Option<&str>) -> Result<Settings, AuthError> {
        let mut tx = self.0.begin().await?;
        authenticate(&mut tx, token, false).await?;
        let mut settings: BTreeMap<String, String> =
            sqlx::query_as::<_, (String, String)>("SELECT key, value FROM settings")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .filter(|(key, _)| known_key(key))
                .collect();
        tx.commit().await?;

        if let Some(url) = settings
            .get_mut(SLACK_WEBHOOK)
            .filter(|url| !url.is_empty())
        {
            "********".clone_into(url);
        }
        settings
            .entry("firmware_window_ramp_minutes".into())
            .or_insert_with(|| "[30,120]".into());
        let resolved_temperature_unit = match settings.get("temperature_unit").map(String::as_str) {
            Some("c") => "c",
            _ => "f",
        };
        Ok(Settings {
            settings,
            resolved_temperature_unit,
        })
    }

    pub(super) async fn update(
        &self,
        token: Option<&str>,
        patch: Result<Patch, AuthError>,
    ) -> Result<(), AuthError> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        let actor = authenticate(&mut tx, token, true).await?;
        let patch = patch?;
        if patch.is_empty() {
            return Err(AuthError::Input);
        }
        let values = patch
            .iter()
            .map(|(key, value)| normalize(key, value).map(|value| (key, value)))
            .collect::<Result<Vec<_>, _>>()?;

        let mut changed = false;
        for (key, value) in values {
            let result = sqlx::query(
                "INSERT INTO settings (key, value) VALUES (?, ?)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value
                 WHERE settings.value != excluded.value",
            )
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
            changed |= result.rows_affected() != 0;
        }
        let audit = if changed {
            let audit = Audit::new()?;
            audit
                .record(&mut tx, Some(&actor.username), CHANGED, Some("settings"))
                .await?;
            Some(audit)
        } else {
            None
        };
        tx.commit().await?;
        if let Some(audit) = audit {
            tracing::info!(name: "settings.changed", request_id = %audit.0, actor = %actor.username, "settings.changed");
        }
        Ok(())
    }
}

fn known_key(key: &str) -> bool {
    matches!(
        key,
        "schedule_enabled"
            | "schedule_days"
            | "schedule_start_hour"
            | "schedule_end_hour"
            | "bank_mode"
            | "allow_downgrade"
            | "timezone"
            | "zip_code"
            | "weather_check_enabled"
            | "min_temperature_c"
            | "temperature_unit"
            | "schedule_scope"
            | "schedule_scope_data"
            | "firmware_beta_enabled"
            | "firmware_canary_hold_days"
            | "firmware_update_cooldown_days"
            | "firmware_window_ramp_minutes"
            | SLACK_WEBHOOK
            | "autoupdate_enabled"
    )
}

fn normalize(key: &str, value: &Value) -> Result<String, AuthError> {
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Bool(_) | Value::Number(_) => value.to_string(),
        Value::Array(_) if key == "firmware_window_ramp_minutes" => value.to_string(),
        _ => return Err(AuthError::Input),
    };
    let valid = match key {
        "schedule_enabled"
        | "allow_downgrade"
        | "weather_check_enabled"
        | "firmware_beta_enabled"
        | "autoupdate_enabled" => matches!(text.as_str(), "true" | "false"),
        "temperature_unit" => matches!(text.as_str(), "auto" | "c" | "f"),
        "bank_mode" => matches!(text.as_str(), "one" | "both"),
        "schedule_scope" => matches!(text.as_str(), "all" | "sites" | "aps"),
        "schedule_start_hour" | "schedule_end_hour" => valid_integer(&text, 0, 23),
        "firmware_canary_hold_days" => valid_integer(&text, 6, 365),
        "firmware_update_cooldown_days" => valid_integer(&text, 0, 365),
        "min_temperature_c" => text
            .parse::<f64>()
            .is_ok_and(|c| (-100.0..=100.0).contains(&c)),
        "schedule_days" => csv(&text)
            .all(|day| matches!(day, "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun")),
        "firmware_window_ramp_minutes" => {
            let minutes = serde_json::from_str::<Vec<u8>>(&text).map_err(|_| AuthError::Input)?;
            if minutes.is_empty()
                || !minutes.iter().all(|n| (30..=120).contains(n))
                || !minutes.is_sorted()
            {
                return Err(AuthError::Input);
            }
            return Ok(serde_json::json!(minutes).to_string());
        }
        "timezone" => {
            value.is_string()
                && text.split('/').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
                })
        }
        SLACK_WEBHOOK => {
            value.is_string()
                && (text.is_empty()
                    || Url::parse(&text).is_ok_and(|url| {
                        url.scheme() == "https"
                            && matches!(
                                url.host_str(),
                                Some("hooks.slack.com" | "hooks.slack-gov.com")
                            )
                            && url.username().is_empty()
                            && url.password().is_none()
                            && url.port().is_none()
                            && url.path().starts_with("/services/")
                    }))
        }
        "zip_code" | "schedule_scope_data" => value.is_string(),
        _ => false,
    };
    valid.then_some(text).ok_or(AuthError::Input)
}

fn csv(text: &str) -> impl Iterator<Item = &str> {
    text.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
}

fn valid_integer(text: &str, min: u16, max: u16) -> bool {
    text.parse::<u16>()
        .is_ok_and(|value| (min..=max).contains(&value))
}
