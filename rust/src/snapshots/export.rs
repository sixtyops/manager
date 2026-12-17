//! Readable, deterministic config backup exports for single devices and the full fleet.

use jiff::{Timestamp, tz::TimeZone};
use serde_json::Value;

use crate::recovery::StoreError;

use super::{Row, SecretStore, SnapshotError};

const LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
const END_OF_CENTRAL_DIR_SIG: u32 = 0x0605_4b50;
const ZIP_VERSION_NEEDED: u16 = 20;
const ZIP_UTF8_FLAG: u16 = 0x0800;
const ZIP_METHOD_STORE: u16 = 0;

/// A scrubbed, pretty-printed device configuration ready for download or archiving.
pub(super) struct ExportedConfig {
    site_name: String,
    hostname: Option<String>,
    ip: String,
    captured_at: i64,
    body: Vec<u8>,
}

impl ExportedConfig {
    /// Deterministic filename for a single-device download (`<site>--<device>.json`).
    pub(super) fn single_filename(&self) -> String {
        let site = slug(&self.site_name);
        let device = device_slug(self.hostname.as_deref(), &self.ip);
        format!("{site}--{device}.json")
    }

    /// Deterministic archive path for a fleet ZIP (`<site>/<device>.json`).
    pub(super) fn archive_path(&self) -> String {
        let site = slug(&self.site_name);
        let device = device_slug(self.hostname.as_deref(), &self.ip);
        format!("{site}/{device}.json")
    }

    pub(super) fn into_body(self) -> Vec<u8> {
        self.body
    }
}

#[derive(sqlx::FromRow)]
struct ExportRow {
    id: i64,
    device_id: i64,
    captured_at: i64,
    schema_version: i64,
    config_hash: String,
    generation: i64,
    ciphertext: String,
    site_name: String,
    hostname: Option<String>,
    ip: String,
}

impl ExportRow {
    fn into_snapshot_row(self) -> (Row, String, Option<String>, String) {
        let row = Row {
            id: self.id,
            device_id: self.device_id,
            captured_at: self.captured_at,
            schema_version: self.schema_version,
            config_hash: self.config_hash,
            generation: self.generation,
            ciphertext: self.ciphertext,
        };
        (row, self.site_name, self.hostname, self.ip)
    }
}

impl SecretStore {
    /// Export the latest (or specified) scrubbed config for one device as pretty-printed JSON.
    pub(super) async fn export_device_config(
        &self,
        ip: &str,
        snapshot_id: Option<i64>,
    ) -> Result<Option<ExportedConfig>, SnapshotError> {
        let slot = self.slot_readers.read().await;
        let mut tx = self.database.begin().await?;
        let row: Option<ExportRow> = sqlx::query_as(
            "SELECT s.id, s.device_id, s.captured_at, s.schema_version, s.config_hash,
                    s.generation, s.ciphertext, st.name AS site_name, d.hostname, d.ip
             FROM config_snapshots AS s
             JOIN devices AS d ON d.id = s.device_id
             JOIN sites AS st ON st.id = d.site_id
             WHERE d.ip = ? AND (? IS NULL OR s.id = ?)
             ORDER BY s.id DESC
             LIMIT 1",
        )
        .bind(ip)
        .bind(snapshot_id)
        .bind(snapshot_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let (generation, keys) = self.verified_keyring(&mut tx).await?;
        tx.commit().await?;
        drop(slot);

        let (snapshot_row, site_name, hostname, device_ip) = row.into_snapshot_row();
        let captured_at = snapshot_row.captured_at;
        let payload = snapshot_row.decrypt(generation, &keys)?;
        let body = render_pretty_json(&payload.config)?;
        Ok(Some(ExportedConfig {
            site_name,
            hostname,
            ip: device_ip,
            captured_at,
            body,
        }))
    }

    /// Export the latest scrubbed config for every managed device that has a backup.
    pub(super) async fn export_fleet_configs(&self) -> Result<Vec<ExportedConfig>, SnapshotError> {
        let slot = self.slot_readers.read().await;
        let mut tx = self.database.begin().await?;
        let rows: Vec<ExportRow> = sqlx::query_as(
            "SELECT s.id, s.device_id, s.captured_at, s.schema_version, s.config_hash,
                    s.generation, s.ciphertext, st.name AS site_name, d.hostname, d.ip
             FROM config_snapshots AS s
             JOIN (
                 SELECT device_id, MAX(id) AS latest_id
                 FROM config_snapshots
                 GROUP BY device_id
             ) AS latest ON latest.latest_id = s.id
             JOIN devices AS d ON d.id = s.device_id
             JOIN sites AS st ON st.id = d.site_id
             ORDER BY st.name ASC, d.ip ASC",
        )
        .fetch_all(&mut *tx)
        .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let (generation, keys) = self.verified_keyring(&mut tx).await?;
        tx.commit().await?;
        drop(slot);

        let mut exported = Vec::with_capacity(rows.len());
        for row in rows {
            let (snapshot_row, site_name, hostname, device_ip) = row.into_snapshot_row();
            let captured_at = snapshot_row.captured_at;
            let payload = snapshot_row.decrypt(generation, &keys)?;
            let body = render_pretty_json(&payload.config)?;
            exported.push(ExportedConfig {
                site_name,
                hostname,
                ip: device_ip,
                captured_at,
                body,
            });
        }
        exported.sort_by_key(ExportedConfig::archive_path);
        Ok(exported)
    }
}

/// Render a scrubbed config as deterministic, 2-space indented JSON with a trailing newline.
///
/// `serde_json::Map` uses `BTreeMap` by default, so object keys are always sorted
/// lexicographically and unchanged configs produce byte-for-byte identical files across days.
pub(super) fn render_pretty_json(config: &Value) -> Result<Vec<u8>, SnapshotError> {
    let mut bytes = serde_json::to_vec_pretty(config).map_err(|_| StoreError::Authentication)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Convert an arbitrary site or device label into a safe lowercase ASCII filename slug.
pub(crate) fn slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "unnamed".to_owned()
    } else {
        out
    }
}

/// Combine optional hostname and IP into a readable, unique device slug.
pub(crate) fn device_slug(hostname: Option<&str>, ip: &str) -> String {
    let ip_part = slug(ip);
    let Some(host) = hostname.map(str::trim).filter(|h| !h.is_empty()) else {
        return ip_part;
    };
    let host_part = slug(host);
    if host_part == "unnamed" || host_part == ip_part {
        ip_part
    } else {
        format!("{host_part}-{ip_part}")
    }
}

/// Build a deterministic, uncompressed (STORE) PKZIP archive of exported device configs.
pub(super) fn build_zip(entries: &[ExportedConfig]) -> Result<Vec<u8>, SnapshotError> {
    struct CentralRecord {
        name: Vec<u8>,
        crc: u32,
        size: u32,
        dos_time: u16,
        dos_date: u16,
        local_offset: u32,
    }

    let entry_count = u16::try_from(entries.len()).map_err(|_| StoreError::Authentication)?;
    let mut archive = Vec::new();
    let mut records = Vec::with_capacity(entries.len());

    for entry in entries {
        let name = entry.archive_path().into_bytes();
        let name_len = u16::try_from(name.len()).map_err(|_| StoreError::Authentication)?;
        let size = u32::try_from(entry.body.len()).map_err(|_| StoreError::Authentication)?;
        let local_offset = u32::try_from(archive.len()).map_err(|_| StoreError::Authentication)?;
        let crc = crc32_ieee(&entry.body);
        let (dos_time, dos_date) = dos_datetime(entry.captured_at);

        // Local file header (30 bytes + filename + uncompressed payload).
        archive.extend_from_slice(&LOCAL_FILE_HEADER_SIG.to_le_bytes());
        archive.extend_from_slice(&ZIP_VERSION_NEEDED.to_le_bytes());
        archive.extend_from_slice(&ZIP_UTF8_FLAG.to_le_bytes());
        archive.extend_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
        archive.extend_from_slice(&dos_time.to_le_bytes());
        archive.extend_from_slice(&dos_date.to_le_bytes());
        archive.extend_from_slice(&crc.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&name_len.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // extra field length
        archive.extend_from_slice(&name);
        archive.extend_from_slice(&entry.body);

        records.push(CentralRecord {
            name,
            crc,
            size,
            dos_time,
            dos_date,
            local_offset,
        });
    }

    let central_dir_offset =
        u32::try_from(archive.len()).map_err(|_| StoreError::Authentication)?;

    for record in &records {
        let name_len = u16::try_from(record.name.len()).map_err(|_| StoreError::Authentication)?;
        // Central directory file header (46 bytes + filename).
        archive.extend_from_slice(&CENTRAL_DIR_HEADER_SIG.to_le_bytes());
        archive.extend_from_slice(&ZIP_VERSION_NEEDED.to_le_bytes()); // version made by
        archive.extend_from_slice(&ZIP_VERSION_NEEDED.to_le_bytes()); // version needed
        archive.extend_from_slice(&ZIP_UTF8_FLAG.to_le_bytes());
        archive.extend_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
        archive.extend_from_slice(&record.dos_time.to_le_bytes());
        archive.extend_from_slice(&record.dos_date.to_le_bytes());
        archive.extend_from_slice(&record.crc.to_le_bytes());
        archive.extend_from_slice(&record.size.to_le_bytes());
        archive.extend_from_slice(&record.size.to_le_bytes());
        archive.extend_from_slice(&name_len.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // extra length
        archive.extend_from_slice(&0u16.to_le_bytes()); // comment length
        archive.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        archive.extend_from_slice(&0u16.to_le_bytes()); // internal file attributes
        archive.extend_from_slice(&0u32.to_le_bytes()); // external file attributes
        archive.extend_from_slice(&record.local_offset.to_le_bytes());
        archive.extend_from_slice(&record.name);
    }

    let central_dir_end = u32::try_from(archive.len()).map_err(|_| StoreError::Authentication)?;
    let central_dir_size = central_dir_end
        .checked_sub(central_dir_offset)
        .ok_or(StoreError::Authentication)?;

    // End of central directory record (22 bytes).
    archive.extend_from_slice(&END_OF_CENTRAL_DIR_SIG.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // disk number
    archive.extend_from_slice(&0u16.to_le_bytes()); // central dir start disk
    archive.extend_from_slice(&entry_count.to_le_bytes());
    archive.extend_from_slice(&entry_count.to_le_bytes());
    archive.extend_from_slice(&central_dir_size.to_le_bytes());
    archive.extend_from_slice(&central_dir_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // archive comment length

    Ok(archive)
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn dos_datetime(utc_ms: i64) -> (u16, u16) {
    const DEFAULT_DATE: u16 = (1 << 5) | 1; // 1980-01-01
    let Ok(ts) = Timestamp::from_millisecond(utc_ms) else {
        return (0, DEFAULT_DATE);
    };
    let dt = TimeZone::UTC.to_datetime(ts);
    let year = dt.year();
    if !(1980..=2107).contains(&year) {
        return (0, DEFAULT_DATE);
    }
    let dos_year = u16::try_from(year - 1980).unwrap_or(0);
    let dos_month = u16::try_from(dt.month()).unwrap_or(1);
    let dos_day = u16::try_from(dt.day()).unwrap_or(1);
    let dos_hour = u16::try_from(dt.hour()).unwrap_or(0);
    let dos_minute = u16::try_from(dt.minute()).unwrap_or(0);
    let dos_second = u16::try_from(dt.second()).unwrap_or(0) / 2;

    let dos_date = (dos_year << 9) | (dos_month << 5) | dos_day;
    let dos_time = (dos_hour << 11) | (dos_minute << 5) | dos_second;
    (dos_time, dos_date)
}
