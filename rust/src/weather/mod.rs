use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{Extension, Json, Router, extract::State, http::StatusCode, routing::get};
use jiff::Timestamp;
use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::{Mutex, RwLock};

use crate::auth::InventoryActor;

mod provider;

const FRESHNESS: Duration = Duration::from_mins(15);
const MAX_AGE_MS: i64 = 45 * 60 * 1_000;
const DEFAULT_MIN_C: f64 = -4.0;
const EXPIRED: &str = "Weather Guard observation has an expired or invalid timestamp.";
pub(crate) const UNAVAILABLE: &str = "Weather Guard cannot verify current temperature.";

#[derive(Clone, Default)]
pub(crate) struct Guard(Arc<Cache>);

#[derive(Default)]
struct Cache {
    entry: RwLock<Option<Entry>>,
    refresh: Mutex<()>,
}

struct Entry {
    zip: String,
    checked: Instant,
    sample: Option<Sample>,
}

#[derive(Clone, Copy)]
struct Sample {
    temp_c: f64,
    sampled_at: Timestamp,
}

impl Sample {
    fn is_usable(self, now: Timestamp) -> bool {
        let age = now.as_millisecond() - self.sampled_at.as_millisecond();
        (0..=MAX_AGE_MS).contains(&age)
    }
}

#[derive(Default)]
struct Settings {
    enabled: bool,
    zip: Option<String>,
    min_c: Option<f64>,
}

impl Settings {
    async fn load(conn: &mut SqliteConnection) -> Result<Self, sqlx::Error> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT key, value FROM settings WHERE key IN
             ('weather_check_enabled', 'zip_code', 'min_temperature_c')",
        )
        .fetch_all(conn)
        .await?;
        let mut settings = Self {
            min_c: Some(DEFAULT_MIN_C),
            ..Self::default()
        };
        for (key, value) in rows {
            match key.as_str() {
                "weather_check_enabled" => settings.enabled = value != "false",
                "zip_code" => settings.zip = Some(value),
                "min_temperature_c" => {
                    settings.min_c = value.parse().ok().filter(|c| (-100.0..=100.0).contains(c));
                }
                _ => {}
            }
        }
        Ok(settings)
    }

    fn zip(&self) -> Option<&str> {
        self.zip
            .as_deref()
            .filter(|zip| zip.len() == 5 && zip.bytes().all(|b| b.is_ascii_digit()))
    }

    fn status(self, sample: Option<Sample>, now: Timestamp) -> WeatherStatus {
        let (status, detail) = match (self.enabled, self.zip(), self.min_c, sample) {
            (false, _, _, _) => (StateName::Disabled, "Weather Guard is disabled."),
            (_, None, _, _) => (
                StateName::Stale,
                "Set a valid five-digit US ZIP code for Weather Guard.",
            ),
            (_, _, None, _) => (
                StateName::Stale,
                "Set a valid minimum temperature for Weather Guard.",
            ),
            (_, _, Some(min), Some(sample)) if sample.is_usable(now) => {
                if sample.temp_c < min {
                    (
                        StateName::Cold,
                        "Weather Guard holds firmware updates below the minimum temperature.",
                    )
                } else {
                    (
                        StateName::Ok,
                        "Temperature meets the Weather Guard minimum.",
                    )
                }
            }
            (_, _, _, Some(_)) => (StateName::Stale, EXPIRED),
            _ => (StateName::Stale, UNAVAILABLE),
        };
        WeatherStatus {
            enabled: self.enabled,
            status,
            temp_c: sample.map(|s| s.temp_c),
            temp_f: sample.map(|s| fahrenheit(s.temp_c)),
            min_temp_c: self.min_c,
            min_temp_f: self.min_c.map(fahrenheit),
            zip_code: self.zip,
            sampled_at: sample.map(|s| s.sampled_at.to_string()),
            detail,
        }
    }
}

fn fahrenheit(c: f64) -> f64 {
    c.mul_add(1.8, 32.0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum StateName {
    Ok,
    Cold,
    Stale,
    Disabled,
}

#[derive(Serialize)]
pub(crate) struct WeatherStatus {
    enabled: bool,
    status: StateName,
    temp_c: Option<f64>,
    temp_f: Option<f64>,
    min_temp_c: Option<f64>,
    min_temp_f: Option<f64>,
    zip_code: Option<String>,
    sampled_at: Option<String>,
    detail: &'static str,
}

impl WeatherStatus {
    pub(crate) fn hold_reason(&self) -> Option<&'static str> {
        matches!(self.status, StateName::Cold | StateName::Stale).then_some(self.detail)
    }
}

pub(crate) fn hold_response(reason: &'static str) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "detail": reason,
            "weather_hold": true,
            "weather_unavailable": matches!(reason, UNAVAILABLE | EXPIRED),
        })),
    )
}

impl Guard {
    pub(crate) async fn refresh(&self, db: &SqlitePool) -> Result<(), sqlx::Error> {
        let settings = Settings::load(&mut *db.acquire().await?).await?;
        if let Some(zip) = settings
            .zip()
            .filter(|_| settings.enabled && settings.min_c.is_some())
        {
            self.refresh_zip(zip, provider::fetch(zip)).await;
        }
        Ok(())
    }

    async fn refresh_zip(
        &self,
        zip: &str,
        fetch: impl Future<Output = Result<Sample, provider::Error>>,
    ) {
        let _refresh = self.0.refresh.lock().await;
        if self
            .0
            .entry
            .read()
            .await
            .as_ref()
            .is_some_and(|entry| entry.zip == zip && entry.checked.elapsed() < FRESHNESS)
        {
            return;
        }
        let sample = match fetch.await {
            Ok(sample) => Some(sample),
            Err(error) => {
                tracing::warn!(%error, "weather.refresh_failed");
                None
            }
        };
        *self.0.entry.write().await = Some(Entry {
            zip: zip.to_owned(),
            checked: Instant::now(),
            sample,
        });
    }

    pub(crate) async fn cached(
        &self,
        conn: &mut SqliteConnection,
    ) -> Result<WeatherStatus, sqlx::Error> {
        let settings = Settings::load(conn).await?;
        let sample = if settings.enabled {
            let entry = self.0.entry.read().await;
            entry
                .as_ref()
                .filter(|entry| Some(entry.zip.as_str()) == settings.zip())
                .and_then(|entry| entry.sample)
        } else {
            None
        };
        Ok(settings.status(sample, Timestamp::now()))
    }
}

pub(crate) fn router(db: SqlitePool, guard: Guard) -> Router {
    Router::new()
        .route("/api/weather/status", get(read))
        .with_state((db, guard))
}

async fn read(
    State((db, guard)): State<(SqlitePool, Guard)>,
    Extension(_): Extension<InventoryActor>,
) -> Result<Json<WeatherStatus>, StatusCode> {
    guard
        .refresh(&db)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut conn = db
        .acquire()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    guard
        .cached(&mut conn)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests;
