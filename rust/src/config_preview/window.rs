use std::{collections::BTreeMap, num::NonZeroUsize};

use jiff::{Timestamp, civil::Weekday, tz::TimeZone};
use serde_json::{Value, json};
use sqlx::SqliteConnection;

use crate::queue::windows::{Decision, ScheduleZone, WindowSettings};

pub(super) async fn read(
    conn: &mut SqliteConnection,
    now: Timestamp,
) -> sqlx::Result<(Value, BTreeMap<String, String>)> {
    let settings: BTreeMap<String, String> = sqlx::query_as(
        "SELECT key, value FROM settings
         WHERE key IN ('schedule_enabled', 'schedule_days', 'schedule_start_hour',
                       'schedule_end_hour', 'timezone')",
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect();

    let value = |key| settings.get(key).map(String::as_str);
    let days = value("schedule_days")
        .unwrap_or_default()
        .split(',')
        .filter_map(|day| match day.trim() {
            "mon" => Some(Weekday::Monday),
            "tue" => Some(Weekday::Tuesday),
            "wed" => Some(Weekday::Wednesday),
            "thu" => Some(Weekday::Thursday),
            "fri" => Some(Weekday::Friday),
            "sat" => Some(Weekday::Saturday),
            "sun" => Some(Weekday::Sunday),
            _ => None,
        })
        .collect::<Vec<_>>();
    let zone = value("timezone").and_then(|name| TimeZone::get(name).ok());
    let window = WindowSettings {
        enabled: value("schedule_enabled") == Some("true"),
        zone: zone.map_or(ScheduleZone::Auto(None), ScheduleZone::Named),
        days: &days,
        start_hour: value("schedule_start_hour")
            .and_then(|hour| hour.parse().ok())
            .unwrap_or(3),
        end_hour: value("schedule_end_hour")
            .and_then(|hour| hour.parse().ok())
            .unwrap_or(4),
        // The forecast uses the calendar cutoff. Firmware ramp timing requires an artifact.
        ramp_minutes: &[30],
        ordinal: NonZeroUsize::MAX,
        stored_cutoff: None,
    };
    let initial = window.admission(now.as_millisecond());
    let (state, next) = match initial {
        Ok(Decision::Disabled) => return Ok((json!({"state": "disabled"}), settings)),
        Ok(Decision::Wait { next_start_utc_ms }) => ("next", Some(next_start_utc_ms)),
        Ok(Decision::Admit(_)) => ("active", None),
        Err(_) => return Ok((json!({"state": "unknown"}), settings)),
    };
    let admission = next.map_or(initial, |start| window.admission(start));
    let forecast = match admission {
        Ok(Decision::Admit(window)) => json!({
            "state": state, "start_date": window.start_date.to_string(),
            "next_start_utc_ms": next, "cutoff_utc_ms": window.cutoff_utc_ms,
        }),
        _ => json!({"state": "unknown"}),
    };
    Ok((forecast, settings))
}
