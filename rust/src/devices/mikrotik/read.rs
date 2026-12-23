use std::net::Ipv4Addr;

use serde::Deserialize;

use crate::{
    devices::registry::find_model,
    read_contract::{AssociatedPeer, ExpectedIdentity, Identity, ReadError, Role},
};

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) struct Resource {
    board_name: String,
    platform: String,
    version: String,
}

pub(super) struct Board {
    model: &'static str,
    firmware: String,
}

impl Resource {
    pub(super) fn cli(output: &str) -> Result<Self, ReadError> {
        let board_name = property(output, "board-name")?;
        if board_name.eq_ignore_ascii_case("hEX S")
            && property(output, "architecture-name")? != "arm"
        {
            return Err(ReadError::IdentityMismatch);
        }
        Ok(Self {
            board_name: board_name.to_owned(),
            platform: property(output, "platform")?.to_owned(),
            version: property(output, "version")?.to_owned(),
        })
    }

    pub(super) fn verify(
        &self,
        expected: &ExpectedIdentity,
        rest: bool,
    ) -> Result<Board, ReadError> {
        // CHR appends the hypervisor's board description on some releases.
        let board =
            if self.board_name.eq_ignore_ascii_case("CHR") || self.board_name.starts_with("CHR ") {
                "CHR"
            } else if !rest && self.board_name.eq_ignore_ascii_case("hEX S") {
                "E60iUGS"
            } else {
                return Err(ReadError::IdentityMismatch);
            };
        let model = find_model("mikrotik", board)
            .filter(|spec| spec.roles.contains(&Role::Router))
            .ok_or(ReadError::IdentityMismatch)?
            .model;
        if !self.platform.eq_ignore_ascii_case("MikroTik")
            || (!expected.model.eq_ignore_ascii_case("unknown")
                && (expected.role != Role::Router || !expected.model.eq_ignore_ascii_case(model)))
        {
            return Err(ReadError::IdentityMismatch);
        }
        let firmware = self
            .version
            .split_ascii_whitespace()
            .next()
            .ok_or(ReadError::InvalidResponse)?;
        let mut parts = firmware.split('.');
        match parts.next() {
            Some("7") => (),
            Some("6") if !rest => (),
            _ => return Err(ReadError::IdentityMismatch),
        }
        if firmware.len() > 32
            || !firmware.contains('.')
            || !parts.all(|p| p.parse::<u16>().is_ok())
        {
            return Err(ReadError::InvalidResponse);
        }
        Ok(Board {
            model,
            firmware: firmware.to_owned(),
        })
    }
}

impl Board {
    pub(super) fn chr(&self) -> bool {
        self.model.eq_ignore_ascii_case("CHR")
    }

    pub(super) fn ssh_identity(
        &self,
        output: &str,
        expected: &ExpectedIdentity,
    ) -> Result<Identity, ReadError> {
        let key = if self.chr() {
            "system-id"
        } else {
            if property(output, "routerboard")? != "yes"
                || !property(output, "model")?.eq_ignore_ascii_case(self.model)
            {
                return Err(ReadError::IdentityMismatch);
            }
            "serial-number"
        };
        self.identity(property(output, key)?, expected)
    }

    pub(super) fn identity(
        &self,
        id: &str,
        expected: &ExpectedIdentity,
    ) -> Result<Identity, ReadError> {
        let chr_id = self.chr()
            && id.len() == 11
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+');
        if id.is_empty()
            || id.len() > 64
            || (!chr_id && !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
            || id.bytes().all(|b| matches!(b, b'0' | b'-' | b'+'))
        {
            return Err(ReadError::IdentityMismatch);
        }
        let serial = if self.chr() {
            format!("chr:{id}")
        } else {
            id.to_owned()
        };
        if expected
            .verified_serial
            .as_deref()
            .is_some_and(|previous| previous != serial)
        {
            return Err(ReadError::IdentityMismatch);
        }
        Ok(Identity {
            model: self.model.to_owned(),
            serial,
            role: Role::Router,
            firmware: self.firmware.clone(),
            interface_macs: Vec::new(),
            peers: None,
        })
    }
}

pub(super) fn property<'a>(output: &'a str, key: &str) -> Result<&'a str, ReadError> {
    let mut matches = output.lines().filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim() == key).then(|| value.trim())
    });
    match (matches.next(), matches.next()) {
        (Some(value), None) if !value.is_empty() => Ok(value),
        _ => Err(ReadError::InvalidResponse),
    }
}

#[derive(Deserialize)]
pub(super) struct Link {
    #[serde(rename = "mac-address")]
    mac: Option<String>,
    address: Option<String>,
    address4: Option<String>,
}

impl Link {
    pub(super) fn mac(&self) -> Option<String> {
        let mac = self.mac.as_deref()?;
        if mac.len() != 17
            || mac == "00:00:00:00:00:00"
            || !mac
                .split(':')
                .all(|byte| byte.len() == 2 && byte.bytes().all(|b| b.is_ascii_hexdigit()))
            || u8::from_str_radix(mac.get(..2)?, 16).ok()? & 1 != 0
        {
            return None;
        }
        Some(mac.to_ascii_lowercase())
    }

    pub(super) fn peer(&self) -> Option<AssociatedPeer> {
        let ipv4 = self
            .address4
            .as_ref()
            .or(self.address.as_ref())
            .and_then(|addr| addr.parse::<Ipv4Addr>().ok())
            .filter(|ip| !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast())
            .map(|ip| ip.to_string());
        Some(AssociatedPeer {
            mac: self.mac()?,
            ipv4,
            model: None,
            firmware: None,
            system_name: None,
        })
    }

    fn terse(record: &str) -> Self {
        let mut link = Self {
            mac: None,
            address: None,
            address4: None,
        };
        let mut quoted = false;
        let mut escaped = false;
        for token in record.split(|c: char| {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = !quoted;
            } else if !quoted && c.is_ascii_whitespace() {
                return true;
            }
            false
        }) {
            if let Some((name, value)) = token.split_once('=') {
                match name {
                    "mac-address" => link.mac = Some(value.to_owned()),
                    "address" => link.address = Some(value.to_owned()),
                    "address4" => link.address4 = Some(value.to_owned()),
                    _ => (),
                }
            }
        }
        link
    }
}

pub(super) fn cli_links(interfaces: &str, neighbors: &str) -> (Vec<String>, Vec<AssociatedPeer>) {
    let macs = interfaces
        .lines()
        .filter_map(|line| Link::terse(line).mac())
        .collect();
    let peers = neighbors
        .lines()
        .filter_map(|line| Link::terse(line).peer())
        .collect();
    (macs, peers)
}
