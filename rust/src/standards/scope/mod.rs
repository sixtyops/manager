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
            "model" => id.split_once(':').is_some_and(|(encoded_vendor, model)| {
                let vendor = encoded_vendor.replace("%3A", ":").replace("%25", "%");
                model_id(&vendor, model).is_some_and(|canonical| canonical == id)
            }),
            "site" | "ap_group" | "ap" | "cpe" => numeric_id(id).is_ok(),
            _ => false,
        };
        if valid { Ok(()) } else { Err(Error::Input) }
    }
}

fn model_id(vendor: &str, model: &str) -> Option<String> {
    if vendor.is_empty() || vendor.trim() != vendor || model.is_empty() || model.trim() != model {
        return None;
    }
    let encoded_vendor = vendor.replace('%', "%25").replace(':', "%3A");
    Some(format!("{encoded_vendor}:{model}"))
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
    group_id: Option<i64>,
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
        "SELECT d.id, d.vendor, d.model, d.site_id, d.parent_device_id, m.group_id
         FROM devices d LEFT JOIN ap_group_memberships m
         ON m.ap_id = coalesce(d.parent_device_id, d.id) WHERE d.id = ?",
    )
    .bind(numeric_id(id)?)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(Error::Missing)?;
    let model = model_id(&device.vendor, &device.model);
    Ok(sqlx::query_as(
        "WITH scopes(level, id, precedence) AS (
            VALUES ('global', 'all', 1), ('vendor', ?, 2), ('model', ?, 3),
                   ('site', ?, 4), ('ap_group', ?, 5), ('ap', ?, 6), ('cpe', ?, 7)
        )
        SELECT a.* FROM scopes s JOIN standard_assignments a
        ON a.scope_level = s.level AND a.scope_id = s.id ORDER BY s.precedence",
    )
    .bind(device.vendor)
    .bind(model)
    .bind(device.site_id.to_string())
    .bind(device.group_id.map(|id| id.to_string()))
    .bind(device.parent_device_id.unwrap_or(device.id).to_string())
    .bind(device.parent_device_id.map(|_| device.id.to_string()))
    .fetch_all(conn)
    .await?)
}
