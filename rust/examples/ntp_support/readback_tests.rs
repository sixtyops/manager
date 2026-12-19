use super::*;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    os::unix::fs::OpenOptionsExt,
    process::Command as ProcessCommand,
    sync::{Arc, Mutex},
};

use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use tokio::{net::TcpListener, task::JoinSet};

const FIRMWARE: &str = "1.15.2 rev 55273";
const NORMALIZED_FIRMWARE: &str = "1.15.2.55273";
const SERIAL: &str = "FAKE-TACHYON-NTP";
const BASELINE: &str = "time.old.example";
const DESIRED: &str = "time.new.example";

struct FakeAp {
    document: Value,
    posts: Vec<String>,
    failed_reads: usize,
    block_reads: bool,
    failed_dry_run_reply: Option<&'static str>,
}

#[tokio::test]
async fn timed_out_dry_run_with_revision_firmware_verifies_without_retry() -> Result<(), Error> {
    exercise_bench(false, FIRMWARE).await
}

#[tokio::test]
async fn exhausted_readback_with_normalized_firmware_leaves_attempt_open_for_resume()
-> Result<(), Error> {
    exercise_bench(true, NORMALIZED_FIRMWARE).await
}

async fn exercise_bench(block_reads: bool, firmware: &str) -> Result<(), Error> {
    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let (tls, pin) = tls_config(&home)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut input = fixture_input(&home, listener.local_addr()?, pin)?;
    input.firmware = firmware.into();
    let mut document: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/tachyon/management_zone_dhcp.json"
    ))?;
    document["system"] = json!({"users": [{"username": "fixture-user"}]});
    document["services"] = json!({"snmp": {"enabled": false}, "ntp": {"servers": [BASELINE]}});
    let ap = Arc::new(Mutex::new(FakeAp {
        document,
        posts: Vec::new(),
        failed_reads: 0,
        block_reads,
        failed_dry_run_reply: None,
    }));
    let mut server = JoinSet::new();
    server.spawn(serve_fake(listener, tls, Arc::clone(&ap)));

    let progress = Progress::new();
    let result = run(&mut input, Command::RecoverTo, &progress).await;
    assert_eq!(input.firmware, NORMALIZED_FIRMWARE);
    let plan: Plan = serde_json::from_reader(File::open(input.workspace.join("plan.json"))?)?;
    let database =
        bootstrap::storage::Database::open(&input.workspace.join("data/manager.db")).await?;
    let attempt = async || -> Result<Value, Error> {
        let status = executor::status(database.pool(), plan.write).await?;
        let status = status.ok_or_else(|| io::Error::other("Missing fixture job"))?;
        Ok(status.0["attempt"].clone())
    };
    let pending = attempt().await?;
    if block_reads {
        let error = result.unwrap_err();
        let message = progress.failure_message(error.as_ref());
        assert!(
            message.contains("verify dry run readback (InvalidResponse)"),
            "{message}"
        );
        assert!(progress.resume_available.get());
        assert_eq!(pending["state"], "recovery_pending");
        assert_eq!(ap.lock().unwrap().failed_reads, 3);
    } else {
        result?;
        assert_eq!(pending["state"], "succeeded");
        assert_eq!(ap.lock().unwrap().failed_reads, 1);
    }
    ap.lock().unwrap().block_reads = false;

    for mismatch in ["1.15.2 rev 55274", "1.15.2.55274", "1.15.2 rev 055273", ""] {
        input.firmware = mismatch.into();
        let progress = Progress::new();
        let error = run(&mut input, Command::Resume, &progress)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("input differs from the saved bench plan")
        );
        assert_eq!(ap.lock().unwrap().posts, ["/cgi.lua/config?dry_run=true"]);
        assert_eq!(attempt().await?, pending);
    }
    input.firmware = if firmware == FIRMWARE {
        NORMALIZED_FIRMWARE.into()
    } else {
        FIRMWARE.into()
    };
    run(&mut input, Command::Resume, &Progress::new()).await?;
    let resolved = attempt().await?;
    assert_eq!(resolved["id"], pending["id"]);
    assert_eq!(resolved["state"], "succeeded");
    assert_eq!(ap.lock().unwrap().posts, ["/cgi.lua/config?dry_run=true"]);
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn applied_dry_run_with_unparseable_reply_records_success_without_retry() -> Result<(), Error>
{
    exercise_applied_dry_run_failure("200 OK", "not-json").await
}

#[tokio::test]
async fn applied_dry_run_with_503_records_success_without_retry() -> Result<(), Error> {
    exercise_applied_dry_run_failure("503 Service Unavailable", "{}").await
}

async fn exercise_applied_dry_run_failure(
    status: &'static str,
    reply: &'static str,
) -> Result<(), Error> {
    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let (tls, pin) = tls_config(&home)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut input = fixture_input(&home, listener.local_addr()?, pin)?;
    let mut document: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/tachyon/management_zone_dhcp.json"
    ))?;
    document["system"] = json!({"users": [{"username": "fixture-user"}]});
    document["services"] = json!({"snmp": {"enabled": false}, "ntp": {"servers": [BASELINE]}});
    let ap = Arc::new(Mutex::new(FakeAp {
        document,
        posts: Vec::new(),
        failed_reads: 0,
        block_reads: false,
        failed_dry_run_reply: Some(status),
    }));
    // The reply body is fixed by the selected variant in fake_response.
    let _ = reply;
    let mut server = JoinSet::new();
    server.spawn(serve_fake(listener, tls, Arc::clone(&ap)));
    run(&mut input, Command::RecoverTo, &Progress::new()).await?;
    let plan: Plan = serde_json::from_reader(File::open(input.workspace.join("plan.json"))?)?;
    let database =
        bootstrap::storage::Database::open(&input.workspace.join("data/manager.db")).await?;
    let status = executor::status(database.pool(), plan.write)
        .await?
        .ok_or_else(|| io::Error::other("Missing fixture job"))?;
    assert_eq!(status.0["attempt"]["state"], "succeeded");
    assert_eq!(ap.lock().unwrap().posts, ["/cgi.lua/config?dry_run=true"]);
    server.shutdown().await;
    Ok(())
}

fn fixture_input(home: &Path, address: SocketAddr, pin: Fingerprint) -> Result<Input, Error> {
    let access_file = home.join("reservation");
    let mut reservation = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&access_file)?;
    let ip = address.ip();
    writeln!(
        reservation,
        "AP IP: {ip}\nAP serial: {SERIAL}\nAP owner reservation: {ip} {SERIAL} ntp-test"
    )?;
    let hour = jiff::Timestamp::now().in_tz("UTC")?.hour();
    Ok(Input {
        run_name: "ntp-test".into(),
        access_file,
        workspace: home.join("workspace"),
        address,
        pin,
        model: "TNA-301".into(),
        firmware: FIRMWARE.into(),
        serial: SERIAL.into(),
        username: Zeroizing::new("fixture-user".into()),
        password: Zeroizing::new("fixture-device-password".into()),
        manager_password: Zeroizing::new("fixture-manager-password".into()),
        server: DESIRED.into(),
        start_hour: (hour - 1).rem_euclid(24),
        end_hour: (hour + 2).rem_euclid(24),
    })
}

#[expect(deprecated, reason = "Use the same TLS provider as the pinned reader")]
fn tls_config(home: &Path) -> Result<(Arc<ServerConfig>, Fingerprint), Error> {
    let output = ProcessCommand::new("openssl")
        .current_dir(home)
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=Fake Tachyon",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-keyout",
            "ap.key",
            "-out",
            "ap.crt",
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("OpenSSL did not create the fake AP certificate").into());
    }
    let cert = CertificateDer::from_pem_file(home.join("ap.crt"))?;
    let key = PrivateKeyDer::from_pem_file(home.join("ap.key"))?;
    let pin = Sha256::digest(cert.as_ref()).into();
    let tls =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)?;
    Ok((Arc::new(tls), pin))
}

async fn serve_fake(listener: TcpListener, tls: Arc<ServerConfig>, ap: Arc<Mutex<FakeAp>>) {
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((socket, _)) = accepted else { break };
                let tls = Arc::clone(&tls);
                let ap = Arc::clone(&ap);
                requests.spawn_blocking(move || {
                    let _ = reply_to_fake(socket.into_std()?, tls, &ap);
                    Ok::<_, io::Error>(())
                });
            }
            _ = requests.join_next(), if !requests.is_empty() => {}
        }
    }
}

fn reply_to_fake(
    socket: TcpStream,
    tls: Arc<ServerConfig>,
    ap: &Mutex<FakeAp>,
) -> Result<(), Error> {
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    socket.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut stream = BufReader::new(StreamOwned::new(ServerConnection::new(tls)?, socket));
    let mut request = String::new();
    stream.read_line(&mut request)?;
    let mut content_length = 0;
    loop {
        let mut header = String::new();
        if stream.read_line(&mut header)? == 0 || header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse()?;
        }
    }
    let mut body = vec![0; content_length];
    stream.read_exact(&mut body)?;
    let (method, path) = request
        .split_once(' ')
        .and_then(|(method, rest)| rest.split_once(' ').map(|(path, _)| (method, path)))
        .ok_or_else(|| io::Error::other("Missing fake AP request line"))?;
    let (status, reply) = fake_response(ap, method, path, &body)?;
    let output = stream.get_mut();
    write!(
        output,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nSet-Cookie: token=fixture\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )?;
    output.flush()?;
    Ok(())
}

fn fake_response(
    ap: &Mutex<FakeAp>,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(&'static str, String), Error> {
    let reply = match (method, path) {
        ("POST", "/cgi.lua/login") => json!({}),
        ("GET", "/cgi.lua/status?type=system") => {
            json!({"system": {"model": "TNA-301", "serial": SERIAL, "version": {"firmux": FIRMWARE}}})
        }
        ("GET", "/cgi.lua/status?type=wireless,zones") => {
            json!({"wireless": {"vaps": [{"operationMode": "ap"}]}})
        }
        ("GET", "/cgi.lua/config") => {
            let mut ap = ap.lock().unwrap();
            if !ap.posts.is_empty() && (ap.block_reads || ap.failed_reads == 0) {
                ap.failed_reads += 1;
                return Ok(("503 Service Unavailable", "{}".into()));
            }
            ap.document.clone()
        }
        ("POST", "/cgi.lua/config" | "/cgi.lua/config?dry_run=true") => {
            let is_dry_run = path.ends_with("dry_run=true");
            let failed_reply = ap.lock().unwrap().failed_dry_run_reply.take();
            {
                let mut ap = ap.lock().unwrap();
                ap.posts.push(path.into());
                ap.document = serde_json::from_slice(body)?;
            }
            if is_dry_run && let Some(status) = failed_reply {
                return Ok((
                    status,
                    if status == "200 OK" { "not-json" } else { "{}" }.into(),
                ));
            }
            std::thread::sleep(Duration::from_secs(12));
            json!({"success": true})
        }
        _ => return Ok(("404 Not Found", "{}".into())),
    };
    Ok(("200 OK", reply.to_string()))
}
