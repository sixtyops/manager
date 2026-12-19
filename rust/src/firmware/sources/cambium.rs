use super::{Error, FirmwareSource, binary_name};
use crate::firmware::catalog_types::{Release, SourceFamily};
use serde_json::Value;
use std::{collections::BTreeMap, sync::LazyLock};

pub(super) struct Cambium;
pub(super) const IMAGES: &str = "https://device-image.cloud.cambiumnetworks.com/ePMP/";

struct Product {
    pointer: &'static str,
    family: &'static str,
    label: &'static str,
    stem: &'static str,
}

const fn product(
    pointer: &'static str,
    family: &'static str,
    label: &'static str,
    stem: &'static str,
) -> Product {
    Product {
        pointer,
        family,
        label,
        stem,
    }
}

const PRODUCTS: [Product; 10] = [
    product("/AC/MAIN", "epmp-ac", "Cambium ePMP AC", "ePMP-AC"),
    product("/AX/MAIN", "epmp-ax", "Cambium ePMP AX", "ePMP-AX"),
    product(
        "/AC/F300-13L",
        "epmp-ac-f300-13l",
        "Cambium Force 300-13L / 300-25L",
        "ePMP-AC-F300-13L_F300-25L",
    ),
    product(
        "/N/GPS",
        "epmp-n-gps",
        "Cambium ePMP N GPS Synced",
        "ePMP-GPS_Synced",
    ),
    product(
        "/N/NON_GPS",
        "epmp-n-non-gps",
        "Cambium ePMP N Non-GPS",
        "ePMP-NonGPS_Synced",
    ),
    product(
        "/N/YUNLINK",
        "epmp-n-yunlink",
        "Cambium Force 130",
        "ePMP-Force130",
    ),
    product(
        "/N/UBNTXM",
        "epmp-n-ubntxm",
        "Cambium Elevate UBNT XM",
        "UBNTXM",
    ),
    product(
        "/N/UBNTXW",
        "epmp-n-ubntxw",
        "Cambium Elevate UBNT XW",
        "UBNTXW",
    ),
    product(
        "/N/MIKROTIK",
        "epmp-n-mikrotik",
        "Cambium Elevate MikroTik",
        "MIKROTIK-sxtlite5",
    ),
    product(
        "/N/INTELBRAS",
        "epmp-n-intelbras",
        "Cambium Elevate Intelbras",
        "INTELBRAS",
    ),
];

static FAMILIES: LazyLock<[SourceFamily; 10]> = LazyLock::new(|| {
    PRODUCTS.map(|p| {
        SourceFamily::new(
            "cambium",
            p.family,
            p.label,
            &[],
            "device-software.manifest",
        )
    })
});

impl FirmwareSource for Cambium {
    fn families(&self) -> &'static [SourceFamily] {
        FAMILIES.as_slice()
    }
    fn pages(&self) -> &'static str {
        IMAGES
    }
    fn binaries(&self) -> &'static str {
        IMAGES
    }

    fn parse(&self, _family: &'static SourceFamily, body: &str) -> Result<Vec<Release>, Error> {
        let manifest: Value = serde_json::from_str(body).map_err(|_| Error::Vendor)?;
        let mut releases = Vec::new();
        for (product, family) in PRODUCTS.iter().zip(self.families()) {
            releases.extend(product.history(family, &manifest)?);
        }
        Ok(releases)
    }
}

impl Product {
    fn history(&self, family: &SourceFamily, manifest: &Value) -> Result<Vec<Release>, Error> {
        let latest = manifest["latest_fw"]
            .pointer(self.pointer)
            .ok_or(Error::Vendor)?;
        let history = manifest["all_fw"].as_object().ok_or(Error::Vendor)?;
        let mut rows = BTreeMap::new();
        for (version, group) in history {
            if let Some(row) = group.pointer(self.pointer) {
                if row["name"] != version.as_str() {
                    return Err(Error::Vendor);
                }
                let (key, release) = self.release(family, row)?;
                if rows.insert(key, release).is_some() {
                    return Err(Error::Vendor);
                }
            }
        }
        let (key, mut release) = self.release(family, latest)?;
        if rows
            .last_key_value()
            .is_some_and(|(highest, _)| *highest > key)
            || rows
                .get(&key)
                .is_some_and(|r| r.url != release.url || r.version != release.version)
        {
            return Err(Error::Vendor);
        }
        release.auto_download = true;
        rows.insert(key, release);
        Ok(rows.into_values().rev().collect())
    }

    fn release(&self, family: &SourceFamily, row: &Value) -> Result<([u32; 5], Release), Error> {
        let version = row["name"].as_str().ok_or(Error::Vendor)?;
        let key = family.version_key(version).ok_or(Error::Vendor)?;
        let path = row["imagePath"]
            .as_str()
            .and_then(|p| p.strip_prefix("ePMP/"))
            .ok_or(Error::Vendor)?;
        let url = format!("{IMAGES}{path}");
        let file = binary_name(&Cambium, &url)?;
        let (dir, name) = path.split_once('/').ok_or(Error::Vendor)?;
        let suffix = if matches!(self.family, "epmp-ac" | "epmp-ax") {
            ".img"
        } else {
            ".tar.gz"
        };
        let (stem, image) = file
            .strip_suffix(suffix)
            .and_then(|f| f.split_once("-v"))
            .ok_or(Error::Vendor)?;
        let image = match (self.pointer, image) {
            ("/N/YUNLINK", "4.3.2-" | "4.3.2.1-") => image.trim_end_matches('-'),
            _ => image,
        };
        if name != file
            || (stem != self.stem
                && !(self.pointer == "/AC/F300-13L" && stem == "ePMP-AC-F300-13L"))
            || ![version, dir, image].iter().all(|v| {
                v.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                    && family.version_key(v) == Some(key)
            })
        {
            return Err(Error::Vendor);
        }
        Ok((
            key,
            Release {
                vendor: family.vendor.into(),
                family: family.family.into(),
                version: version.into(),
                channel: "stable",
                url,
                checksum: String::new(),
                auto_download: false,
            },
        ))
    }
}
