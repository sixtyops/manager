//! Read authenticated Tachyon status over pinned HTTPS.

#[path = "read/tls.rs"]
mod tls;

use std::error::Error;
use std::io::{self, ErrorKind};
use std::time::Duration;

use jiff::Timestamp;
use reqwest::header::{CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, SET_COOKIE};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::read_contract::{
    AssociatedPeer, Credential, Identity, ReadError, ReadOutcome, Role, Target,
};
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
mod write;

#[cfg(feature = "device-bench")]
#[allow(
    unused_imports,
    reason = "The round-trip example includes the same transport"
)]
pub(crate) use write::BENCH_WRITE_REQUESTS;
pub use write::NTP_SERVER;
pub(crate) use write::{prepare_ntp, read_ntp_document};

pub(crate) const fn ntp_evidence(_: &str, released: Option<&'static str>) -> Option<&'static str> {
    released
}

pub(crate) fn ntp_port_allowed(address: std::net::SocketAddr) -> bool {
    address.port() == 443
}

pub use backup::read_config;

type SessionRead = (Identity, Option<Map<String, Value>>, HeaderValue);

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
            let identity = read_identity(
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
            let mismatch = if identity.model.is_empty()
                || identity.serial.is_empty()
                || identity.firmware.is_empty()
            {
                Some("empty_field")
            } else if !identity.model.eq_ignore_ascii_case(&expected.model) {
                Some("model")
            } else if identity.role != expected.role {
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
            Ok((identity, config, cookie))
        };
        match read.await {
            Err(ReadError::SessionExpired) if attempt == 0 => {}
            result => return result,
        }
    }
    Err(ReadError::SessionExpired)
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
) -> Result<Identity, ReadError> {
    let system: SystemStatus = status(client, base, "system", cookie, verifier, deadline).await?;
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
    Ok(Identity {
        model: system.system.model,
        serial: system.system.serial,
        role,
        firmware: system.system.version.firmux,
        interface_macs,
        peers: (expected_role == Role::Ap)
            .then(|| parse_peers(&wireless_document))
            .flatten(),
    })
}

#[cfg(feature = "bench")]
fn print_identity_failure(reason: &str) {
    println!("rust-peer-poll: identity_check_failed={reason}");
}

#[cfg(not(feature = "bench"))]
fn print_identity_failure(_reason: &str) {}

#[cfg(feature = "bench")]
fn print_peer_structure(document: &Value, pinned_mac: Option<&str>, pinned_serial: Option<&str>) {
    if std::env::var_os("SIXTYOPS_RUST_PEER_POLL_BENCH").is_some() {
        println!(
            "rust-peer-poll: structural_example={}",
            peer_structure(document, pinned_mac, pinned_serial)
        );
    }
}

#[cfg(feature = "bench")]
fn peer_structure(
    document: &Value,
    pinned_mac: Option<&str>,
    pinned_serial: Option<&str>,
) -> String {
    let peers = document
        .get("wireless")
        .and_then(|wireless| wireless.get("peers"))
        .and_then(Value::as_array);
    peers.map_or_else(
        || "{\"wireless\":{\"peers\":null}}".to_owned(),
        |peers| {
            let rows = peers
                .iter()
                .map(|peer| peer_structure_row(peer, pinned_mac, pinned_serial))
                .collect::<Vec<_>>()
                .join(",");
            format!("{{\"wireless\":{{\"peers\":[{rows}]}}}}")
        },
    )
}

#[cfg(feature = "bench")]
fn peer_structure_row(
    peer: &Value,
    pinned_mac: Option<&str>,
    pinned_serial: Option<&str>,
) -> String {
    let Some(object) = peer.as_object() else {
        return "{}".to_owned();
    };
    let mut fields = serde_json::Map::new();
    for key in [
        "mac",
        "ipv4",
        "ipv6",
        "model",
        "model_id",
        "system_name",
        "fw",
    ] {
        let class = object
            .get(key)
            .map_or_else(|| Value::String("absent".to_owned()), peer_value_class);
        fields.insert(key.to_owned(), class);
    }
    if let Some(pinned_mac) = pinned_mac {
        let relation = object
            .get("mac")
            .and_then(Value::as_str)
            .map_or("different", |mac| mac_relation(pinned_mac, mac));
        fields.insert(
            "pinned_mac_relation".to_owned(),
            Value::String(relation.to_owned()),
        );
    }
    if let Some(serial) = pinned_serial {
        let relation = object
            .values()
            .filter_map(Value::as_str)
            .any(|value| value == serial);
        fields.insert(
            "pinned_serial_relation".to_owned(),
            Value::String(if relation { "equal" } else { "different" }.to_owned()),
        );
    }
    serde_json::to_string(&Value::Object(fields)).unwrap_or_else(|_| "{}".to_owned())
}

#[cfg(feature = "bench")]
fn peer_value_class(value: &Value) -> Value {
    let class = match value {
        Value::Null => "null".to_owned(),
        Value::String(value) if value.is_empty() => "empty".to_owned(),
        Value::String(value) => {
            let hex_case = if value
                .bytes()
                .any(|byte| byte.is_ascii_hexdigit() && byte.is_ascii_alphabetic())
            {
                let lower = value.bytes().filter(u8::is_ascii_lowercase).count();
                let upper = value.bytes().filter(u8::is_ascii_uppercase).count();
                match (lower > 0, upper > 0) {
                    (true, true) => "mixed",
                    (true, false) => "lower",
                    (false, true) => "upper",
                    _ => "none",
                }
            } else {
                "none"
            };
            let separator = [
                (':', "colon"),
                ('-', "hyphen"),
                ('.', "dot"),
                ('_', "underscore"),
            ]
            .into_iter()
            .find_map(|(ch, name)| value.contains(ch).then_some(name))
            .unwrap_or("none");
            format!(
                "string:length={},hex_case={},separator={}",
                value.len(),
                hex_case,
                separator
            )
        }
        Value::Array(_) => "array".to_owned(),
        Value::Object(_) => "object".to_owned(),
        Value::Bool(_) => "boolean".to_owned(),
        Value::Number(_) => "number".to_owned(),
    };
    Value::String(class)
}

#[cfg(feature = "bench")]
fn mac_relation(pinned: &str, peer: &str) -> &'static str {
    if pinned == peer {
        return "equal";
    }
    let normalize = |raw: &str| {
        raw.chars()
            .filter(char::is_ascii_hexdigit)
            .map(|ch| ch.to_ascii_lowercase())
            .collect::<String>()
    };
    let left = normalize(pinned);
    let right = normalize(peer);
    if left.len() == 12 && left == right {
        return "equal_after_normalize";
    }
    if left.len() == 12
        && right.len() == 12
        && left[..10] == right[..10]
        && let (Ok(a), Ok(b)) = (
            u8::from_str_radix(&left[10..], 16),
            u8::from_str_radix(&right[10..], 16),
        )
    {
        return match i16::from(b) - i16::from(a) {
            1 => "last_octet_offset=1",
            -1 => "last_octet_offset=-1",
            _ => "different",
        };
    }
    "different"
}

fn parse_peers(document: &Value) -> Option<Vec<AssociatedPeer>> {
    let peers = document.get("wireless")?.get("peers")?.as_array()?;
    Some(
        peers
            .iter()
            .map(|peer| AssociatedPeer {
                mac: peer
                    .get("mac")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                ipv4: peer.get("ipv4").and_then(Value::as_str).map(str::to_owned),
                model: peer.get("model").and_then(Value::as_str).map(str::to_owned),
            })
            .collect(),
    )
}

fn normalize_mac(raw: &str) -> Option<String> {
    let octets = raw.split(':').collect::<Vec<_>>();
    (octets.len() == 6
        && octets
            .iter()
            .all(|octet| octet.len() == 2 && octet.bytes().all(|byte| byte.is_ascii_hexdigit())))
    .then(|| raw.to_ascii_lowercase())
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
    let mut response = request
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
    let body: Map<String, Value> =
        serde_json::from_slice(&body).map_err(|_| ReadError::InvalidResponse)?;
    if body.get("statusCode").and_then(Value::as_u64) == Some(401) {
        return Err(auth_error(authenticated));
    }
    Ok((body, cookie))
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

#[cfg(test)]
mod tests {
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
