//! Feature-gated, read-only hardware checks for the Manager device readers.

use std::{
    collections::HashMap,
    env,
    error::Error,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use sqlx::SqlitePool;
use tokio::sync::RwLock;
use zeroize::Zeroizing;

use crate::{
    admission::Service,
    bootstrap::{inventory::Inventory, polling::bench_poll_ap_once, storage::Database},
    recovery::SecretStore,
};

const MANAGER_HOST: &str = "sixtyops-dev.infra.treehouse.mn";
const AP_FILE_ENV: &str = "SIXTYOPS_BENCH_AP_ACCESS_FILE";
const MANAGER_FILE_ENV: &str = "SIXTYOPS_BENCH_MANAGER_ACCESS_FILE";
const AP_MODEL_ENV: &str = "SIXTYOPS_BENCH_AP_MODEL";
const CPE_STALE_IP: &str = "198.51.100.22";

struct Inputs {
    ap_ip: String,
    ap_model: String,
    ap_serial: String,
    ap_pin: [u8; 32],
    cpe_expected_ip: String,
    cpe_serial: String,
    cpe_mac: String,
    cpe_pin: [u8; 32],
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

/// Run the hidden `__rust-peer-poll` command.
///
/// The command accepts no credential arguments. It reads private access file
/// paths from the environment and supports `--dry-run` without opening a socket.
///
/// # Errors
///
/// Returns an error when inputs fail validation, polling fails, or the CPE move
/// does not pass the serial and location readback checks.
pub async fn run() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(2);
    let dry_run = match args.next().as_deref() {
        None => false,
        Some(value) if value == "--dry-run" => true,
        _ => return Err("rust-peer-poll: use --dry-run or no option".into()),
    };
    if args.next().is_some() {
        return Err("rust-peer-poll: unexpected argument".into());
    }
    let inputs = read_inputs()?;
    if dry_run {
        println!("rust-peer-poll: plan: build checked-out Rust poller");
        println!("rust-peer-poll: plan: seed a private temporary database");
        println!("rust-peer-poll: plan: poll one approved AP and its matching CPE only");
        println!("rust-peer-poll: plan: read back the CPE serial, AP, and address");
        println!("rust-peer-poll: PASS: dry-run; no device contact");
        return Ok(());
    }

    run_poll(&inputs).await?;
    Ok(())
}

fn read_inputs() -> Result<Inputs, Box<dyn Error>> {
    let ap_model = expected_ap_model(
        env::var_os(AP_MODEL_ENV)
            .as_deref()
            .and_then(|v| v.to_str()),
    )?;
    let manager_path = env::var_os(MANAGER_FILE_ENV)
        .map(PathBuf::from)
        .ok_or("rust-peer-poll: Manager access file path is missing")?;
    let ap_path = env::var_os(AP_FILE_ENV)
        .map(PathBuf::from)
        .ok_or("rust-peer-poll: AP access file path is missing")?;
    read_inputs_from(&manager_path, &ap_path, ap_model)
}

fn expected_ap_model(value: Option<&str>) -> Result<String, Box<dyn Error>> {
    let model = value
        .filter(|value| !value.is_empty())
        .ok_or("rust-peer-poll: SIXTYOPS_BENCH_AP_MODEL is required")?;
    if model.len() > 32
        || !model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("rust-peer-poll: invalid SIXTYOPS_BENCH_AP_MODEL".into());
    }
    Ok(model.to_owned())
}

fn read_inputs_from(
    manager_path: &Path,
    ap_path: &Path,
    ap_model: String,
) -> Result<Inputs, Box<dyn Error>> {
    let manager = read_access_file(manager_path)?;
    let manager_url = field(&manager, "Manager URL")?;
    let url = url::Url::parse(manager_url).map_err(|_| "rust-peer-poll: invalid Manager URL")?;
    if url.scheme() != "https" || url.host_str() != Some(MANAGER_HOST) {
        return Err("rust-peer-poll: Manager URL is not the approved dev host".into());
    }
    let ap = read_access_file(ap_path)?;
    let ap_ip = field(&ap, "AP IP")?.to_owned();
    ap_ip
        .parse::<IpAddr>()
        .map_err(|_| "rust-peer-poll: invalid AP address")?;
    let cpe_expected_ip = field(&ap, "303X SM IP")?.to_owned();
    cpe_expected_ip
        .parse::<IpAddr>()
        .map_err(|_| "rust-peer-poll: invalid CPE address")?;
    let ap_serial = field(&ap, "AP serial")?.to_owned();
    let cpe_serial = field(&ap, "303X SM serial")?.to_owned();
    let cpe_mac =
        normalize_mac(field(&ap, "303X SM MAC")?).ok_or("rust-peer-poll: invalid CPE radio MAC")?;
    let username = Zeroizing::new(field(&ap, "Shared device username")?.to_owned());
    let password = Zeroizing::new(field(&ap, "Shared device password")?.to_owned());
    Ok(Inputs {
        ap_ip,
        ap_model,
        ap_serial,
        ap_pin: parse_fingerprint(field(&ap, "AP certificate SHA256")?)?,
        cpe_expected_ip,
        cpe_serial,
        cpe_mac,
        cpe_pin: parse_fingerprint(field(&ap, "303X SM certificate SHA256")?)?,
        username,
        password,
    })
}

fn read_access_file(path: &Path) -> Result<HashMap<String, Zeroizing<String>>, Box<dyn Error>> {
    let content = Zeroizing::new(std::fs::read_to_string(path)?);
    let mut fields = HashMap::new();
    for (index, raw) in content.lines().enumerate() {
        let line_number = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once(':').ok_or_else(|| {
            format!("rust-peer-poll: access file line {line_number} must contain ':'")
        })?;
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() {
            return Err(
                format!("rust-peer-poll: access file line {line_number} has an empty key").into(),
            );
        }
        if fields.contains_key(key) {
            return Err(format!(
                "rust-peer-poll: access file line {line_number} has a duplicate key"
            )
            .into());
        }
        fields.insert(key.to_owned(), Zeroizing::new(value.to_owned()));
    }
    Ok(fields)
}

fn field<'a>(
    fields: &'a HashMap<String, Zeroizing<String>>,
    key: &str,
) -> Result<&'a str, Box<dyn Error>> {
    fields
        .get(key)
        .map(|value| value.as_str())
        .ok_or_else(|| format!("rust-peer-poll: access file lacks {key}").into())
}

fn parse_fingerprint(value: &str) -> Result<[u8; 32], Box<dyn Error>> {
    if value.len() != 64 {
        return Err("rust-peer-poll: invalid certificate fingerprint".into());
    }
    let mut result = [0_u8; 32];
    for (index, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
            .map_err(|_| "rust-peer-poll: invalid certificate fingerprint")?;
    }
    Ok(result)
}

fn normalize_mac(value: &str) -> Option<String> {
    let parts = value.split(':').collect::<Vec<_>>();
    (parts.len() == 6
        && parts
            .iter()
            .all(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_hexdigit())))
    .then(|| value.to_ascii_lowercase())
}

async fn run_poll(inputs: &Inputs) -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let runtime = seed_runtime(&root, inputs).await?;
    let (observed_peer_ip, pinned_mac_relation, peer_poll_reason) = bench_poll_ap_once(
        runtime.service.queue(),
        &runtime.inventory,
        &runtime.gate,
        runtime.new_ap_id,
        &inputs.cpe_mac,
    )
    .await?;
    println!("rust-peer-poll: peer_poll_reason={peer_poll_reason}");
    println!(
        "rust-peer-poll: pinned_303x_mac_relation={}",
        pinned_mac_relation.as_deref().unwrap_or("no_peer")
    );
    let moved: Option<(String, Option<i64>, Option<String>)> =
        sqlx::query_as("SELECT ip, parent_device_id, verified_serial FROM devices WHERE id = ?")
            .bind(runtime.cpe_id)
            .fetch_optional(runtime.database.pool())
            .await?;
    let Some((ip, parent_id, serial)) = moved else {
        return Err("rust-peer-poll: CPE row is missing after polling".into());
    };
    let mismatches = move_readback_mismatches(
        serial.as_deref(),
        parent_id,
        runtime.new_ap_id,
        &ip,
        observed_peer_ip.as_deref(),
        (&inputs.cpe_expected_ip, CPE_STALE_IP),
        &inputs.cpe_serial,
    );
    if mismatches.is_empty() {
        println!("rust-peer-poll: cpe_serial=matched");
        println!("rust-peer-poll: cpe_parent=new_ap address=read_back");
        println!("rust-peer-poll: PASS");
        Ok(())
    } else {
        println!(
            "rust-peer-poll: FAIL: CPE move readback mismatch: {}",
            mismatches.join(", ")
        );
        Err("CPE move readback failed".into())
    }
}

struct BenchRuntime {
    database: Database,
    service: Service,
    inventory: Inventory,
    gate: Arc<RwLock<()>>,
    new_ap_id: i64,
    cpe_id: i64,
}

async fn seed_runtime(
    root: &tempfile::TempDir,
    inputs: &Inputs,
) -> Result<BenchRuntime, Box<dyn Error>> {
    let db_path = root.path().join("data/manager.db");
    let database = Database::open(&db_path).await?;
    let store = SecretStore::open(
        database.pool().clone(),
        root.path().join("keys"),
        root.path().join("data/manager.db.backups"),
    )
    .await?;
    let recovery_key = store.setup(false).await?;
    sqlx::query("UPDATE recovery_keyring SET verified = 1 WHERE singleton = 1")
        .execute(database.pool())
        .await?;
    drop(recovery_key);

    let ap_secret = secret_payload(&inputs.username, &inputs.password)?;
    let cpe_secret = secret_payload(&inputs.username, &inputs.password)?;
    let ap_version = store.stage_secret("bench-ap", &ap_secret).await?;
    store.verify_secret("bench-ap", ap_version).await?;
    let old_ap_version = store.stage_secret("bench-old-ap", &ap_secret).await?;
    store.verify_secret("bench-old-ap", old_ap_version).await?;
    let cpe_version = store.stage_secret("bench-cpe", &cpe_secret).await?;
    store.verify_secret("bench-cpe", cpe_version).await?;

    sqlx::query("INSERT INTO sites (id, name) VALUES (1, 'rust-peer-poll')")
        .execute(database.pool())
        .await?;
    let old_ap_id = insert_device(
        database.pool(),
        DeviceSeed {
            ip: "192.0.2.254",
            model: "TNA-303X",
            parent_id: 1,
            role: "ap",
            secret_id: "bench-old-ap",
            secret_version: old_ap_version,
            serial: Some("old-ap"),
            fingerprint: Some(&inputs.ap_pin),
        },
    )
    .await?;
    let new_ap_id = insert_device(
        database.pool(),
        DeviceSeed {
            ip: &inputs.ap_ip,
            model: &inputs.ap_model,
            parent_id: 1,
            role: "ap",
            secret_id: "bench-ap",
            secret_version: ap_version,
            serial: Some(&inputs.ap_serial),
            fingerprint: Some(&inputs.ap_pin),
        },
    )
    .await?;
    let cpe_id = insert_device(
        database.pool(),
        DeviceSeed {
            ip: CPE_STALE_IP,
            model: "TNA-303X",
            parent_id: old_ap_id,
            role: "cpe",
            secret_id: "bench-cpe",
            secret_version: cpe_version,
            serial: Some(&inputs.cpe_serial),
            fingerprint: Some(&inputs.cpe_pin),
        },
    )
    .await?;
    sqlx::query("UPDATE devices SET next_poll_at = unixepoch() + 86_400 WHERE id IN (?, ?)")
        .bind(old_ap_id)
        .bind(cpe_id)
        .execute(database.pool())
        .await?;
    sqlx::query("INSERT INTO device_radio_macs (device_id, mac) VALUES (?, ?)")
        .bind(cpe_id)
        .bind(&inputs.cpe_mac)
        .execute(database.pool())
        .await?;

    let service = Service::open(database.pool()).await?;
    let inventory = Inventory::new(store, service.job_revision.clone());
    let gate = Arc::new(RwLock::new(()));
    Ok(BenchRuntime {
        database,
        service,
        inventory,
        gate,
        new_ap_id,
        cpe_id,
    })
}

fn move_readback_mismatches(
    serial: Option<&str>,
    parent_id: Option<i64>,
    new_ap_id: i64,
    ip: &str,
    observed_peer_ip: Option<&str>,
    expected_addresses: (&str, &str),
    expected_serial: &str,
) -> Vec<&'static str> {
    let (expected_ip, stale_ip) = expected_addresses;
    let mut mismatches = Vec::new();
    match serial {
        None => mismatches.push("serial=missing"),
        Some(actual) if actual == expected_serial => {}
        Some(actual) if actual.eq_ignore_ascii_case(expected_serial) => {
            mismatches.push("serial=case");
        }
        Some(actual) if actual.trim() == expected_serial.trim() => mismatches.push("serial=format"),
        Some(_) => mismatches.push("serial=different"),
    }
    match parent_id {
        None => mismatches.push("AP=missing"),
        Some(actual) if actual == new_ap_id => {}
        Some(_) => mismatches.push("AP=different"),
    }
    let actual_address = ip.parse::<IpAddr>().ok();
    let expected_address = expected_ip.parse::<IpAddr>().ok();
    let peer_address = observed_peer_ip.and_then(|value| value.parse::<IpAddr>().ok());
    if observed_peer_ip.is_none() {
        mismatches.push("address=missing_peer");
    } else if expected_address.is_none() || peer_address.is_none() || actual_address.is_none() {
        mismatches.push("address=format");
    } else {
        if peer_address != expected_address {
            mismatches.push("address=peer_different");
        }
        if actual_address == stale_ip.parse::<IpAddr>().ok() {
            mismatches.push("address=stale");
        } else if actual_address != expected_address {
            mismatches.push("address=different");
        }
    }
    if stale_ip.parse::<IpAddr>().is_err() {
        mismatches.push("seed_address=format");
    }
    mismatches
}

fn secret_payload(username: &str, password: &str) -> Result<Zeroizing<Vec<u8>>, Box<dyn Error>> {
    Ok(Zeroizing::new(serde_json::to_vec(&serde_json::json!({
        "username": username,
        "password": password,
    }))?))
}

struct DeviceSeed<'a> {
    ip: &'a str,
    model: &'a str,
    parent_id: i64,
    role: &'a str,
    secret_id: &'a str,
    secret_version: i64,
    serial: Option<&'a str>,
    fingerprint: Option<&'a [u8; 32]>,
}

async fn insert_device(pool: &SqlitePool, device: DeviceSeed<'_>) -> Result<i64, sqlx::Error> {
    let id = sqlx::query_scalar(
        "INSERT INTO devices
            (ip, site_id, vendor, model, role, parent_device_id, secret_id, secret_version,
             verified_serial, pinned_fingerprint, pin_approved_by, pin_approved_at)
         VALUES (?, 1, 'tachyon', ?, ?, ?, ?, ?, ?, ?, 'bench', unixepoch())
         RETURNING id",
    )
    .bind(device.ip)
    .bind(device.model)
    .bind(device.role)
    .bind((device.role == "cpe").then_some(device.parent_id))
    .bind(device.secret_id)
    .bind(device.secret_version)
    .bind(device.serial)
    .bind(device.fingerprint.map(<[u8; 32]>::as_slice))
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// Verify the hEX S twice with each requested login and return its `RouterOS` version.
///
/// # Errors
///
/// Stop on the first failed login, read, or change in identity or version.
pub async fn verify_hex(
    ip: IpAddr,
    pin: crate::read_contract::Fingerprint,
    credential: &crate::read_contract::Credential<'_>,
    key: Option<(&str, russh::keys::PrivateKey)>,
) -> Result<String, crate::read_contract::ReadError> {
    verify_hex_at(
        (ip, crate::transport::Transport::Ssh.port()).into(),
        pin,
        credential,
        key,
    )
    .await
}

async fn verify_hex_at(
    address: std::net::SocketAddr,
    pin: crate::read_contract::Fingerprint,
    credential: &crate::read_contract::Credential<'_>,
    key: Option<(&str, russh::keys::PrivateKey)>,
) -> Result<String, crate::read_contract::ReadError> {
    use crate::read_contract::{ExpectedIdentity, ReadError, Role, Target};
    use crate::ssh::{Login, connect_with};

    let mut expected = ExpectedIdentity {
        model: "E60iUGS".into(),
        role: Role::Router,
        verified_serial: None,
    };
    let mut version = String::new();
    let mut baseline = None;
    let mut export_digest = None;
    let key = key.map(|(user, key)| (user, Arc::new(key)));
    for _ in 0..2 {
        let password = Login::Password(credential);
        let public_key = key
            .as_ref()
            .map(|(user, key)| Login::Key(user, Arc::clone(key)));
        for login in std::iter::once(password).chain(public_key) {
            let target = Target {
                address,
                approved_pin: Some(pin),
                expected: &expected,
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(15),
            };
            let mut session = connect_with(&target, login).await?;
            let identity = crate::mikrotik::session_identity(&target, &mut session).await?;
            if expected.verified_serial.is_some() && identity.firmware != version {
                return Err(ReadError::IdentityMismatch);
            }
            let (facts, free) = crate::mikrotik::hex_baseline(&mut session).await?;
            let export = crate::mikrotik::export::capture(&mut session, &identity.firmware).await?;
            if export_digest
                .replace(export.digest)
                .is_some_and(|old| old != export.digest)
            {
                return Err(ReadError::IdentityMismatch);
            }
            if baseline.as_ref().is_some_and(|previous| *previous != facts) {
                return Err(ReadError::IdentityMismatch);
            }
            if baseline.is_none() {
                println!(
                    "RouterBOOT {} bundled {} auto-upgrade {} packages {} running VLAN 12 interfaces {} free {free}",
                    facts.boot, facts.bundled, facts.auto_upgrade, facts.packages, facts.vlan12
                );
                baseline = Some(facts);
            }
            expected.verified_serial = Some(identity.serial);
            version = identity.firmware;
        }
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use zeroize::Zeroizing;

    use super::{
        Inputs, expected_ap_model, move_readback_mismatches, read_access_file, read_inputs_from,
        seed_runtime,
    };

    #[tokio::test]
    async fn hex_verifies_both_credentials_without_password_fallback() {
        use crate::{read_contract::Credential, ssh::tests::Fake};
        use russh::keys::{PrivateKey, ssh_key::private::Ed25519Keypair};
        use std::sync::atomic::Ordering;
        let credential = Credential {
            username: "fixture",
            password: "fixture",
        };
        for (user, allowed) in [("fixture-key", true), ("unexpected", false)] {
            let fake = Fake::hex_s();
            let (addr, pin) = fake.serve("SSH-2.0-ROSSSH").await;
            let key = PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32]));
            let result = super::verify_hex_at(addr, pin, &credential, Some((user, key))).await;
            assert_eq!(result.is_ok(), allowed);
            let attempts = if allowed { 2 } else { 1 };
            assert_eq!(fake.logins.load(Ordering::Relaxed), attempts);
            assert_eq!(fake.key_logins.load(Ordering::Relaxed), attempts);
        }
    }

    #[tokio::test]
    async fn hex_requires_trust_and_two_fresh_logins() {
        use crate::{read_contract::Credential, ssh::tests::Fake};
        use std::sync::atomic::Ordering;
        let fake = Fake::hex_s();
        let (addr, pin) = fake.serve("SSH-2.0-ROSSSH").await;
        let credential = Credential {
            username: "fixture",
            password: "fixture",
        };
        let mut wrong = pin;
        wrong[0] ^= 1;
        assert!(
            super::verify_hex_at(addr, wrong, &credential, None)
                .await
                .is_err()
        );
        assert_eq!(fake.logins.load(Ordering::Relaxed), 0);
        assert_eq!(
            super::verify_hex_at(addr, pin, &credential, None)
                .await
                .as_deref()
                .ok(),
            Some("7.20.8")
        );
        assert_eq!(fake.logins.load(Ordering::Relaxed), 2);
        let chr = Fake::routeros_v7();
        let (addr, pin) = chr.serve("SSH-2.0-ROSSSH").await;
        assert!(
            super::verify_hex_at(addr, pin, &credential, None)
                .await
                .is_err()
        );
        assert_eq!(chr.logins.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn seeded_ap_is_due_for_the_single_bench_poll() {
        let directory = tempfile::tempdir().unwrap();
        let inputs = Inputs {
            ap_ip: "192.0.2.21".to_owned(),
            ap_model: "TNA-303X".to_owned(),
            ap_serial: "bench-ap-serial".to_owned(),
            ap_pin: [0xaa; 32],
            cpe_expected_ip: "192.0.2.22".to_owned(),
            cpe_serial: "bench-cpe-serial".to_owned(),
            cpe_mac: "02:00:00:00:00:22".to_owned(),
            cpe_pin: [0xbb; 32],
            username: Zeroizing::new("bench-user".to_owned()),
            password: Zeroizing::new("bench-password".to_owned()),
        };
        let runtime = seed_runtime(&directory, &inputs).await.unwrap();
        let due = runtime.inventory.due_polls(0).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, runtime.new_ap_id);
        let seeded_ip: String = sqlx::query_scalar("SELECT ip FROM devices WHERE id = ?")
            .bind(runtime.cpe_id)
            .fetch_one(runtime.database.pool())
            .await
            .unwrap();
        assert_eq!(seeded_ip, "198.51.100.22");
    }

    #[test]
    fn dry_run_inputs_validate_files_without_opening_a_device() {
        let directory = tempfile::tempdir().unwrap();
        let manager = directory.path().join("manager-access");
        fs::write(
            &manager,
            "Manager URL: https://sixtyops-dev.infra.treehouse.mn\nManager password: fake-manager-password\n",
        )
        .unwrap();
        let ap = directory.path().join("ap-access");
        fs::write(
            &ap,
            format!(
                "AP IP: 192.0.2.21\nAP serial: bench-ap-serial\nAP certificate SHA256: {}\nShared device username: bench-user\nShared device password: fake-device-password\n303X SM IP: 192.0.2.22\n303X SM serial: bench-cpe-serial\n303X SM MAC: 02:00:00:00:00:22\n303X SM certificate SHA256: {}\n",
                "a".repeat(64),
                "b".repeat(64),
            ),
        )
        .unwrap();
        let inputs =
            read_inputs_from(&manager, &ap, expected_ap_model(Some("TNA-303X")).unwrap()).unwrap();
        assert_eq!(inputs.ap_ip, "192.0.2.21");
        assert_eq!(inputs.ap_model, "TNA-303X");
        assert_eq!(inputs.cpe_expected_ip, "192.0.2.22");
        assert_eq!(inputs.cpe_serial, "bench-cpe-serial");
        assert_eq!(inputs.cpe_mac, "02:00:00:00:00:22");
    }

    #[test]
    fn expected_ap_model_requires_a_short_ascii_token() {
        assert_eq!(
            expected_ap_model(None).unwrap_err().to_string(),
            "rust-peer-poll: SIXTYOPS_BENCH_AP_MODEL is required"
        );
        assert_eq!(
            expected_ap_model(Some("")).unwrap_err().to_string(),
            "rust-peer-poll: SIXTYOPS_BENCH_AP_MODEL is required"
        );
        let too_long = "a".repeat(33);
        for model in ["TNA 303X", "TNA_303X", "TNA-303Xé", too_long.as_str()] {
            assert!(expected_ap_model(Some(model)).is_err());
        }
        assert_eq!(expected_ap_model(Some("TNA-303X")).unwrap(), "TNA-303X");
    }

    #[test]
    fn access_file_accepts_shared_wrapper_format() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("synthetic-access");
        fs::write(
            &path,
            "# comment\r\nManager URL: https://example.invalid\r\nAP owner reservation:\r\n",
        )
        .unwrap();
        let fields = read_access_file(&path).unwrap();
        assert_eq!(
            fields.get("Manager URL").unwrap().as_str(),
            "https://example.invalid"
        );
        assert_eq!(fields.get("AP owner reservation").unwrap().as_str(), "");
    }

    #[test]
    fn access_file_errors_name_only_the_rule_and_line() {
        let directory = tempfile::tempdir().unwrap();
        for (contents, expected) in [
            ("safe synthetic value", "line 1 must contain ':'"),
            (": value", "line 1 has an empty key"),
            ("safe key: one\nsafe key: two", "line 2 has a duplicate key"),
        ] {
            let path = directory.path().join("synthetic-access");
            fs::write(&path, contents).unwrap();
            let error = read_access_file(&path).unwrap_err().to_string();
            assert!(error.contains(expected));
            assert!(!error.contains("safe synthetic value"));
            assert!(!error.contains("one"));
        }
    }

    #[test]
    fn pass_requires_row_address_to_match_observed_peer_and_differ_from_seed() {
        assert_eq!(
            move_readback_mismatches(
                Some("cpe-serial"),
                Some(2),
                2,
                "192.0.2.10",
                Some("192.0.2.10"),
                ("192.0.2.10", "198.51.100.22"),
                "cpe-serial",
            ),
            Vec::<&str>::new()
        );
        assert_eq!(
            move_readback_mismatches(
                Some("cpe-serial"),
                Some(2),
                2,
                "198.51.100.22",
                Some("192.0.2.10"),
                ("192.0.2.10", "198.51.100.22"),
                "cpe-serial",
            ),
            ["address=stale"]
        );
        assert_eq!(
            move_readback_mismatches(
                Some("cpe-serial"),
                Some(2),
                2,
                "192.0.2.10",
                None,
                ("192.0.2.10", "198.51.100.22"),
                "cpe-serial",
            ),
            ["address=missing_peer"]
        );
        assert_eq!(
            move_readback_mismatches(
                Some("wrong-serial"),
                Some(2),
                2,
                "192.0.2.44",
                Some("192.0.2.44"),
                ("192.0.2.44", "198.51.100.22"),
                "cpe-serial",
            ),
            ["serial=different"]
        );
        assert_eq!(
            move_readback_mismatches(
                Some("cpe-serial"),
                Some(1),
                2,
                "192.0.2.44",
                Some("192.0.2.44"),
                ("192.0.2.44", "198.51.100.22"),
                "cpe-serial",
            ),
            ["AP=different"]
        );
        assert_eq!(
            move_readback_mismatches(
                Some("cpe-serial"),
                Some(2),
                2,
                "192.0.2.10",
                Some("192.0.2.44"),
                ("192.0.2.10", "198.51.100.22"),
                "cpe-serial",
            ),
            ["address=peer_different"]
        );
        assert_eq!(
            move_readback_mismatches(
                Some("cpe-serial"),
                Some(2),
                2,
                "not-an-ip",
                Some("192.0.2.44"),
                ("192.0.2.44", "198.51.100.22"),
                "cpe-serial",
            ),
            ["address=format"]
        );
    }

    #[test]
    fn readback_classifies_serial_case_and_normalizes_ip_format() {
        assert_eq!(
            move_readback_mismatches(
                Some("CPE-SERIAL"),
                Some(2),
                2,
                "2001:0db8::1",
                Some("2001:db8:0:0:0:0:0:1"),
                ("2001:db8::1", "2001:db8::2"),
                "cpe-serial",
            ),
            ["serial=case"]
        );
    }
}
