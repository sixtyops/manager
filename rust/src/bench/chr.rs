//! Verify an isolated CHR twice using only an approved loopback forward.

use std::{ffi::OsString, io::ErrorKind, net::Ipv4Addr, os::fd::AsFd, time::Duration};

use serde::Deserialize;
use serde_json::Value;
use tokio::{
    net::unix::pipe::Receiver,
    time::{Instant, timeout, timeout_at},
};
use zeroize::Zeroizing;

use crate::{
    mikrotik,
    read_contract::{Credential, ExpectedIdentity, Fingerprint, Role, Target},
    snapshots::chr_proof,
    transport::Transport,
};

const MAX_INPUT: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    transport: Transport,
    port: u16,
    approved_fingerprint: String,
    expected_system_id: String,
    expected_firmware: String,
    expected_location: String,
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

impl Request {
    fn pin(&self) -> Option<Fingerprint> {
        let mut parts = self.expected_firmware.split('.');
        let supported = match parts.next() {
            Some("6") => self.transport == Transport::Ssh,
            Some("7") => true,
            _ => false,
        };
        if self.port < 1024
            || !supported
            || self.expected_firmware.len() > 32
            || !self.expected_firmware.contains('.')
            || !parts
                .all(|part| part.bytes().all(|b| b.is_ascii_digit()) && part.parse::<u16>().is_ok())
            || !mikrotik::valid_id(&self.expected_system_id)
            || mikrotik::chr_location(&self.expected_location).is_none()
            || self.username.trim().is_empty()
            || self.username.contains(':')
            || self.password.is_empty()
            || self
                .username
                .chars()
                .chain(self.password.chars())
                .any(char::is_control)
            || !self
                .approved_fingerprint
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        super::parse_fingerprint(&self.approved_fingerprint).ok()
    }

    async fn observe(&self, target: Target<'_>) -> Option<Value> {
        let credential = Credential {
            username: &self.username,
            password: &self.password,
        };
        let expected = target.expected;
        let (identity, export) =
            mikrotik::snapshot(self.transport, target, &credential, &self.expected_firmware)
                .await
                .ok()?;
        if identity.model != expected.model
            || identity.role != expected.role
            || Some(&identity.serial) != expected.verified_serial.as_ref()
            || identity.firmware != self.expected_firmware
        {
            return None;
        }
        let config = chr_proof(&export).ok()?;
        let location = config.pointer("/native/snmp/location")?.as_str()?;
        (location.trim() == self.expected_location.trim()).then_some(config)
    }

    async fn verify(&self) -> Option<()> {
        let expected = ExpectedIdentity {
            model: "CHR".into(),
            role: Role::Router,
            verified_serial: Some(format!("chr:{}", self.expected_system_id)),
        };
        let pin = self.pin()?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let target = || Target {
            address: (Ipv4Addr::LOCALHOST, self.port).into(),
            approved_pin: Some(pin),
            expected: &expected,
            deadline,
        };
        timeout_at(deadline, async {
            let first = self.observe(target()).await?;
            let second = self.observe(target()).await?;
            (first == second).then_some(())
        })
        .await
        .ok()?
    }
}

async fn read_pipe(input: Receiver) -> Option<Request> {
    let mut bytes = Zeroizing::new(vec![0_u8; MAX_INPUT + 1]);
    let mut offset = 0;
    while offset <= MAX_INPUT {
        input.readable().await.ok()?;
        match input.try_read(&mut bytes[offset..]) {
            Ok(0) => {
                let body = &bytes[..offset];
                if !body.trim_ascii_start().starts_with(b"{") {
                    return None;
                }
                return serde_json::from_slice(body).ok();
            }
            Ok(count) => offset += count,
            Err(error) if error.kind() == ErrorKind::WouldBlock => (),
            Err(_) => return None,
        }
    }
    None
}

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Option<&'static str> {
    if let Some(first) = args.next() {
        return (first == "--dry-run" && args.next().is_none()).then_some("CHR dry run: PASS");
    }
    let fd = std::io::stdin().as_fd().try_clone_to_owned().ok()?;
    let input = Receiver::from_owned_fd(fd).ok()?;
    let request = timeout(Duration::from_secs(5), read_pipe(input))
        .await
        .ok()??;
    request.verify().await?;
    Some("CHR proof: PASS")
}

#[cfg(test)]
mod tests;
