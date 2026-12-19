//! Read-only schema and capability policy for config drafts.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Some evidence variants have no constructor until verified profiles ship"
    )
)]

pub mod schema;

use serde::Serialize;
use zeroize::Zeroizing;

use self::schema::{Account, AssociationMode, Checks, Draft, Field};

/// Classes in order of increasing risk. Unknown holds the target.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum ChangeClass {
    Safe,
    #[serde(rename = "Brief CPE drop")]
    BriefCpeDrop,
    #[serde(rename = "Can break CPE link")]
    CanBreakCpeLink,
    Unknown,
}

/// The exact observed device and selected apply method.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Key<'a> {
    pub vendor: &'a str,
    pub model: &'a str,
    pub role: &'a str,
    pub firmware: &'a str,
    pub apply_method: &'a str,
}

enum Support {
    Classified(ChangeClass),
    Unsupported,
}

enum AccountShape {
    Many,
    One,
    Fixed(&'static [&'static str]),
}

/// ASCII character classes that an account password can require.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CharacterClass {
    Uppercase,
    Lowercase,
    Digit,
    Punctuation,
}

impl CharacterClass {
    fn matches(self, byte: u8) -> bool {
        match self {
            Self::Uppercase => byte.is_ascii_uppercase(),
            Self::Lowercase => byte.is_ascii_lowercase(),
            Self::Digit => byte.is_ascii_digit(),
            Self::Punctuation => byte.is_ascii_punctuation(),
        }
    }
}

struct PasswordRule {
    min_bytes: usize,
    max_bytes: usize,
    required: &'static [CharacterClass],
}

impl PasswordRule {
    fn check(&self, password: &[u8]) -> Result<(), Gap> {
        if password.len() < self.min_bytes {
            return Err(Gap::PasswordTooShort(self.min_bytes));
        }
        if password.len() > self.max_bytes {
            return Err(Gap::PasswordTooLong(self.max_bytes));
        }
        for &class in self.required {
            if !password.iter().any(|byte| class.matches(*byte)) {
                return Err(Gap::PasswordMissingClass(class));
            }
        }
        Ok(())
    }
}

struct Profile {
    key: Key<'static>,
    method_minimum: ChangeClass,
    fields: &'static [(Field, Support)],
    accounts: Option<AccountShape>,
    passwords: &'static [(&'static str, PasswordRule)],
    association_modes: &'static [(AssociationMode, bool)],
}

pub(crate) const TACHYON_NTP_METHOD: &str = "read-modify-write";

// Set each firmware only after the bench proves that exact model and firmware.
pub(crate) const TACHYON_NTP_EVIDENCE_FIRMWARE: Option<&str> = None;
const TACHYON_303X_NTP_EVIDENCE_FIRMWARE: Option<&str> = None;
const TACHYON_303L_CONFIG_EVIDENCE_FIRMWARE: Option<&str> = None;

fn tachyon_ntp_profile(key: Key<'_>, firmware: Option<&'static str>) -> Option<Profile> {
    let model = match key.model {
        "TNA-301" => "TNA-301",
        "TNA-303X" => "TNA-303X",
        "TNA-303L-65" => "TNA-303L-65",
        _ => return None,
    };
    let firmware = firmware?;
    // Tachyon config has no client isolation or HTTPS-only key. Timezone and
    // DNS stay unclassified until bench proof covers their apply.
    let fields = if model == "TNA-303L-65" {
        &[
            (Field::Ntp, Support::Classified(ChangeClass::Safe)),
            (Field::Syslog, Support::Classified(ChangeClass::Safe)),
            (Field::Snmp, Support::Classified(ChangeClass::Safe)),
            (Field::ClientIsolation, Support::Unsupported),
            (Field::HttpsOnly, Support::Unsupported),
        ][..]
    } else {
        &[
            (Field::Ntp, Support::Classified(ChangeClass::Safe)),
            (Field::ClientIsolation, Support::Unsupported),
            (Field::HttpsOnly, Support::Unsupported),
        ][..]
    };
    let profile = Profile {
        key: Key {
            vendor: "tachyon",
            model,
            role: "ap",
            firmware,
            apply_method: TACHYON_NTP_METHOD,
        },
        method_minimum: ChangeClass::Safe,
        fields,
        accounts: None,
        passwords: &[],
        association_modes: &[],
    };
    (profile.key == key).then_some(profile)
}

/// A capability gap for the selected target.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Gap {
    MissingProfile,
    InvalidProfile,
    UnknownMethodClass,
    UnknownField(Field),
    UnsupportedField(Field),
    UnknownAccountRules,
    UnsupportedAccountShape,
    PasswordUnavailable,
    PasswordTooShort(usize),
    PasswordTooLong(usize),
    PasswordMissingClass(CharacterClass),
    UnknownAssociationMode,
    UnsupportedAssociationMode,
}

/// Classification and reasons to hold a target. Contains no draft values.
#[derive(Debug, Eq, PartialEq)]
pub struct Assessment {
    pub class: ChangeClass,
    pub gaps: Vec<Gap>,
}

/// Assess effective values and every value they override against shipped evidence.
/// For each applicable broader scope, include values that a narrower scope replaced.
/// Load exact password versions from B6. An unavailable version holds the target.
pub fn assess(
    key: Key<'_>,
    effective: &Draft,
    overridden: &[Draft],
    password: impl FnMut(&str, i64) -> Option<Zeroizing<Vec<u8>>>,
) -> Assessment {
    #[cfg(test)]
    if tests::APPROVAL_FIXTURE_PROFILES
        .iter()
        .any(|profile| profile.key == key)
    {
        return assess_with_profiles(
            tests::APPROVAL_FIXTURE_PROFILES,
            key,
            effective,
            overridden,
            password,
        );
    }
    let released = match key.model {
        "TNA-301" => TACHYON_NTP_EVIDENCE_FIRMWARE,
        "TNA-303X" => TACHYON_303X_NTP_EVIDENCE_FIRMWARE,
        "TNA-303L-65" => TACHYON_303L_CONFIG_EVIDENCE_FIRMWARE,
        _ => None,
    };
    let profile = tachyon_ntp_profile(key, crate::tachyon::ntp_evidence(key.model, released));
    assess_with_profiles(profile.as_slice(), key, effective, overridden, password)
}

fn assess_with_profiles(
    profiles: &[Profile],
    key: Key<'_>,
    effective: &Draft,
    overridden: &[Draft],
    mut password: impl FnMut(&str, i64) -> Option<Zeroizing<Vec<u8>>>,
) -> Assessment {
    let mut matches = profiles.iter().filter(|profile| profile.key == key);
    let Some(profile) = matches.next().filter(|_| matches.next().is_none()) else {
        return Assessment {
            class: ChangeClass::Unknown,
            gaps: vec![Gap::MissingProfile],
        };
    };
    if profile.has_duplicate_entries() {
        return Assessment {
            class: ChangeClass::Unknown,
            gaps: vec![Gap::InvalidProfile],
        };
    }

    let mut class = profile.method_minimum;
    let mut gaps = Vec::new();
    if class == ChangeClass::Unknown {
        gaps.push(Gap::UnknownMethodClass);
    }
    for (field, checks) in std::iter::once(effective)
        .chain(overridden)
        .flat_map(|draft| &draft.fields)
    {
        match profile.fields.iter().find(|(name, _)| name == field) {
            Some((_, Support::Classified(field_class))) if *field_class != ChangeClass::Unknown => {
                class = class.max(*field_class);
            }
            Some((_, Support::Unsupported)) => {
                gaps.push(Gap::UnsupportedField(*field));
                continue;
            }
            _ => {
                gaps.push(Gap::UnknownField(*field));
                continue;
            }
        }
        match checks {
            Checks::None | Checks::Secret(_) => {}
            Checks::Accounts(accounts) => {
                if let Err(gap) = profile.check_accounts(accounts, &mut password) {
                    gaps.push(gap);
                }
            }
            Checks::Association(mode) => {
                match profile
                    .association_modes
                    .iter()
                    .find(|(name, _)| name == mode)
                {
                    Some((_, true)) => {}
                    Some((_, false)) => gaps.push(Gap::UnsupportedAssociationMode),
                    None => gaps.push(Gap::UnknownAssociationMode),
                }
            }
        }
    }
    if !gaps.is_empty() {
        class = ChangeClass::Unknown;
    }
    Assessment { class, gaps }
}

fn has_duplicate_keys<K: Eq, V>(entries: &[(K, V)]) -> bool {
    entries
        .iter()
        .enumerate()
        .any(|(index, (key, _))| entries[..index].iter().any(|(earlier, _)| earlier == key))
}

impl Profile {
    fn has_duplicate_entries(&self) -> bool {
        has_duplicate_keys(self.fields)
            || has_duplicate_keys(self.association_modes)
            || has_duplicate_keys(self.passwords)
    }

    fn check_accounts(
        &self,
        accounts: &[Account],
        password: &mut impl FnMut(&str, i64) -> Option<Zeroizing<Vec<u8>>>,
    ) -> Result<(), Gap> {
        let supported = match &self.accounts {
            Some(AccountShape::Many) => true,
            Some(AccountShape::One) => accounts.len() == 1,
            Some(AccountShape::Fixed(names)) => accounts
                .iter()
                .all(|account| names.contains(&account.name.as_str())),
            None => return Err(Gap::UnknownAccountRules),
        };
        if !supported {
            return Err(Gap::UnsupportedAccountShape);
        }
        for account in accounts {
            let (_, rule) = self
                .passwords
                .iter()
                .find(|(kind, _)| *kind == account.kind)
                .ok_or(Gap::UnknownAccountRules)?;
            let value = password(&account.secret.id, account.secret.version)
                .ok_or(Gap::PasswordUnavailable)?;
            rule.check(&value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) use tests::APPROVAL_FIXTURE_KEY;
#[cfg(test)]
mod tests;
