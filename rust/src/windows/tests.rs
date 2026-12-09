use super::*;

fn at(utc: &str) -> i64 {
    DateTime::parse_from_rfc3339(utc).map_or_else(
        |error| unreachable!("Invalid test timestamp: {error}"),
        |time| time.timestamp_millis(),
    )
}

fn settings(
    days: &[Weekday],
    start_hour: u32,
    end_hour: u32,
    ordinal: usize,
) -> WindowSettings<'_> {
    WindowSettings {
        enabled: true,
        zone: ScheduleZone::Named(chrono_tz::America::Chicago),
        days,
        start_hour,
        end_hour,
        ramp_minutes: &[30, 120],
        ordinal: NonZeroUsize::new(ordinal)
            .unwrap_or_else(|| unreachable!("Window ordinal must be positive")),
        stored_cutoff: None,
    }
}

#[test]
fn overnight_window_uses_start_date_and_weekday() -> Result<(), WindowError> {
    let schedule = settings(&[Weekday::Wed], 22, 2, 3);
    let expected = Decision::Admit(Admission {
        start_date: at_date(2026, 6, 10)?,
        cutoff_utc_ms: at("2026-06-11T06:45:00Z"),
    });
    for now in ["2026-06-11T03:00:00Z", "2026-06-11T06:44:59.999Z"] {
        assert_eq!(schedule.admission(at(now))?, expected);
    }
    assert_eq!(
        schedule.admission(at("2026-06-11T06:45:00Z"))?,
        Decision::Wait {
            next_start_utc_ms: at("2026-06-18T03:00:00Z"),
        }
    );
    Ok(())
}

#[test]
fn equal_hours_end_on_the_next_local_day() -> Result<(), WindowError> {
    let schedule = settings(&[Weekday::Sat], 6, 6, 3);
    assert_eq!(
        schedule.admission(at("2026-03-08T10:00:00Z"))?,
        Decision::Admit(Admission {
            start_date: at_date(2026, 3, 7)?,
            cutoff_utc_ms: at("2026-03-08T10:45:00Z"),
        })
    );
    Ok(())
}

#[test]
fn spring_forward_preserves_an_overnight_window_and_elapsed_ramp() -> Result<(), WindowError> {
    let schedule = settings(&[Weekday::Sat], 23, 5, 3);
    let expected = Decision::Admit(Admission {
        start_date: at_date(2026, 3, 7)?,
        cutoff_utc_ms: at("2026-03-08T09:45:00Z"),
    });
    for now in ["2026-03-08T07:59:00Z", "2026-03-08T08:00:00Z"] {
        assert_eq!(schedule.admission(at(now))?, expected);
    }
    let schedule = settings(&[Weekday::Sun], 1, 5, 2);
    assert_eq!(
        schedule.admission(at("2026-03-08T08:30:00Z"))?,
        Decision::Admit(Admission {
            start_date: at_date(2026, 3, 8)?,
            cutoff_utc_ms: at("2026-03-08T09:00:00Z"),
        })
    );
    Ok(())
}

#[test]
fn spring_gap_shifts_a_missing_start_by_the_offset_change() -> Result<(), WindowError> {
    let schedule = settings(&[Weekday::Sun], 2, 4, 1);
    let start = at("2026-03-08T08:00:00Z");
    assert_eq!(
        schedule.admission(start - 1)?,
        Decision::Wait {
            next_start_utc_ms: start
        }
    );
    assert!(matches!(schedule.admission(start)?, Decision::Admit(_)));
    assert_eq!(
        settings(&[Weekday::Sun], 2, 3, 1).admission(start)?,
        Decision::Wait {
            next_start_utc_ms: at("2026-03-15T07:00:00Z")
        }
    );
    Ok(())
}

#[test]
fn repeated_hour_keeps_the_same_window_without_resetting_the_ramp() -> Result<(), WindowError> {
    let schedule = settings(&[Weekday::Sun], 1, 4, 2);
    let expected = Decision::Admit(Admission {
        start_date: at_date(2026, 11, 1)?,
        cutoff_utc_ms: at("2026-11-01T08:00:00Z"),
    });
    for now in ["2026-11-01T01:15:00-05:00", "2026-11-01T01:15:00-06:00"] {
        assert_eq!(schedule.admission(at(now))?, expected);
    }
    Ok(())
}

#[test]
fn persisted_cutoff_only_applies_to_its_start_date() -> Result<(), WindowError> {
    let mut schedule = settings(&[Weekday::Mon, Weekday::Tue], 10, 13, 1);
    schedule.ramp_minutes = &[120];
    let cutoff = at("2026-01-12T16:30:00Z");
    schedule.stored_cutoff = Some(StoredCutoff {
        start_date: at_date(2026, 1, 12)?,
        utc_ms: cutoff,
    });
    let next = at("2026-01-13T16:00:00Z");
    assert_eq!(
        schedule.admission(cutoff)?,
        Decision::Wait {
            next_start_utc_ms: next
        }
    );
    assert_eq!(
        schedule.admission(next)?,
        Decision::Admit(Admission {
            start_date: at_date(2026, 1, 13)?,
            cutoff_utc_ms: at("2026-01-13T18:00:00Z"),
        })
    );
    Ok(())
}

#[test]
fn unresolved_site_zone_and_malformed_ramp_block_admission() {
    let mut schedule = settings(&[Weekday::Wed], 22, 2, 1);
    schedule.zone = ScheduleZone::Auto(None);
    assert!(matches!(
        schedule.admission(0),
        Err(WindowError::InvalidSettings)
    ));
    schedule.zone = ScheduleZone::Auto(Some(chrono_tz::UTC));
    assert!(matches!(schedule.admission(0), Ok(Decision::Wait { .. })));
    schedule.ramp_minutes = &[120, 30];
    assert!(matches!(
        schedule.admission(0),
        Err(WindowError::InvalidSettings)
    ));
}

fn at_date(year: i32, month: u32, day: u32) -> Result<NaiveDate, WindowError> {
    NaiveDate::from_ymd_opt(year, month, day).ok_or(WindowError::DateRange)
}
