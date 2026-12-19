//! Validate fields before assessing target capabilities.

use std::{collections::BTreeSet, net::IpAddr};

use serde::{Deserialize, Serialize, de::value::StrDeserializer};
use serde_json::Value;
use thiserror::Error;

use super::super::SecretRef;

/// Fields shared by standards and supported templates.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Ntp,
    Syslog,
    Snmp,
    Channel,
    AdminRadius,
    SubscriberRadius,
    Accounts,
    Association,
    Timezone,
    Dns,
    ClientIsolation,
    HttpsOnly,
}

/// Most DNS servers a standard can require.
const MAX_DNS_SERVERS: usize = 4;

/// Schema failures contain only fixed field names and rule categories.
#[derive(Debug, Eq, Error, PartialEq)]
pub enum SchemaError {
    #[error("Submit a nonempty fields object.")]
    Fields,
    #[error("Submit a template with a fields object.")]
    Template,
    #[error("The draft contains an unknown field.")]
    UnknownField,
    #[error("Check the value for {0:?}.")]
    InvalidField(Field),
}

/// Schema-checked draft ready for target capability checks.
pub struct Draft {
    pub(super) fields: Vec<(Field, Checks)>,
}

pub(super) enum Checks {
    None,
    Secret(SecretRef),
    Accounts(Vec<Account>),
    Association(AssociationMode),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Account {
    pub(super) name: String,
    pub(super) kind: String,
    pub(super) secret: SecretRef,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Radius {
    server: String,
    secret: SecretRef,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum AssociationMode {
    Locked,
    RoamWithPriority,
    RoamWithPrioritizedFallback,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Association {
    mode: AssociationMode,
    access_points: Vec<String>,
}

impl Draft {
    /// Validate the fields object from a standard.
    ///
    /// # Errors
    /// Returns a value-free schema error for a malformed or unsupported shape.
    pub fn standard(payload: &Value) -> Result<Self, SchemaError> {
        let fields = payload
            .as_object()
            .filter(|fields| !fields.is_empty())
            .ok_or(SchemaError::Fields)?;
        let fields = fields
            .iter()
            .map(|(name, value)| {
                let field = Field::deserialize(StrDeserializer::<serde_json::Error>::new(name))
                    .map_err(|_| SchemaError::UnknownField)?;
                Ok((
                    field,
                    checks(field, value).ok_or(SchemaError::InvalidField(field))?,
                ))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { fields })
    }

    pub(crate) fn secret_references(&self) -> impl Iterator<Item = (&str, i64)> {
        self.fields
            .iter()
            .flat_map(|(_, checks)| {
                let (secret, accounts) = match checks {
                    Checks::Secret(secret) => (Some(secret), &[][..]),
                    Checks::Accounts(accounts) => (None, accounts.as_slice()),
                    _ => (None, &[][..]),
                };
                secret
                    .into_iter()
                    .chain(accounts.iter().map(|account| &account.secret))
            })
            .map(|secret| (secret.id.as_str(), secret.version))
    }

    /// Validate a rendered template containing one `fields` object.
    ///
    /// # Errors
    /// Returns a value-free schema error for an invalid template or field.
    pub fn template(payload: &Value) -> Result<Self, SchemaError> {
        let fields = payload
            .as_object()
            .filter(|object| object.len() == 1)
            .and_then(|object| object.get("fields"))
            .ok_or(SchemaError::Template)?;
        Self::standard(fields)
    }
}

fn checks(field: Field, value: &Value) -> Option<Checks> {
    match field {
        Field::Ntp | Field::Syslog => value
            .as_str()
            .filter(|value| host(value))
            .map(|_| Checks::None),
        Field::Timezone => value
            .as_str()
            .filter(|value| timezone(value))
            .map(|_| Checks::None),
        Field::Dns => dns_servers(value).then_some(Checks::None),
        Field::ClientIsolation | Field::HttpsOnly => value.is_boolean().then_some(Checks::None),
        Field::Channel => u16::deserialize(value)
            .ok()
            .filter(|channel| *channel > 0)
            .map(|_| Checks::None),
        Field::Snmp => {
            let object = value.as_object().filter(|object| object.len() == 1)?;
            let reference = SecretRef::deserialize(object.get("secret")?).ok()?;
            valid_reference(&reference).then_some(Checks::Secret(reference))
        }
        Field::AdminRadius | Field::SubscriberRadius => {
            let radius = Radius::deserialize(value).ok()?;
            (host(&radius.server) && valid_reference(&radius.secret))
                .then_some(Checks::Secret(radius.secret))
        }
        Field::Accounts => {
            let accounts = Vec::<Account>::deserialize(value).ok()?;
            let mut names = BTreeSet::new();
            (!accounts.is_empty()
                && accounts.iter().all(|account| {
                    token(&account.name)
                        && names.insert(&account.name)
                        && token(&account.kind)
                        && valid_reference(&account.secret)
                }))
            .then_some(Checks::Accounts(accounts))
        }
        Field::Association => {
            let association = Association::deserialize(value).ok()?;
            let count = association.access_points.len();
            let valid_count = match association.mode {
                AssociationMode::Locked => count == 1,
                AssociationMode::RoamWithPriority => count > 0,
                AssociationMode::RoamWithPrioritizedFallback => count > 1,
            };
            let mut names = BTreeSet::new();
            (valid_count
                && association
                    .access_points
                    .iter()
                    .all(|ap| token(ap) && names.insert(ap)))
            .then_some(Checks::Association(association.mode))
        }
    }
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && !value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

/// An IANA name (`America/Chicago`) or a POSIX TZ string (`CST6CDT,M3.2.0,M11.1.0`).
fn timezone(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/_+-,.:<>".contains(&byte))
}

/// One to four unique IP addresses.
fn dns_servers(value: &Value) -> bool {
    let Some(servers) = value.as_array() else {
        return false;
    };
    let mut seen = BTreeSet::new();
    (1..=MAX_DNS_SERVERS).contains(&servers.len())
        && servers.iter().all(|server| {
            server
                .as_str()
                .and_then(|server| server.parse::<IpAddr>().ok())
                .is_some_and(|address| seen.insert(address))
        })
}

fn valid_reference(reference: &SecretRef) -> bool {
    token(&reference.id) && reference.version > 0
}

fn host(value: &str) -> bool {
    value.parse::<IpAddr>().is_ok() || {
        let name = value.strip_suffix('.').unwrap_or(value);
        name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
    }
}
