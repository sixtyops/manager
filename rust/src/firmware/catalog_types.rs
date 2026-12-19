//! Shared firmware catalog data.

#[derive(serde::Serialize, PartialEq, Eq)]
pub(super) struct SourceFamily {
    pub(super) vendor: &'static str,
    pub(super) family: &'static str,
    label: &'static str,
    models: &'static [&'static str],
    #[serde(skip)]
    article: &'static str,
}

impl SourceFamily {
    pub(super) const fn new(
        vendor: &'static str,
        family: &'static str,
        label: &'static str,
        models: &'static [&'static str],
        article: &'static str,
    ) -> Self {
        Self {
            vendor,
            family,
            label,
            models,
            article,
        }
    }

    pub(super) fn models(&self) -> &'static [&'static str] {
        self.models
    }

    pub(super) fn article(&self) -> &'static str {
        self.article
    }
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
