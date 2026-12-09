use serde::Deserialize;
use sqlx::SqliteConnection;

use super::{Assignment, Error};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub(super) level: String,
    pub(super) id: String,
}

impl Scope {
    pub(super) fn validate(&self) -> Result<(), Error> {
        let id = self.id.as_str();
        let valid = match self.level.as_str() {
            "global" => id == "all",
            "vendor" => !id.is_empty() && id.trim() == id,
            "model" => id.split_once(':').is_some_and(|(vendor, model)| {
                !vendor.is_empty() && !model.is_empty() && model.trim() == model
            }),
            "site" | "ap" | "cpe" => numeric_id(id).is_ok(),
            _ => false,
        };
        if valid { Ok(()) } else { Err(Error::Input) }
    }
}

fn numeric_id(raw: &str) -> Result<i64, Error> {
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == raw)
        .ok_or(Error::Input)
}

#[derive(sqlx::FromRow)]
struct Device {
    id: i64,
    vendor: String,
    model: String,
    site_id: i64,
    parent_device_id: Option<i64>,
}

pub(super) async fn read(
    conn: &mut SqliteConnection,
    selector: &str,
) -> Result<Vec<Assignment>, Error> {
    let (level, id) = selector.split_once(':').ok_or(Error::Input)?;
    if level != "device" {
        Scope {
            level: level.into(),
            id: id.into(),
        }
        .validate()?;
        return Ok(sqlx::query_as(
            "SELECT * FROM standard_assignments WHERE scope_level = ? AND scope_id = ?",
        )
        .bind(level)
        .bind(id)
        .fetch_all(conn)
        .await?);
    }

    let device: Device = sqlx::query_as(
        "SELECT id, vendor, model, site_id, parent_device_id FROM devices WHERE id = ?",
    )
    .bind(numeric_id(id)?)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(Error::Missing)?;
    let model_vendor = device.vendor.replace('%', "%25").replace(':', "%3A");
    Ok(sqlx::query_as(
        "WITH scopes(level, id, precedence) AS (
            VALUES ('global', 'all', 1), ('vendor', ?, 2), ('model', ?, 3),
                   ('site', ?, 4), ('ap', ?, 5), ('cpe', ?, 6)
        )
        SELECT a.* FROM scopes s JOIN standard_assignments a
        ON a.scope_level = s.level AND a.scope_id = s.id ORDER BY s.precedence",
    )
    .bind(device.vendor)
    .bind(format!("{model_vendor}:{}", device.model))
    .bind(device.site_id.to_string())
    .bind(device.parent_device_id.unwrap_or(device.id).to_string())
    .bind(device.parent_device_id.map(|_| device.id.to_string()))
    .fetch_all(conn)
    .await?)
}
