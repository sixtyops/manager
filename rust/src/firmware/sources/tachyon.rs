use regex::Regex;

use super::{Error, FirmwareSource};
use crate::firmware::{
    catalog_types::{Release, SourceFamily},
    policy,
};

pub(super) struct Tachyon;

const FAMILIES: &[SourceFamily] = &[
    SourceFamily {
        vendor: "tachyon",
        family: "tna-30x",
        label: "Tachyon TNA-30x",
        models: crate::devices::registry::TNA_30X,
        article: "67000710575-tna-300-series-firmware-releases",
    },
    SourceFamily {
        vendor: "tachyon",
        family: "tna-303l",
        label: "Tachyon TNA-303L",
        models: crate::devices::registry::TNA_303L,
        article: "67000745898-tna-303l-firmware-releases",
    },
    SourceFamily {
        vendor: "tachyon",
        family: "tns-100",
        label: "Tachyon TNS-100",
        models: &[crate::devices::registry::TNS_100],
        article: "67000719270-tns-100-firmware-releases",
    },
    SourceFamily {
        vendor: "tachyon",
        family: "tna-305",
        label: "Tachyon TNA-305",
        models: crate::devices::registry::TNA_305,
        article: "67000753063-tna-305-firmware-releases",
    },
];

impl FirmwareSource for Tachyon {
    fn families(&self) -> &'static [SourceFamily] {
        FAMILIES
    }
    fn pages(&self) -> &'static str {
        "https://tachyon-networks.freshdesk.com/support/solutions/articles/"
    }
    fn binaries(&self) -> &'static str {
        "https://tachyon-networks.com/fw/"
    }

    fn parse(&self, family: &'static SourceFamily, html: &str) -> Result<Vec<Release>, Error> {
        let tags = pattern(r"<[^>]*>")?;
        let link = pattern(r#"(?i)\shref\s*=\s*["']([^"']+\.bin)["']"#)?;
        let hash = pattern(r"(?i)\b([a-f0-9]{64}|[a-f0-9]{32})\b")?;
        let version = pattern(r"([0-9]+\.[0-9]+\.[0-9]+)\b")?;
        let rows = pattern(r"(?is)<tr\b[^>]*>(.*?)</tr>")?;
        let mut releases = Vec::new();
        let mut parse = |row: &str, channel: &'static str| -> Result<(), Error> {
            let text = tags
                .replace_all(row, " ")
                .replace("&nbsp;", " ")
                .to_ascii_lowercase();
            let mut links = link.captures_iter(row);
            let url = links.next().ok_or(Error::Vendor)?[1].to_owned();
            let mut hashes = hash.find_iter(&text);
            let checksum = hashes.next().ok_or(Error::Vendor)?.as_str().to_owned();
            if links.next().is_some()
                || hashes.next().is_some()
                || (channel == "stable"
                    && (text.contains("beta") || url.to_ascii_lowercase().contains("beta")))
            {
                return Err(Error::Vendor);
            }
            let filename = super::binary_name(self, &url)?;
            let prefix = if family.family == "tns-100" {
                if !filename.contains("-tns-100-") {
                    return Err(Error::Vendor);
                }
                "tns-".to_owned()
            } else {
                format!("{}-", family.family)
            };
            let image = filename
                .strip_prefix(&prefix)
                .and_then(|s| s.strip_suffix(".bin"))
                .ok_or(Error::Vendor)?;
            let (base, rest) = image
                .strip_prefix('v')
                .unwrap_or(image)
                .split_once("-r")
                .ok_or(Error::Vendor)?;
            let build = rest
                .split('-')
                .next()
                .ok_or(Error::Vendor)?
                .parse::<u32>()
                .map_err(|_| Error::Vendor)?;
            let full = format!("{base}.{build}");
            if version.captures(&text).is_none_or(|v| &v[1] != base)
                || policy::components(&full).is_none()
                || releases.iter().any(|r: &Release| {
                    r.version == full || r.channel == channel || r.checksum == checksum
                })
            {
                return Err(Error::Vendor);
            }
            releases.push(Release {
                vendor: family.vendor.into(),
                family: family.family.into(),
                channel,
                version: full,
                checksum,
                auto_download: true,
                url,
            });
            Ok(())
        };
        if family.family == "tns-100" && !html.to_ascii_lowercase().contains("latest stable") {
            // The switch page lists newest first. Stop before the next download.
            let mut links = link.find_iter(html);
            let first = links.next().ok_or(Error::Vendor)?;
            let end = links.next().map_or(html.len(), |m| m.start());
            let start = html[..first.start()].rfind("<a").ok_or(Error::Vendor)?;
            let note = &html[start..end];
            parse(
                note,
                if note.to_ascii_lowercase().contains("beta") {
                    "beta"
                } else {
                    "stable"
                },
            )?;
        } else {
            for row in rows.captures_iter(html) {
                let text = tags
                    .replace_all(&row[1], " ")
                    .replace("&nbsp;", " ")
                    .to_ascii_lowercase()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if text.starts_with("latest stable ") {
                    parse(&row[1], "stable")?;
                } else if text.starts_with("latest beta ") && !text.contains("n/a") {
                    parse(&row[1], "beta")?;
                }
            }
        }
        if releases.is_empty() {
            return Err(Error::Vendor);
        }
        Ok(releases)
    }
}

fn pattern(value: &str) -> Result<Regex, Error> {
    Regex::new(value).map_err(|_| Error::Vendor)
}
