use super::{Admin, Error, MAX_IMAGE, Release, ScheduledSync, Store, reserved_families, transport};
use crate::firmware::policy;
use crate::outbound_http::public;
use reqwest::{Client, Url};
use serde::Deserialize;
use std::{collections::HashSet, env, net::IpAddr, time::Duration};

struct Mirror {
    base: Url,
    client: Client,
}

fn base_url(raw: &str) -> Result<Url, Error> {
    if !raw.starts_with("https://") && !raw.starts_with("http://")
        || raw.contains(['@', '?', '#', '\\', '%'])
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        || raw.split('/').any(|part| matches!(part, "." | ".."))
        || raw
            .split_once("://")
            .is_none_or(|(_, rest)| rest.starts_with('/'))
    {
        return Err(Error::Vendor);
    }
    let base = Url::parse(&format!("{}/", raw.trim_end_matches('/'))).map_err(|_| Error::Vendor)?;
    if base.host_str().is_none() || base.port() == Some(0) {
        return Err(Error::Vendor);
    }
    Ok(base)
}

fn permitted(ip: IpAddr, https: bool) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.is_private()) || (https && public(ip))
}

impl Mirror {
    async fn connect(raw: &str) -> Result<Self, Error> {
        let base = base_url(raw)?;
        let host = base.host_str().ok_or(Error::Vendor)?;
        let port = base.port_or_known_default().ok_or(Error::Vendor)?;
        let https = base.scheme() == "https";
        let address = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|_| Error::Vendor)?
        .find(|addr| permitted(addr.ip(), https))
        .ok_or(Error::Vendor)?;
        let client = transport::pinned_client(host, address, https).await?;
        Ok(Self { base, client })
    }

    async fn get(&self, name: &str, limit: usize) -> Result<reqwest::Response, Error> {
        if !policy::filename(name) {
            return Err(Error::Vendor);
        }
        let url = self.base.join(name).map_err(|_| Error::Vendor)?;
        if url.origin() != self.base.origin() || !url.path().starts_with(self.base.path()) {
            return Err(Error::Vendor);
        }
        transport::request(&self.client, url, limit).await
    }

    async fn fetch(
        &self,
        store: &Store,
        admin: Option<&Admin>,
        scheduled: Option<&ScheduledSync<'_>>,
    ) -> Result<usize, Error> {
        let response = self.get("manifest.json", transport::MAX_PAGE).await?;
        let releases = parse(&transport::read_page(response).await?)?;
        let mut count = 0;
        for release in releases {
            let name = &release.url;
            let (new, cached) = release.cache_status(store, name, scheduled).await?;
            if !cached {
                let response = self.get(name, MAX_IMAGE).await?;
                release
                    .install(store, admin, name, response, scheduled)
                    .await?;
                count += usize::from(new);
            }
        }
        Ok(count)
    }
}

pub(super) async fn sync(
    store: &Store,
    admin: Option<&Admin>,
    scheduled: Option<&ScheduledSync<'_>>,
) -> Result<usize, Error> {
    match env::var("MANAGER_FIRMWARE_MIRROR_URL") {
        Ok(raw) => {
            Mirror::connect(&raw)
                .await?
                .fetch(store, admin, scheduled)
                .await
        }
        Err(env::VarError::NotPresent) => Ok(0),
        Err(env::VarError::NotUnicode(_)) => Err(Error::Vendor),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    releases: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    vendor: String,
    family: String,
    version: String,
    filename: String,
    sha256: String,
    #[serde(default = "stable")]
    channel: String,
}

fn stable() -> String {
    "stable".into()
}

fn parse(body: &str) -> Result<Vec<Release>, Error> {
    let manifest: Manifest = serde_json::from_str(body).map_err(|_| Error::Vendor)?;
    let mut versions = HashSet::new();
    let mut checksums = HashSet::new();
    let mut filenames = HashSet::new();
    let mut releases = Vec::new();
    if manifest.releases.len() > 500 {
        return Err(Error::Vendor);
    }
    for row in &manifest.releases {
        let reserved =
            reserved_families().any(|f| f.vendor == row.vendor && f.family == row.family);
        let channel = match row.channel.as_str() {
            "stable" | "beta" | "rc" if reserved && row.vendor == "cambium" => {
                use crate::firmware::protocol::version::Channel;
                match policy::version(&row.vendor, &row.version) {
                    Some((_, Channel::Beta(_) | Channel::Rc(_), _)) => "beta",
                    _ => return Err(Error::Vendor),
                }
            }
            _ if reserved => return Err(Error::Vendor),
            "stable" => "stable",
            "beta" => "beta",
            _ => return Err(Error::Vendor),
        };
        let checksum = row.sha256.to_ascii_lowercase();
        // Built-in catalogs feed automatic target selection. Keep their identities reserved.
        if ![&row.vendor, &row.family, &row.version, &row.filename]
            .iter()
            .all(|v| policy::filename(v))
            || !policy::digest(&checksum)
            || !versions.insert((&row.vendor, &row.family, &row.version))
            || !filenames.insert(&row.filename)
            || !checksums.insert(checksum.clone())
        {
            return Err(Error::Vendor);
        }
        releases.push(Release {
            vendor: row.vendor.clone(),
            family: row.family.clone(),
            version: row.version.clone(),
            url: row.filename.clone(),
            channel,
            checksum,
            auto_download: true,
        });
    }
    Ok(releases)
}

#[cfg(test)]
mod tests;
