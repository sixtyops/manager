//! Shared firmware catalog data.

#[derive(serde::Serialize)]
pub(super) struct SourceFamily {
    pub(super) vendor: &'static str,
    pub(super) family: &'static str,
    pub(super) label: &'static str,
    pub(super) models: &'static [&'static str],
    #[serde(skip)]
    pub(super) article: &'static str,
}

/// Enumerate the supported families in feed order.
pub(super) fn target_families() -> impl Iterator<Item = &'static SourceFamily> {
    super::sources::target_families()
}

pub(super) struct Release {
    pub(super) vendor: String,
    pub(super) family: String,
    pub(super) version: String,
    pub(super) url: String,
    pub(super) channel: &'static str,
    pub(super) checksum: String,
    pub(super) auto_download: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Empty {}
