//! Resolve scheduled firmware windows using UTC Unix milliseconds.

use std::num::NonZeroUsize;

use jiff::{
    Span, Timestamp,
    civil::{Date, Time, Weekday},
    tz::TimeZone,
};

#[cfg(test)]
mod tests;

const MINUTE_MS: i64 = 60_000;

/// Why the scheduler could not calculate admission.
#[derive(Debug, thiserror::Error)]
pub enum WindowError {
    #[error("Maintenance window settings are invalid or the schedule time zone is unavailable")]
    InvalidSettings,
    #[error("Maintenance window time is outside the supported date range")]
    DateRange,
}

/// A target's recorded cutoff for one schedule-local start date.
#[derive(Clone, Copy)]
pub struct StoredCutoff {
    /// Date on which the window started in the scheduler time zone.
    pub start_date: Date,
    /// Recorded cutoff in UTC Unix milliseconds.
    pub utc_ms: i64,
}

/// The configured scheduler zone or the result of automatic zone selection.
#[derive(Clone)]
pub enum ScheduleZone {
    Named(TimeZone),
    Auto(Option<TimeZone>),
}

/// Settings and durable timing for the selected firmware target.
pub struct WindowSettings<'a> {
    pub enabled: bool,
    pub zone: ScheduleZone,
    /// Local weekdays on which a window can start.
    pub days: &'a [Weekday],
    pub start_hour: i8,
    pub end_hour: i8,
    pub ramp_minutes: &'a [u8],
    /// One-based index of the target's current or next used window.
    pub ordinal: NonZeroUsize,
    /// The target's cutoff from durable timing, if one was recorded.
    pub stored_cutoff: Option<StoredCutoff>,
}

/// The active window and its exclusive cutoff for new starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admission {
    pub start_date: Date,
    pub cutoff_utc_ms: i64,
}

/// The decision for a new scheduled start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// A new start is within the active window and before cutoff.
    Admit(Admission),
    /// Auto-Update is off or no weekdays are selected.
    Disabled,
    /// Defer new starts until the next eligible start in UTC Unix milliseconds.
    Wait { next_start_utc_ms: i64 },
}

impl WindowSettings<'_> {
    /// Calculate admission at an injected UTC instant.
    ///
    /// # Errors
    /// Returns an error for invalid settings, an unavailable zone or a date outside
    /// the supported range.
    pub fn admission(&self, now_ms: i64) -> Result<Decision, WindowError> {
        if !self.enabled || self.days.is_empty() {
            return Ok(Decision::Disabled);
        }
        if self.ramp_minutes.is_empty()
            || !self.ramp_minutes.is_sorted()
            || !self
                .ramp_minutes
                .iter()
                .all(|minutes| (30..=120).contains(minutes))
        {
            return Err(WindowError::InvalidSettings);
        }
        let zone = match &self.zone {
            ScheduleZone::Named(zone) | ScheduleZone::Auto(Some(zone)) => zone,
            ScheduleZone::Auto(None) => return Err(WindowError::InvalidSettings),
        };
        let start_time =
            Time::new(self.start_hour, 0, 0, 0).map_err(|_| WindowError::InvalidSettings)?;
        let end_time =
            Time::new(self.end_hour, 0, 0, 0).map_err(|_| WindowError::InvalidSettings)?;
        let now = Timestamp::from_millisecond(now_ms).map_err(|_| WindowError::DateRange)?;
        let yesterday = zone
            .to_datetime(now)
            .date()
            .yesterday()
            .map_err(|_| WindowError::DateRange)?;
        // Two weeks cover a weekly start that falls entirely in a clock gap.
        for offset in 0..=15 {
            let date = yesterday
                .checked_add(Span::new().days(offset))
                .map_err(|_| WindowError::DateRange)?;
            if !self.days.contains(&date.weekday()) {
                continue;
            }
            let end_date = if end_time <= start_time {
                date.tomorrow().map_err(|_| WindowError::DateRange)?
            } else {
                date
            };
            let start = boundary(zone, date, start_time)?;
            let end = boundary(zone, end_date, end_time)?;
            let mut cutoff = end - 15 * MINUTE_MS;
            if let Some(minutes) = self.ramp_minutes.get(self.ordinal.get() - 1) {
                cutoff = cutoff.min(start + i64::from(*minutes) * MINUTE_MS);
            }
            if let Some(stored) = self.stored_cutoff.filter(|value| value.start_date == date) {
                cutoff = cutoff.min(stored.utc_ms);
            }
            if start >= cutoff || now_ms >= cutoff {
                continue;
            }
            if now_ms < start {
                return Ok(Decision::Wait {
                    next_start_utc_ms: start,
                });
            }
            return Ok(Decision::Admit(Admission {
                start_date: date,
                cutoff_utc_ms: cutoff,
            }));
        }
        Err(WindowError::DateRange)
    }
}

fn boundary(zone: &TimeZone, date: Date, time: Time) -> Result<i64, WindowError> {
    // Use the pre-transition offset for repeated and skipped local times.
    zone.to_ambiguous_timestamp(date.to_datetime(time))
        .compatible()
        .map(Timestamp::as_millisecond)
        .map_err(|_| WindowError::DateRange)
}
