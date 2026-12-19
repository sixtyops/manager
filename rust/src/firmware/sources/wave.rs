use super::{Error, FirmwareSource, binary_name, transport};
use crate::firmware::catalog_types::{Release, SourceFamily};
use serde_json::Value;
use std::{collections::HashSet, sync::LazyLock};

pub(super) struct Wave;

fn models(product: &str) -> Vec<&'static str> {
    crate::devices::registry::models_for_vendor("ubiquiti")
        .filter(|spec| spec.family == "wave")
        .filter_map(|spec| match spec.model {
            "Wave-AP" | "Wave-AP-Micro" if product == "MGMP" => Some(spec.model),
            "Wave-Nano" if product == "GMC" => Some(spec.model),
            _ => None,
        })
        .collect()
}

static AP: LazyLock<Vec<&str>> = LazyLock::new(|| models("MGMP"));
static NANO: LazyLock<Vec<&str>> = LazyLock::new(|| models("GMC"));
static FAMILIES: LazyLock<[SourceFamily; 2]> = LazyLock::new(|| {
    [
        SourceFamily {
            vendor: "ubiquiti",
            family: "wave",
            label: "Ubiquiti Wave AP",
            models: &AP,
            article: "MGMP",
        },
        SourceFamily {
            vendor: "ubiquiti",
            family: "wave-gmc",
            label: "Ubiquiti Wave Nano",
            models: &NANO,
            article: "GMC",
        },
    ]
});

impl FirmwareSource for Wave {
    fn families(&self) -> &'static [SourceFamily] {
        FAMILIES.as_slice()
    }

    fn pages(&self) -> &'static str {
        transport::WAVE_API
    }

    fn binaries(&self) -> &'static str {
        transport::WAVE_DOWNLOAD
    }

    fn parse(&self, family: &'static SourceFamily, body: &str) -> Result<Vec<Release>, Error> {
        let page: Value = serde_json::from_str(body).map_err(|_| Error::Vendor)?;
        let rows = page
            .pointer("/_embedded/firmware")
            .and_then(Value::as_array)
            .ok_or(Error::Vendor)?;
        let mut versions = HashSet::new();
        let mut checksums = HashSet::new();
        let mut releases = Vec::new();
        for row in rows {
            if row["product"] != family.article || row["platform"] != "wave" {
                continue;
            }
            let channel = match row["channel"].as_str() {
                Some("release") => "stable",
                Some("beta-public") => "beta",
                _ => continue,
            };
            let version = row["version"]
                .as_str()
                .and_then(|v| v.strip_prefix('v'))
                .ok_or(Error::Vendor)?;
            let key = version_key(version).ok_or(Error::Vendor)?;
            let checksum = checksum(row)?;
            if (channel == "stable" && key[3] != 2)
                || !versions.insert(key)
                || !checksums.insert(checksum.to_ascii_lowercase())
            {
                return Err(Error::Vendor);
            }
            let url = row
                .pointer("/_links/data/href")
                .and_then(Value::as_str)
                .ok_or(Error::Vendor)?;
            let name = binary_name(self, url)?;
            let id = name
                .strip_suffix(".bin")
                .and_then(|stem| stem.split_once("-wave-"))
                .and_then(|(_, tail)| tail.strip_prefix(&format!("{version}-")))
                .ok_or(Error::Vendor)?;
            if url != format!("{}{}/{name}", self.binaries(), family.article)
                || !matches!(id.len(), 32 | 36)
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
            {
                return Err(Error::Vendor);
            }
            releases.push((
                key,
                Release {
                    vendor: family.vendor.into(),
                    family: family.family.into(),
                    channel,
                    version: version.to_owned(),
                    url: url.to_owned(),
                    checksum: checksum.to_ascii_lowercase(),
                    auto_download: false,
                },
            ));
        }
        if releases.is_empty() {
            return Err(Error::Vendor);
        }
        // Keep the full catalog without downloading years of superseded images.
        releases.sort_unstable_by_key(|(key, _)| std::cmp::Reverse(*key));
        let mut latest = HashSet::new();
        Ok(releases
            .into_iter()
            .map(|(key, mut release)| {
                release.auto_download = latest.insert((key[0], release.channel));
                release
            })
            .collect())
    }
}

fn checksum(row: &Value) -> Result<&str, Error> {
    let (value, len) = match row.get("sha256_checksum").or_else(|| row.get("sha256")) {
        Some(sha) => (sha, 64),
        None => (&row["md5"], 32),
    };
    value
        .as_str()
        .filter(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(Error::Vendor)
}

fn number(s: &str) -> Option<u32> {
    let n = s.parse::<u32>().ok()?;
    (n.to_string() == s).then_some(n)
}

pub(super) fn version_key(version: &str) -> Option<[u32; 5]> {
    let (base, stage, revision) = if let Some((base, suffix)) = version.split_once('-') {
        let suffix = suffix.to_ascii_uppercase();
        let (stage, revision) = if let Some(rest) = suffix.strip_prefix("RC") {
            (1, rest)
        } else {
            (0, suffix.strip_prefix("BETA")?)
        };
        (
            base,
            stage,
            if revision.is_empty() {
                0
            } else {
                number(revision)?
            },
        )
    } else {
        (version, 2, 0)
    };
    let mut parts = base.split('.');
    let major = number(parts.next()?)?;
    let minor = number(parts.next()?)?;
    let patch = number(parts.next()?)?;
    (matches!(major, 3 | 4) && parts.next().is_none())
        .then_some([major, minor, patch, stage, revision])
}
