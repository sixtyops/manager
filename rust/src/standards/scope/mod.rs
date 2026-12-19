use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use super::{Assignment, Error};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scope {
    pub(crate) level: String,
    pub(crate) id: String,
}

impl Scope {
    pub(crate) fn validate(&self) -> Result<(), Error> {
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
pub(crate) struct Device {
    pub(crate) id: i64,
    pub(crate) vendor: String,
    pub(crate) model: String,
    site_id: i64,
    pub(crate) parent_device_id: Option<i64>,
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

    device_assignments(conn, numeric_id(id)?).await
}

pub(crate) async fn device_assignments(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<Vec<Assignment>, Error> {
    let device: Device = sqlx::query_as(
        "SELECT d.id, d.vendor, d.model, d.site_id, d.parent_device_id, m.group_id
         FROM devices d LEFT JOIN ap_group_memberships m
         ON m.ap_id = coalesce(d.parent_device_id, d.id) WHERE d.id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(Error::Missing)?;
    assignments(conn, &device).await
}

impl Device {
    pub(crate) fn scopes(&self) -> [Option<String>; 7] {
        [
            Some("all".into()),
            Some(self.vendor.clone()),
            model_id(&self.vendor, &self.model),
            Some(self.site_id.to_string()),
            self.group_id.map(|id| id.to_string()),
            Some(self.parent_device_id.unwrap_or(self.id).to_string()),
            self.parent_device_id.map(|_| self.id.to_string()),
        ]
    }

    pub(crate) fn matches(&self, scope: &Scope) -> bool {
        self.scopes()[precedence(&scope.level)].as_ref() == Some(&scope.id)
    }
}

pub(crate) fn precedence(level: &str) -> usize {
    ["global", "vendor", "model", "site", "ap_group", "ap", "cpe"]
        .iter()
        .position(|name| *name == level)
        .unwrap_or(0)
}

pub(crate) async fn assignments(
    conn: &mut SqliteConnection,
    device: &Device,
) -> Result<Vec<Assignment>, Error> {
    let [_, vendor, model, site, group, ap, cpe] = device.scopes();
    Ok(sqlx::query_as(
        "WITH scopes(level, id, precedence) AS (
            VALUES ('global', 'all', 1), ('vendor', ?, 2), ('model', ?, 3),
                   ('site', ?, 4), ('ap_group', ?, 5), ('ap', ?, 6), ('cpe', ?, 7)
        )
        SELECT a.* FROM scopes s JOIN standard_assignments a
        ON a.scope_level = s.level AND a.scope_id = s.id ORDER BY s.precedence",
    )
    .bind(vendor)
    .bind(model)
    .bind(site)
    .bind(group)
    .bind(ap)
    .bind(cpe)
    .fetch_all(conn)
    .await?)
}
