//! Server-resolved scheduled maintenance windows.
//!
//! The window is derived only from the durable `settings` rows. A browser
//! clock or a caller-supplied date never selects a window.

use std::collections::BTreeMap;

use axum::{Extension, Json, extract::State, http::StatusCode};
use jiff::{
    Span, Timestamp,
    civil::{Time, Weekday},
    tz::TimeZone,
};
use serde_json::{Value, json};

use crate::auth::Admin;

use super::super::Store;

const MINUTE_MS: i64 = 60_000;
const ADMISSION_RESERVE_MS: i64 = 15 * MINUTE_MS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScheduledWindow {
    pub window_key: String,
    pub start_utc_ms: i64,
    pub window_end_utc_ms: i64,
    pub cutoff_utc_ms: i64,
    pub timezone: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScheduleError {
    Disabled,
    Invalid,
}

impl ScheduleError {
    pub(super) fn message(&self) -> &'static str {
        match self {
            Self::Disabled => "The firmware schedule is disabled or not configured.",
            Self::Invalid => "The firmware schedule settings are invalid.",
        }
    }
}

/// Read the schedule settings and resolve the active or next window.
pub(crate) async fn resolve_next(
    db: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
    now_utc_ms: i64,
    ramp_ordinal: Option<i64>,
) -> Result<ScheduledWindow, ScheduleError> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM settings WHERE key IN (?,?,?,?,?,?)")
            .bind("schedule_enabled")
            .bind("schedule_days")
            .bind("schedule_start_hour")
            .bind("schedule_end_hour")
            .bind("timezone")
            .bind("firmware_window_ramp_minutes")
            .fetch_all(db)
            .await
            .map_err(|_| ScheduleError::Invalid)?;
    let settings: BTreeMap<String, String> = rows.into_iter().collect();
    resolve_from_settings(&settings, now_utc_ms, ramp_ordinal)
}

pub(crate) fn resolve_from_settings(
    settings: &BTreeMap<String, String>,
    now_utc_ms: i64,
    ramp_ordinal: Option<i64>,
) -> Result<ScheduledWindow, ScheduleError> {
    if settings.get("schedule_enabled").map(String::as_str) != Some("true") {
        return Err(ScheduleError::Disabled);
    }
    let days_text = settings
        .get("schedule_days")
        .filter(|value| !value.trim().is_empty())
        .ok_or(ScheduleError::Invalid)?;
    let mut days = Vec::new();
    for day in days_text
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        days.push(match day {
            "mon" => Weekday::Monday,
            "tue" => Weekday::Tuesday,
            "wed" => Weekday::Wednesday,
            "thu" => Weekday::Thursday,
            "fri" => Weekday::Friday,
            "sat" => Weekday::Saturday,
            "sun" => Weekday::Sunday,
            _ => return Err(ScheduleError::Invalid),
        });
    }
    if days.is_empty() {
        return Err(ScheduleError::Invalid);
    }
    let timezone_name = settings
        .get("timezone")
        .filter(|tz| !tz.is_empty() && *tz != "auto")
        .ok_or(ScheduleError::Invalid)?;
    let zone = TimeZone::get(timezone_name).map_err(|_| ScheduleError::Invalid)?;
    let start_hour = parse_hour(settings.get("schedule_start_hour"))?;
    let end_hour = parse_hour(settings.get("schedule_end_hour"))?;
    if start_hour == end_hour {
        return Err(ScheduleError::Invalid);
    }
    let ramp_minutes = parse_ramp(settings.get("firmware_window_ramp_minutes"))?;
    let start_time = Time::new(start_hour, 0, 0, 0).map_err(|_| ScheduleError::Invalid)?;
    let end_time = Time::new(end_hour, 0, 0, 0).map_err(|_| ScheduleError::Invalid)?;
    let now = Timestamp::from_millisecond(now_utc_ms).map_err(|_| ScheduleError::Invalid)?;
    let yesterday = zone
        .to_datetime(now)
        .date()
        .yesterday()
        .map_err(|_| ScheduleError::Invalid)?;
    // Two weeks cover a weekly start that falls entirely in a clock gap.
    for offset in 0..=15 {
        let date = yesterday
            .checked_add(Span::new().days(offset))
            .map_err(|_| ScheduleError::Invalid)?;
        if !days.contains(&date.weekday()) {
            continue;
        }
        let end_date = if end_time < start_time {
            date.tomorrow().map_err(|_| ScheduleError::Invalid)?
        } else {
            date
        };
        let start_utc_ms = boundary(&zone, date, start_time)?;
        let window_end_utc_ms = boundary(&zone, end_date, end_time)?;
        let mut cutoff_utc_ms = window_end_utc_ms - ADMISSION_RESERVE_MS;
        if let Some(ordinal) = ramp_ordinal
            && ordinal > 0
            && let Some(minutes) =
                ramp_minutes.get(usize::try_from(ordinal - 1).map_err(|_| ScheduleError::Invalid)?)
        {
            cutoff_utc_ms = cutoff_utc_ms.min(start_utc_ms + i64::from(*minutes) * MINUTE_MS);
        }
        if start_utc_ms >= cutoff_utc_ms || now_utc_ms >= cutoff_utc_ms {
            continue;
        }
        let window_key =
            format!("sched:{date}T{start_hour:02}:00..{end_hour:02}:00@{timezone_name}");
        return Ok(ScheduledWindow {
            window_key,
            start_utc_ms,
            window_end_utc_ms,
            cutoff_utc_ms,
            timezone: timezone_name.clone(),
        });
    }
    Err(ScheduleError::Invalid)
}

/// Limit the cutoff of a resolved window with the configured minute ramp.
pub(crate) async fn apply_ramp(
    db: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
    window: &mut ScheduledWindow,
    ramp_ordinal: i64,
    now_utc_ms: i64,
) -> Result<(), ScheduleError> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='firmware_window_ramp_minutes'")
            .fetch_optional(db)
            .await
            .map_err(|_| ScheduleError::Invalid)?;
    let minutes = parse_ramp(value.as_ref())?;
    window.cutoff_utc_ms = ramp_cutoff(window, &minutes, ramp_ordinal, now_utc_ms);
    Ok(())
}

/// The ramp counts minutes of work. A late start in an open window ramps from now, on the minute.
fn ramp_cutoff(
    window: &ScheduledWindow,
    minutes: &[u8],
    ramp_ordinal: i64,
    now_utc_ms: i64,
) -> i64 {
    let Some(ramp) = usize::try_from(ramp_ordinal - 1)
        .ok()
        .and_then(|index| minutes.get(index))
    else {
        return window.cutoff_utc_ms;
    };
    let anchor = window
        .start_utc_ms
        .max(now_utc_ms - now_utc_ms.rem_euclid(MINUTE_MS));
    window
        .cutoff_utc_ms
        .min(anchor + i64::from(*ramp) * MINUTE_MS)
}

fn parse_hour(value: Option<&String>) -> Result<i8, ScheduleError> {
    let hour: i8 = value
        .ok_or(ScheduleError::Invalid)?
        .trim()
        .parse()
        .map_err(|_| ScheduleError::Invalid)?;
    if (0..=23).contains(&hour) {
        Ok(hour)
    } else {
        Err(ScheduleError::Invalid)
    }
}

fn parse_ramp(value: Option<&String>) -> Result<Vec<u8>, ScheduleError> {
    let Some(value) = value else {
        return Ok(vec![30, 120]);
    };
    let minutes: Vec<u8> = serde_json::from_str(value).map_err(|_| ScheduleError::Invalid)?;
    if minutes.is_empty() || !minutes.iter().all(|m| (30..=120).contains(m)) || !minutes.is_sorted()
    {
        return Err(ScheduleError::Invalid);
    }
    Ok(minutes)
}

fn boundary(zone: &TimeZone, date: jiff::civil::Date, time: Time) -> Result<i64, ScheduleError> {
    zone.to_ambiguous_timestamp(date.to_datetime(time))
        .compatible()
        .map(Timestamp::as_millisecond)
        .map_err(|_| ScheduleError::Invalid)
}

/// `GET /api/firmware/next-window`: read-only admin preview of the next
/// (or currently open) server-resolved scheduled maintenance window.
pub(crate) async fn next_window(
    State(store): State<Store>,
    Extension(_admin): Extension<Admin>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let now_utc_ms = Timestamp::now().as_millisecond();
    match resolve_next(&store.database, now_utc_ms, None).await {
        Ok(window) => Ok(Json(json!({
            "enabled": true,
            "window_key": window.window_key,
            "start_utc_ms": window.start_utc_ms,
            "window_end_utc_ms": window.window_end_utc_ms,
            "cutoff_utc_ms": window.cutoff_utc_ms,
            "timezone": window.timezone,
        }))),
        Err(ScheduleError::Disabled) => Ok(Json(json!({"enabled": false}))),
        Err(error @ ScheduleError::Invalid) => Err((
            StatusCode::CONFLICT,
            Json(json!({"detail": error.message()})),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_start_ramps_from_now_and_never_moves_the_window() {
        let window = ScheduledWindow {
            window_key: "w".into(),
            start_utc_ms: 0,
            window_end_utc_ms: 240 * MINUTE_MS,
            cutoff_utc_ms: 225 * MINUTE_MS,
            timezone: "UTC".into(),
        };
        let ramp = [30, 120];
        // Before the window opens, the ramp counts from the start.
        assert_eq!(
            ramp_cutoff(&window, &ramp, 1, -5 * MINUTE_MS),
            30 * MINUTE_MS
        );
        // An hour in, the first ramp step still leaves 30 minutes from now.
        let late = 61 * MINUTE_MS + 1_234;
        assert_eq!(ramp_cutoff(&window, &ramp, 1, late), 91 * MINUTE_MS);
        // The configured cutoff still wins near the window end.
        assert_eq!(
            ramp_cutoff(&window, &ramp, 2, 200 * MINUTE_MS),
            225 * MINUTE_MS
        );
        // Verified history past the ramp list uses the full window.
        assert_eq!(ramp_cutoff(&window, &ramp, 3, late), 225 * MINUTE_MS);
    }

    fn settings(start: &str, end: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("schedule_enabled".into(), "true".into()),
            ("schedule_days".into(), "mon,tue,wed,thu,fri,sat,sun".into()),
            ("schedule_start_hour".into(), start.into()),
            ("schedule_end_hour".into(), end.into()),
            ("timezone".into(), "America/Chicago".into()),
            ("firmware_window_ramp_minutes".into(), "[30,120]".into()),
        ])
    }

    fn at(utc: &str) -> i64 {
        utc.parse::<Timestamp>().unwrap().as_millisecond()
    }

    #[test]
    fn resolves_next_window_strictly_after_now_before_start() {
        // 08:59Z is 02:59 CST on 2026-12-15; the 03:00 window is next.
        let window =
            resolve_from_settings(&settings("3", "4"), at("2026-12-15T08:59:00Z"), Some(3))
                .unwrap();
        assert_eq!(window.start_utc_ms, at("2026-12-15T09:00:00Z"));
        assert_eq!(window.window_end_utc_ms, at("2026-12-15T10:00:00Z"));
        // 15-minute admission reserve: a 03:00-04:00 window cuts off at 03:45.
        assert_eq!(window.cutoff_utc_ms, at("2026-12-15T09:45:00Z"));
        assert_eq!(
            window.window_key,
            "sched:2026-12-15T03:00..04:00@America/Chicago"
        );
    }

    #[test]
    fn active_window_and_ramp_cap_share_the_same_cutoff_rule() {
        let active =
            resolve_from_settings(&settings("3", "4"), at("2026-12-15T09:00:00Z"), Some(3))
                .unwrap();
        assert_eq!(active.start_utc_ms, at("2026-12-15T09:00:00Z"));
        // First used window: the ramp caps the cutoff at start + 30 minutes.
        let ramped =
            resolve_from_settings(&settings("3", "4"), at("2026-12-15T08:00:00Z"), Some(1))
                .unwrap();
        assert_eq!(ramped.cutoff_utc_ms, at("2026-12-15T09:30:00Z"));
        // At the cutoff the window is stale; the next day's window is next.
        let next = resolve_from_settings(&settings("3", "4"), at("2026-12-15T09:45:00Z"), Some(3))
            .unwrap();
        assert_eq!(next.start_utc_ms, at("2026-12-16T09:00:00Z"));
    }

    #[test]
    fn overnight_window_uses_the_start_date_weekday() {
        let window =
            resolve_from_settings(&settings("22", "4"), at("2026-12-16T05:00:00Z"), Some(3))
                .unwrap();
        assert_eq!(window.start_utc_ms, at("2026-12-16T04:00:00Z"));
        assert_eq!(window.window_end_utc_ms, at("2026-12-16T10:00:00Z"));
        assert_eq!(window.cutoff_utc_ms, at("2026-12-16T09:45:00Z"));
        assert_eq!(
            window.window_key,
            "sched:2026-12-15T22:00..04:00@America/Chicago"
        );
    }

    #[test]
    fn spring_forward_window_uses_cdt_after_the_gap() {
        // America/Chicago springs forward on 2026-03-08: 02:00 CST jumps
        // to 03:00 CDT. A 03:00-04:00 window starts at 08:00Z (CDT, UTC-5),
        // not 09:00Z (the winter CST offset).
        let window =
            resolve_from_settings(&settings("3", "4"), at("2026-03-08T07:00:00Z"), Some(3))
                .unwrap();
        assert_eq!(window.start_utc_ms, at("2026-03-08T08:00:00Z"));
        assert_eq!(window.window_end_utc_ms, at("2026-03-08T09:00:00Z"));
        assert_eq!(window.cutoff_utc_ms, at("2026-03-08T08:45:00Z"));
        assert_eq!(
            window.window_key,
            "sched:2026-03-08T03:00..04:00@America/Chicago"
        );
    }

    #[test]
    fn fall_back_window_repeats_the_ambiguous_hour() {
        // America/Chicago falls back on 2026-11-01: 01:00 occurs twice.
        // The compatible start is the first (CDT, UTC-5) 01:00 at 06:00Z,
        // and the 02:00 end is CST (UTC-6) at 08:00Z, so the one-hour
        // wall window spans two elapsed hours.
        let window =
            resolve_from_settings(&settings("1", "2"), at("2026-11-01T05:00:00Z"), Some(3))
                .unwrap();
        assert_eq!(window.start_utc_ms, at("2026-11-01T06:00:00Z"));
        assert_eq!(window.window_end_utc_ms, at("2026-11-01T08:00:00Z"));
        assert_eq!(window.cutoff_utc_ms, at("2026-11-01T07:45:00Z"));
        assert_eq!(
            window.window_key,
            "sched:2026-11-01T01:00..02:00@America/Chicago"
        );
    }

    #[test]
    fn disabled_partial_and_invalid_settings_are_rejected() {
        let now = at("2026-12-15T08:00:00Z");
        let mut disabled = settings("3", "4");
        disabled.insert("schedule_enabled".into(), "false".into());
        assert_eq!(
            resolve_from_settings(&disabled, now, None),
            Err(ScheduleError::Disabled)
        );
        let mut no_days = settings("3", "4");
        no_days.insert("schedule_days".into(), String::new());
        assert_eq!(
            resolve_from_settings(&no_days, now, None),
            Err(ScheduleError::Invalid)
        );
        let mut bad_zone = settings("3", "4");
        bad_zone.insert("timezone".into(), "Mars/Olympus".into());
        assert_eq!(
            resolve_from_settings(&bad_zone, now, None),
            Err(ScheduleError::Invalid)
        );
        let mut auto_zone = settings("3", "4");
        auto_zone.insert("timezone".into(), "auto".into());
        assert_eq!(
            resolve_from_settings(&auto_zone, now, None),
            Err(ScheduleError::Invalid)
        );
        assert_eq!(
            resolve_from_settings(&settings("3", "3"), now, None),
            Err(ScheduleError::Invalid)
        );
        assert_eq!(
            resolve_from_settings(&settings("24", "4"), now, None),
            Err(ScheduleError::Invalid)
        );
    }
}
