use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub(crate) enum Transport {
    #[default]
    Tls,
    Ssh,
}

impl Transport {
    pub(crate) const fn port(self) -> u16 {
        match self {
            Self::Tls => crate::read_contract::tls::HTTPS_PORT,
            Self::Ssh => 22,
        }
    }
}
