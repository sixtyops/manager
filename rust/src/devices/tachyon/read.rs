//! Read authenticated Tachyon status over pinned HTTPS.

#[path = "read/peers.rs"]
mod peers;
use crate::read_contract::tls;
#[cfg(feature = "bench")]
use peers::print_peer_structure;
use peers::{normalize_mac, parse_peers, print_identity_failure};

use std::error::Error;
use std::io::{self, ErrorKind};
use std::time::Duration;

use jiff::Timestamp;
use reqwest::header::{CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, SET_COOKIE};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::devices::registry::find_model;
use crate::read_contract::{Credential, Identity, ReadError, ReadOutcome, Role, Target};
use tls::{PinVerifier, Refusal};

const MAX_BODY: usize = 256 * 1024;

#[derive(Deserialize)]
struct SystemStatus {
    system: System,
}

#[derive(Deserialize)]
struct System {
    model: String,
    serial: String,
    version: Version,
    #[serde(default)]
    uptime: Value,
}

#[derive(Deserialize)]
struct Version {
    firmux: String,
}

#[derive(Deserialize)]
struct WirelessStatus {
    wireless: Wireless,
}

#[derive(Deserialize)]
struct Wireless {
    vaps: Vec<Vap>,
}

#[derive(Deserialize)]
struct Vap {
    #[serde(rename = "operationMode")]
    mode: String,
}

#[derive(Deserialize)]
struct InterfacesStatus {
    interfaces: std::collections::HashMap<String, Interface>,
}

#[derive(Deserialize)]
struct Interface {
    mac_address: Option<String>,
}

/// Poll one Tachyon endpoint. Hold the device's poll permit for this call.
/// Discovery stops in TLS before HTTP. Dropping the future cancels the read.
///
/// # Errors
///
/// Returns a safe error code for TLS, authentication, protocol, identity, or deadline failures.
pub async fn poll(
    target: Target<'_>,
    credential: &Credential<'_>,
) -> Result<ReadOutcome, ReadError> {
    let deadline = target.deadline;
    timeout_at(deadline, async {
        let (client, verifier) = tls::client(target.approved_pin)?;
        let base = format!("https://{}", target.address);
        if target.approved_pin.is_none() {
            let result = client.head(&base).send().await;
            return match verifier.refusal.get() {
                Some(Refusal::Pending(pin)) => Ok(ReadOutcome::TrustPending(*pin)),
                _ => Err(result
                    .err()
                    .map_or(ReadError::Tls, |err| network_error(&err, &verifier))),
            };
        }

        let (identity, ..) =
            read_session(&client, &base, credential, &verifier, &target, false).await?;
        Ok(ReadOutcome::Verified {
            identity,
            observed_at: Timestamp::now(),
        })
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

#[path = "backup.rs"]
mod backup;

#[path = "write.rs"]
pub(crate) mod write;

#[path = "../tachyon/firmware.rs"]
pub mod firmware;

pub use write::NTP_SERVER;
pub(crate) use write::{ntp_evidence, ntp_port_allowed};

pub use backup::read_config;

type SessionRead = (
    Identity,
    Option<Map<String, Value>>,
    HeaderValue,
    Option<f64>,
);

async fn read_session(
    client: &Client,
    base: &str,
    credential: &Credential<'_>,
    verifier: &PinVerifier,
    target: &Target<'_>,
    export: bool,
) -> Result<SessionRead, ReadError> {
    for attempt in 0..2 {
        let cookie = login(client, base, credential, verifier).await?;
        let read = async {
            let (identity, uptime) = read_identity(
                client,
                base,
                &cookie,
                verifier,
                target.deadline,
                target.expected.role,
                target.expected.verified_serial.as_deref(),
            )
            .await?;
            let expected = target.expected;
            let discovery = expected.model.eq_ignore_ascii_case("unknown");
            let mismatch = if identity.model.is_empty()
                || identity.serial.is_empty()
                || identity.firmware.is_empty()
            {
                Some("empty_field")
            } else if !discovery && !identity.model.eq_ignore_ascii_case(&expected.model) {
                Some("model")
            } else if !discovery && identity.role != expected.role {
                Some("role")
            } else if expected
                .verified_serial
                .as_ref()
                .is_some_and(|serial| serial != &identity.serial)
            {
                Some("serial")
            } else {
                None
            };
            if let Some(reason) = mismatch {
                print_identity_failure(reason);
                return Err(ReadError::IdentityMismatch);
            }
            let config = if export {
                Some(
                    read_json(
                        client,
                        &format!("{base}/cgi.lua/config"),
                        &cookie,
                        verifier,
                        target.deadline,
                    )
                    .await?,
                )
            } else {
                None
            };
            Ok((identity, config, cookie, uptime))
        };
        match read.await {
            Err(ReadError::SessionExpired) if attempt == 0 => {}
            result => return result,
        }
    }
    Err(ReadError::SessionExpired)
}

pub(crate) async fn identify(
    client: &Client,
    base: &str,
    verifier: &PinVerifier,
) -> Result<(), ReadError> {
    let request = client.get(format!("{base}/cgi.lua/status?type=system"));
    let response = request
        .send()
        .await
        .map_err(|err| network_error(&err, verifier))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(ReadError::Redirect);
    }
    if !matches!(status, StatusCode::OK | StatusCode::UNAUTHORIZED) {
        return Err(ReadError::InvalidResponse);
    }
    let body = json_body(response, verifier).await?;
    if body.get("statusCode").and_then(Value::as_u64) == Some(401)
        && body.get("description").and_then(Value::as_str) == Some("Unauthorized")
    {
        return Ok(());
    }
    if status != StatusCode::OK {
        return Err(ReadError::Authentication);
    }
    verify_public_system(body)
}

pub(crate) async fn identify_for_approved_discovery(
    client: &Client,
    base: &str,
    verifier: &PinVerifier,
) -> Result<(), ReadError> {
    let request = client.get(format!("{base}/cgi.lua/status?type=system"));
    match reply(request, verifier, false).await {
        Ok((body, _)) => verify_public_system(body),
        Err(ReadError::Authentication) => Ok(()),
        Err(error) => Err(error),
    }
}

fn verify_public_system(body: Map<String, Value>) -> Result<(), ReadError> {
    let status: SystemStatus =
        serde_json::from_value(Value::Object(body)).map_err(|_| ReadError::InvalidResponse)?;
    if status.system.model.trim().is_empty() || status.system.serial.trim().is_empty() {
        return Err(ReadError::IdentityMismatch);
    }
    Ok(())
}

async fn login(
    client: &Client,
    base: &str,
    credential: &Credential<'_>,
    verifier: &PinVerifier,
) -> Result<HeaderValue, ReadError> {
    let payload = serde_json::to_vec(credential).map_err(|_| ReadError::Authentication)?;
    let request = client
        .post(format!("{base}/cgi.lua/login"))
        .header(CONTENT_TYPE, "application/json")
        .body(payload);
    let (body, cookie) = reply(request, verifier, false).await?;
    if body.get("auth").and_then(Value::as_bool) == Some(false) {
        return Err(ReadError::Authentication);
    }
    cookie.ok_or(ReadError::Authentication)
}

async fn read_identity(
    client: &Client,
    base: &str,
    cookie: &HeaderValue,
    verifier: &PinVerifier,
    deadline: Instant,
    expected_role: Role,
    pinned_serial: Option<&str>,
) -> Result<(Identity, Option<f64>), ReadError> {
    #[cfg(not(feature = "bench"))]
    let _ = pinned_serial;
    let system: SystemStatus = status(client, base, "system", cookie, verifier, deadline).await?;
    if let Some(switch) = switch_identity(&system.system) {
        return Ok(switch);
    }
    let wireless_document: Value =
        status(client, base, "wireless,zones", cookie, verifier, deadline).await?;
    #[cfg(feature = "bench")]
    print_peer_structure(
        &wireless_document,
        std::env::var("SIXTYOPS_RUST_PEER_POLL_PINNED_MAC")
            .ok()
            .as_deref(),
        pinned_serial,
    );
    let wireless: WirelessStatus = serde_json::from_value(wireless_document.clone())
        .map_err(|_| ReadError::InvalidResponse)?;
    let mut roles = wireless.wireless.vaps.iter().map(|vap| {
        if vap.mode.eq_ignore_ascii_case("ap") || vap.mode.eq_ignore_ascii_case("master") {
            Some(Role::Ap)
        } else if vap.mode.eq_ignore_ascii_case("sta") || vap.mode.eq_ignore_ascii_case("station") {
            Some(Role::Cpe)
        } else {
            None
        }
    });
    let role = roles.next().flatten().ok_or_else(|| {
        print_identity_failure("vap_role");
        ReadError::IdentityMismatch
    })?;
    if roles.any(|other| other != Some(role)) {
        print_identity_failure("vap_role");
        return Err(ReadError::IdentityMismatch);
    }
    let interface_macs = if expected_role == Role::Cpe {
        let interfaces: InterfacesStatus =
            status(client, base, "interfaces", cookie, verifier, deadline).await?;
        let mut macs = interfaces
            .interfaces
            .values()
            .filter_map(|interface| interface.mac_address.as_deref())
            .filter_map(normalize_mac)
            .collect::<Vec<_>>();
        macs.sort_unstable();
        macs.dedup();
        macs
    } else {
        Vec::new()
    };
    let uptime = system.system.uptime.as_f64().filter(|value| *value >= 0.0);
    Ok((
        Identity {
            model: system.system.model,
            serial: system.system.serial,
            role,
            firmware: normalize_firmux(&system.system.version.firmux),
            interface_macs,
            peers: parse_peers(&wireless_document),
        },
        uptime,
    ))
}

/// A registered switch model has no radios and reports no wireless VAP, so its
/// identity comes from the system status alone. Other models return `None`.
fn switch_identity(system: &System) -> Option<(Identity, Option<f64>)> {
    find_model("tachyon", &system.model).filter(|spec| spec.roles == [Role::Switch])?;
    let identity = Identity {
        model: system.model.clone(),
        serial: system.serial.clone(),
        role: Role::Switch,
        firmware: normalize_firmux(&system.version.firmux),
        interface_macs: Vec::new(),
        peers: None,
    };
    Some((
        identity,
        system.uptime.as_f64().filter(|value| *value >= 0.0),
    ))
}

async fn status<T: serde::de::DeserializeOwned>(
    client: &Client,
    base: &str,
    kind: &str,
    cookie: &HeaderValue,
    verifier: &PinVerifier,
    deadline: Instant,
) -> Result<T, ReadError> {
    let url = format!("{base}/cgi.lua/status?type={kind}");
    read_json(client, &url, cookie, verifier, deadline).await
}

async fn read_json<T: serde::de::DeserializeOwned>(
    client: &Client,
    url: &str,
    cookie: &HeaderValue,
    verifier: &PinVerifier,
    deadline: Instant,
) -> Result<T, ReadError> {
    let mut backoff = [Duration::from_millis(200), Duration::from_millis(400)].into_iter();
    loop {
        if Instant::now() >= deadline {
            return Err(ReadError::Deadline);
        }
        let request = client.get(url).header(COOKIE, cookie.clone());
        match reply(request, verifier, true).await {
            Err(ReadError::Transport) => {
                let Some(delay) = backoff.next() else {
                    return Err(ReadError::Transport);
                };
                sleep_until((Instant::now() + delay).min(deadline)).await;
            }
            Err(error) => return Err(error),
            Ok((body, _)) => {
                return serde_json::from_value(Value::Object(body))
                    .map_err(|_| ReadError::InvalidResponse);
            }
        }
    }
}

async fn reply(
    request: RequestBuilder,
    verifier: &PinVerifier,
    authenticated: bool,
) -> Result<(Map<String, Value>, Option<HeaderValue>), ReadError> {
    let response = request
        .send()
        .await
        .map_err(|err| network_error(&err, verifier))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(ReadError::Redirect);
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(auth_error(authenticated));
    }
    if status != StatusCode::OK {
        return Err(ReadError::InvalidResponse);
    }
    let cookie = if authenticated {
        None
    } else {
        token_cookie(response.headers())
    };
    let body = json_body(response, verifier).await?;
    if body.get("statusCode").and_then(Value::as_u64) == Some(401) {
        return Err(auth_error(authenticated));
    }
    Ok((body, cookie))
}

async fn json_body(
    mut response: reqwest::Response,
    verifier: &PinVerifier,
) -> Result<Map<String, Value>, ReadError> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_BODY as u64)
    {
        return Err(ReadError::ResponseTooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| network_error(&err, verifier))?
    {
        if chunk.len() > MAX_BODY - body.len() {
            return Err(ReadError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| ReadError::InvalidResponse)
}

fn token_cookie(headers: &HeaderMap) -> Option<HeaderValue> {
    headers.get_all(SET_COOKIE).iter().find_map(|header| {
        let pair = header.to_str().ok()?.split(';').next()?;
        let token = pair.strip_prefix("token=")?;
        if token.is_empty() {
            return None;
        }
        let mut cookie = HeaderValue::from_str(pair).ok()?;
        cookie.set_sensitive(true);
        Some(cookie)
    })
}

fn auth_error(authenticated: bool) -> ReadError {
    if authenticated {
        ReadError::SessionExpired
    } else {
        ReadError::Authentication
    }
}

fn network_error(error: &reqwest::Error, verifier: &PinVerifier) -> ReadError {
    if matches!(verifier.refusal.get(), Some(Refusal::Changed)) {
        return ReadError::CertificateChanged;
    }
    if verifier.refusal.get().is_some() {
        return ReadError::Tls;
    }
    let mut transient = error.is_timeout();
    let mut source = error.source();
    while let Some(cause) = source {
        if cause.is::<rustls::Error>() {
            return ReadError::Tls;
        }
        source = cause.source();
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            if let Some(inner) = io.get_ref() {
                source = Some(inner);
            }
            transient |= matches!(
                io.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset | ErrorKind::TimedOut
            ) || (error.is_request() && io.kind() == ErrorKind::UnexpectedEof);
        } else if error.is_request() && source.is_none() {
            // Reqwest exposes a clean HTTP/1 close before the response as a Hyper leaf error.
            transient |= cause.to_string() == "connection closed before message completed";
        }
    }
    if transient {
        ReadError::Transport
    } else {
        ReadError::InvalidResponse
    }
}

/// Normalize a Tachyon `firmux` version to dotted `a.b.c.d` form.
///
/// Converts `"a.b.c rev d"` to `"a.b.c.d"` when each component is a
/// canonical `u32` (ASCII digits, exact round-trip). All other values,
/// including already-normalized forms, pass through trimmed and unchanged.
pub(crate) fn normalize_firmux(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some((base, build)) = trimmed.split_once(" rev ") else {
        return trimmed.to_owned();
    };
    let base = base.trim();
    let build = build.trim();
    let valid = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && part
                .parse::<u32>()
                .is_ok_and(|number| number.to_string() == part)
    };
    let valid_base = base.split('.').count() == 3 && base.split('.').all(valid);
    if valid_base && valid(build) {
        format!("{base}.{build}")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "bench")]
    use super::peers::{mac_relation, peer_structure};
    use super::*;

    #[cfg(feature = "bench")]
    #[test]
    fn structural_peer_example_replaces_address_before_output() {
        let document = serde_json::json!({"wireless": {"peers": [{"ipv4": "198.51.100.14", "mac": "aa:bb:cc:dd:ee:ff"}]}});
        let example = peer_structure(&document, None, None);
        assert_eq!(
            example,
            r#"{"wireless":{"peers":[{"fw":"absent","ipv4":"string:length=13,hex_case=none,separator=dot","ipv6":"absent","mac":"string:length=17,hex_case=lower,separator=colon","model":"absent","model_id":"absent","system_name":"absent"}]}}"#
        );
        assert!(!example.contains("198.51.100.14"));
        assert!(!example.contains("aa:bb:cc:dd:ee:ff"));
    }

    #[cfg(feature = "bench")]
    #[test]
    fn peer_mac_relation_redacts_values_and_detects_radio_offset() {
        assert_eq!(
            mac_relation("AA:BB:CC:DD:EE:10", "aa-bb-cc-dd-ee-10"),
            "equal_after_normalize"
        );
        assert_eq!(
            mac_relation("aa:bb:cc:dd:ee:10", "aa:bb:cc:dd:ee:11"),
            "last_octet_offset=1"
        );
        assert_eq!(
            mac_relation("aa:bb:cc:dd:ee:10", "00:11:22:33:44:55"),
            "different"
        );
    }

    #[test]
    fn firmux_rev_form_normalizes_to_dotted_form() {
        assert_eq!(normalize_firmux("1.15.2 rev 55273"), "1.15.2.55273");
        assert_eq!(normalize_firmux("1.15.1 rev 55177"), "1.15.1.55177");
        assert_eq!(normalize_firmux(" 1.15.2 rev 55273 "), "1.15.2.55273");
        assert_eq!(normalize_firmux("0.0.0 rev 0"), "0.0.0.0");
    }

    #[test]
    fn firmux_dotted_form_stays_unchanged() {
        assert_eq!(normalize_firmux("1.15.2.55273"), "1.15.2.55273");
        assert_eq!(normalize_firmux("1.0.0.1"), "1.0.0.1");
        assert_eq!(normalize_firmux(" 1.15.2.55273 "), "1.15.2.55273");
    }

    #[test]
    fn firmux_malformed_forms_pass_through_without_panicking() {
        for raw in [
            "",
            "unknown",
            "1.15 rev 55273",
            "1.15.2.3 rev 55273",
            "01.15.2 rev 55273",
            "1.15.2 rev 055273",
            "1.15.2 rev abc",
            "1.15.2 rev 99999999999999999999",
            "1.15.2rev55273",
            "1.15.x rev 55273",
            "1.15.2 rev 55273 extra",
            "1.15.2 rev",
            "rev 55273",
        ] {
            assert_eq!(normalize_firmux(raw), raw.trim(), "input {raw:?}");
        }
    }

    #[test]
    fn reads_peer_address_from_sanitized_fixture() {
        let document: Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/tachyon/ap_peer_list_ipv4.json"
        ))
        .unwrap();
        let peers = parse_peers(&document).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].mac, "02:00:00:00:00:01");
        assert_eq!(peers[0].ipv4.as_deref(), Some("192.0.2.41"));
    }

    #[test]
    fn parses_bounded_display_hints_without_rejecting_the_peer() {
        let document = serde_json::json!({"wireless":{"peers":[
            {"model":" TNA-301 ", "fw":"1.15.2 rev 55273", "system_name":" roof "},
            {"model":" ", "fw":"bad\nvalue", "system_name":"x".repeat(256)}
        ]}});
        let peers = parse_peers(&document).unwrap();
        assert_eq!(peers[0].model.as_deref(), Some("TNA-301"));
        assert_eq!(peers[0].firmware.as_deref(), Some("1.15.2.55273"));
        assert_eq!(peers[0].system_name.as_deref(), Some("roof"));
        assert!(peers[1].model.is_none());
        assert!(peers[1].firmware.is_none());
        assert!(peers[1].system_name.is_none());
    }

    #[test]
    fn parses_uppercase_colon_mac_with_dotted_peer_address() {
        let document = serde_json::json!({"wireless": {"peers": [{
            "mac": "AA:BB:CC:DD:EE:FF", "ipv4": "192.0.2.41"
        }]}});
        let peers = parse_peers(&document).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].mac, "AA:BB:CC:DD:EE:FF");
        assert_eq!(peers[0].ipv4.as_deref(), Some("192.0.2.41"));
        assert_eq!(
            normalize_mac(&peers[0].mac).as_deref(),
            Some("aa:bb:cc:dd:ee:ff")
        );
    }

    #[test]
    fn missing_peer_list_or_address_stays_unavailable() {
        let missing_list = serde_json::json!({"wireless": {}});
        let missing_address = serde_json::json!({"wireless": {"peers": [{
            "mac": "02:00:00:00:00:01", "model": "TNA-303X"
        }]}});
        assert!(parse_peers(&missing_list).is_none());
        assert_eq!(parse_peers(&missing_address).unwrap()[0].ipv4, None);
        assert!("not-an-ip".parse::<std::net::IpAddr>().is_err());
    }

    #[test]
    fn parses_interface_mac_aliases_from_fixture_shape() {
        let document = serde_json::json!({"interfaces": {
            "br-wan": {"mac_address": "02:00:00:00:00:02"},
            "wlan0": {"mac_address": "02:00:00:00:00:01"},
            "wlan0.12": {"mac_address": "02:00:00:00:00:01"}
        }});
        let interfaces: InterfacesStatus = serde_json::from_value(document).unwrap();
        let mut macs = interfaces
            .interfaces
            .values()
            .filter_map(|interface| interface.mac_address.as_deref())
            .filter_map(normalize_mac)
            .collect::<Vec<_>>();
        macs.sort_unstable();
        macs.dedup();
        assert_eq!(macs, ["02:00:00:00:00:01", "02:00:00:00:00:02"]);
    }
}

#[cfg(test)]
mod switch_tests {
    use super::*;

    const SWITCH_SYSTEM: &str =
        include_str!("../../../../tests/fixtures/tachyon/switch_system.json");

    fn system(model: &str) -> System {
        let mut document: Value = serde_json::from_str(SWITCH_SYSTEM).unwrap();
        document["system"]["model"] = model.into();
        document["system"]["version"] = serde_json::json!({"firmux": "1.2.3 rev 456"});
        serde_json::from_value::<SystemStatus>(document)
            .unwrap()
            .system
    }

    #[test]
    fn tns_100_is_a_switch_without_wireless() {
        let (identity, uptime) = switch_identity(&system("TNS-100")).unwrap();
        assert!(uptime.is_none());
        assert_eq!(identity.role, Role::Switch);
        assert_eq!(identity.model, "TNS-100");
        assert_eq!(identity.firmware, normalize_firmux("1.2.3 rev 456"));
        assert!(identity.peers.is_none() && identity.interface_macs.is_empty());
    }

    #[test]
    fn radios_and_unknown_models_never_read_as_switches() {
        assert!(switch_identity(&system("TNA-301")).is_none());
        assert!(switch_identity(&system("TNS-999")).is_none());
    }
}
