use super::{
    Admin, Error, Store, policy,
    sources::{self, SourceFamily},
};
use axum::{Extension, Json, extract::State};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqliteConnection;

#[derive(sqlx::FromRow, Serialize)]
pub(super) struct Image {
    pub version: String,
    pub sha256: String,
    channel: String,
    downloaded: bool,
    #[serde(skip)]
    pub filename: String,
    #[serde(skip)]
    pub size: i64,
}

#[derive(Serialize)]
pub(super) struct Catalog {
    #[serde(flatten)]
    pub family: &'static SourceFamily,
    releases: Vec<Image>,
    #[serde(skip)]
    pin: Option<String>,
    #[serde(skip)]
    pub downgrade: bool,
}

impl Catalog {
    pub fn target(&self) -> Option<&Image> {
        match &self.pin {
            None => self.latest(),
            Some(sha) => self
                .releases
                .iter()
                .find(|r| r.downloaded && &r.sha256 == sha),
        }
    }
    fn latest(&self) -> Option<&Image> {
        self.releases
            .iter()
            .find(|r| r.downloaded && r.channel == "stable")
    }
    fn view(&self) -> Value {
        let mut value = json!(self);
        value["latest_stable"] = json!(self.latest());
        value["target"] = json!(self.target().map(|image| json!({
            "version":image.version,
            "sha256":image.sha256,
            "pinned":self.pin.is_some()
        })));
        value
    }
}

fn key(family: &SourceFamily) -> String {
    format!("firmware.target.{}.{}", family.vendor, family.family)
}

pub(super) async fn catalog(
    conn: &mut SqliteConnection,
    family: &'static SourceFamily,
) -> Result<Catalog, Error> {
    let mut releases = sqlx::query_as::<_, Image>(
        "SELECT version,coalesce(sha256,'') AS sha256,channel,
            size IS NOT NULL AS downloaded,coalesce(filename,'') AS filename,coalesce(size,0) AS size
         FROM firmware_releases LEFT JOIN firmware_artifacts USING(sha256)
         WHERE vendor=? AND family=?",
    )
    .bind(family.vendor)
    .bind(family.family)
    .fetch_all(&mut *conn)
    .await?;
    releases.sort_by_key(|image| std::cmp::Reverse(policy::components(&image.version)));
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key=?")
        .bind(key(family))
        .fetch_optional(conn)
        .await?;
    let (pin, downgrade) = match value {
        Some(raw) => {
            let (sha, allow) =
                serde_json::from_str::<(String, bool)>(&raw).map_err(|_| Error::Incompatible)?;
            (Some(sha), allow)
        }
        None => (None, false),
    };
    Ok(Catalog {
        family,
        releases,
        pin,
        downgrade,
    })
}

pub(super) async fn releases(
    State(store): State<Store>,
    Extension(_): Extension<Admin>,
) -> Result<Json<Value>, Error> {
    let mut tx = store.database.begin().await?;
    let mut families = Vec::new();
    for family in sources::families() {
        families.push(catalog(&mut tx, family).await?.view());
    }
    let checked: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(value AS INTEGER) FROM settings WHERE key='firmware.last_checked_at'",
    )
    .fetch_optional(&mut *tx)
    .await?;
    Ok(Json(json!({"families":families,"last_checked_at":checked})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
    vendor: String,
    family: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    version: Option<String>,
    #[serde(default)]
    allow_downgrade: bool,
}

pub(super) async fn pin(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(input): Json<Pin>,
) -> Result<Json<Value>, Error> {
    let family = sources::families()
        .find(|f| f.vendor == input.vendor && f.family == input.family)
        .ok_or(Error::Missing)?;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    let current = catalog(&mut tx, family).await?;
    if let Some(version) = input.version {
        let image = current
            .releases
            .iter()
            .find(|r| r.downloaded && r.version == version)
            .ok_or(Error::Missing)?;
        let running: Vec<(String, String)> = sqlx::query_as(
            "SELECT model,firmware_version FROM devices
             WHERE vendor=? COLLATE NOCASE AND firmware_version IS NOT NULL",
        )
        .bind(family.vendor)
        .fetch_all(&mut *tx)
        .await?;
        let older = |other: &str| policy::components(&version) < policy::components(other);
        let downgrade = current.latest().is_some_and(|r| older(&r.version))
            || current.target().is_some_and(|r| older(&r.version))
            || running
                .iter()
                .any(|(model, v)| family.models.contains(&model.as_str()) && older(v));
        if downgrade && !input.allow_downgrade {
            return Err(Error::Downgrade);
        }
        sqlx::query(
            "INSERT INTO settings VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        )
        .bind(key(family))
        .bind(json!([image.sha256, downgrade]).to_string())
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query("DELETE FROM settings WHERE key=?")
            .bind(key(family))
            .execute(&mut *tx)
            .await?;
    }
    let updated = catalog(&mut tx, family).await?;
    sqlx::query(
        "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
         VALUES(?,?,'firmware.target',?,?)",
    )
    .bind(admin.username())
    .bind(admin.request_id())
    .bind(key(family))
    .bind(json!({"pin":updated.pin,"allow_downgrade":updated.downgrade}).to_string())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(updated.view()))
}
