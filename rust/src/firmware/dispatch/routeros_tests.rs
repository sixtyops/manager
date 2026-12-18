//! Fake `RouterOS` router over SSH and SFTP for the firmware dispatch path.

use std::{
    collections::HashMap,
    future::ready,
    net::Ipv4Addr,
    sync::{Arc, Mutex as Shared},
};

use russh::{
    Channel, ChannelId, SshId,
    keys::{PrivateKey, ssh_key::private::Ed25519Keypair},
    server::{self, Auth, ChannelOpenHandle, Msg},
};
use russh_sftp::protocol::{
    Attrs, Data, FileAttributes, Handle, OpenFlags, SftpHandle, SftpString, Status, StatusCode,
    Version,
};
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, time::Instant};

use crate::{
    bootstrap::storage::Database,
    read_contract::{ReadOutcome, Role},
    recovery::SecretStore,
};

use super::{
    activate::activate_attempt, preupdate::Snapshot, stage::stage_attempt, vendor::Protocol, *,
};

const STARTING: &str = "7.20.8";
const TARGET: &str = "7.21.5";
const PACKAGE: &str = "routeros-7.21.5-arm64.npk";
const IMAGE: &[u8] = b"routeros package fixture";
/// Three days of uptime before the reboot.
const UPTIME: u64 = 259_200;

fn lock<T>(shared: &Shared<T>) -> std::sync::MutexGuard<'_, T> {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    Architecture,
    SameRelease,
    NoUptimeDrop,
    Corrupt,
    Drift,
}

struct Router {
    running: &'static str,
    architecture: &'static str,
    uptime: u64,
    files: HashMap<String, Vec<u8>>,
    writes: Vec<String>,
    fault: Fault,
    rebooted: bool,
    down_until: Option<Instant>,
    logins: usize,
}

#[derive(Clone)]
struct Fake {
    router: Arc<Shared<Router>>,
    channels: Arc<Shared<HashMap<ChannelId, Channel<Msg>>>>,
}

fn clock(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let time = format!(
        "{:02}:{:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    );
    if days == 0 {
        time
    } else {
        format!("{days}d{time}")
    }
}

impl Router {
    fn reply(&mut self, command: &str) -> Option<String> {
        let marker = |prefix: &str| {
            command
                .strip_prefix(prefix)
                .and_then(|s| s.strip_suffix('"'))
                .map(str::to_owned)
        };
        let header = format!("# 2026-12-17 by RouterOS {}\r\n", self.running);
        if let Some(end) = marker("/export terse; :put \"") {
            return Some(format!(
                "{header}/interface vlan add vlan-id=12 comment=private-marker\r\n/ip address add address=192.0.2.1/24 interface=ether1\r\n{end}\r\n"
            ));
        }
        if let Some(end) = marker("/interface export terse; :put \"") {
            let vlan = if self.fault == Fault::Drift && self.rebooted {
                13
            } else {
                12
            };
            return Some(format!(
                "{header}/interface vlan add vlan-id={vlan} comment=private-marker\r\n{end}\r\n"
            ));
        }
        if command.starts_with(":put [/system resource get architecture-name]") {
            let file = command.rsplit_once("name=\"")?.1.strip_suffix('"')?;
            self.uptime += 1;
            let on_disk = self.files.keys().filter(|n| n.contains("npk")).count();
            let staged = usize::from(self.files.contains_key(file));
            return Some(format!(
                "{}\r\n100000000\r\n{}\r\n1\r\n{}\r\n{on_disk}\r\n{staged}\r\n",
                self.architecture,
                clock(self.uptime),
                self.running
            ));
        }
        Some(match command {
            "/system resource print" => format!(
                "version: {} (stable)\r\narchitecture-name: {}\r\nboard-name: CHR\r\nplatform: MikroTik\r\n",
                self.running, self.architecture
            ),
            "/system license print" => "system-id: FixtureSSH\r\nlevel: free\r\n".into(),
            "/interface ethernet print terse without-paging" => {
                "0 R name=ether1 mac-address=02:00:00:00:00:AA\r\n".into()
            }
            "/ip neighbor print terse without-paging" => String::new(),
            _ => return None,
        })
    }

    fn reboot(&mut self) {
        self.writes.push("reboot".into());
        self.rebooted = true;
        let installed = self.files.drain().any(|(name, bytes)| {
            name == PACKAGE && Sha256::digest(&bytes).as_slice() == Sha256::digest(IMAGE).as_slice()
        });
        if installed && self.fault != Fault::SameRelease {
            self.running = TARGET;
        }
        if self.fault != Fault::NoUptimeDrop {
            self.uptime = 4;
        }
        self.down_until = Some(Instant::now() + std::time::Duration::from_millis(300));
    }
}

impl server::Handler for Fake {
    type Error = russh::Error;

    fn auth_password(
        &mut self,
        _: &str,
        _: &str,
    ) -> impl Future<Output = Result<Auth, Self::Error>> {
        lock(&self.router).logins += 1;
        ready(Ok(Auth::Accept))
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        lock(&self.channels).insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    fn exec_request(
        &mut self,
        channel: ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> impl Future<Output = Result<(), Self::Error>> {
        lock(&self.channels).remove(&channel);
        let command = String::from_utf8_lossy(command).into_owned();
        let mut router = lock(&self.router);
        let result = (|| {
            if command == "/system reboot" {
                router.reboot();
                session.channel_success(channel)?;
                return session.close(channel);
            }
            match router.reply(&command) {
                Some(body) => {
                    session.channel_success(channel)?;
                    session.data(channel, body.into_bytes())?;
                    session.exit_status_request(channel, 0)?;
                }
                None => session.channel_failure(channel)?,
            }
            session.eof(channel)?;
            session.close(channel)
        })();
        ready(result)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "The SFTP server runs in its own task"
    )]
    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let Some(stream) = lock(&self.channels)
            .remove(&channel)
            .filter(|_| name == "sftp")
        else {
            return session.channel_failure(channel);
        };
        session.channel_success(channel)?;
        let files = Files {
            router: Arc::clone(&self.router),
        };
        tokio::spawn(russh_sftp::server::run(stream.into_stream(), files));
        Ok(())
    }
}

struct Files {
    router: Arc<Shared<Router>>,
}

fn name(handle: &SftpHandle) -> String {
    String::from_utf8_lossy(handle.as_bytes()).into_owned()
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".into(),
        language_tag: "en-US".into(),
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "The fake router answers synchronously"
)]
impl russh_sftp::server::Handler for Files {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _: u32, _: HashMap<String, String>) -> Result<Version, StatusCode> {
        Ok(Version::new())
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        let file = String::from_utf8_lossy(filename.as_ref()).into_owned();
        let mut router = lock(&self.router);
        if flags.contains(OpenFlags::WRITE) {
            if router.files.contains_key(&file) {
                return Err(StatusCode::Failure);
            }
            router.writes.push(format!("upload {file}"));
            router.files.insert(file.clone(), Vec::new());
        } else if !router.files.contains_key(&file) {
            return Err(StatusCode::NoSuchFile);
        }
        Ok(Handle {
            id,
            handle: file.into(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        mut data: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        let mut router = lock(&self.router);
        if router.fault == Fault::Corrupt && offset == 0 {
            data[0] ^= 1;
        }
        let file = router
            .files
            .get_mut(&name(&handle))
            .ok_or(StatusCode::NoSuchFile)?;
        let start = usize::try_from(offset).map_err(|_| StatusCode::Failure)?;
        file.resize(file.len().max(start + data.len()), 0);
        file[start..start + data.len()].copy_from_slice(&data);
        Ok(ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, StatusCode> {
        let router = lock(&self.router);
        let file = router
            .files
            .get(&name(&handle))
            .ok_or(StatusCode::NoSuchFile)?;
        let start = usize::try_from(offset).map_err(|_| StatusCode::Failure)?;
        if start >= file.len() {
            return Err(StatusCode::Eof);
        }
        let end = file.len().min(start + len as usize);
        Ok(Data {
            id,
            data: file[start..end].to_vec(),
        })
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, StatusCode> {
        let size = lock(&self.router)
            .files
            .get(&name(&handle))
            .map(|file| file.len() as u64);
        let mut attrs = FileAttributes::empty();
        attrs.size = size;
        Ok(Attrs { id, attrs })
    }

    async fn close(&mut self, id: u32, _: SftpHandle) -> Result<Status, StatusCode> {
        Ok(ok(id))
    }
}

impl Fake {
    async fn serve(fault: Fault) -> (Self, SocketAddr, Fingerprint) {
        let fake = Self {
            router: Arc::new(Shared::new(Router {
                running: STARTING,
                architecture: if fault == Fault::Architecture {
                    "arm"
                } else {
                    "arm64"
                },
                uptime: UPTIME,
                files: HashMap::new(),
                writes: Vec::new(),
                fault,
                rebooted: false,
                down_until: None,
                logins: 0,
            })),
            channels: Arc::default(),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut seed = [0; 32];
        getrandom::fill(&mut seed).unwrap();
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
        let pin = Sha256::digest(key.public_key().to_bytes().unwrap()).into();
        let config = Arc::new(server::Config {
            server_id: SshId::Standard("SSH-2.0-ROSSSH".into()),
            keys: vec![key],
            auth_rejection_time: std::time::Duration::ZERO,
            ..server::Config::default()
        });
        let served = fake.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // Drop sessions while the router reboots.
                if lock(&served.router)
                    .down_until
                    .is_some_and(|until| Instant::now() < until)
                {
                    continue;
                }
                let handler = Self {
                    router: Arc::clone(&served.router),
                    channels: Arc::default(),
                };
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    if let Ok(session) = server::run_stream(config, stream, handler).await {
                        let _ = session.await;
                    }
                });
            }
        });
        (fake, address, pin)
    }

    fn writes(&self) -> Vec<String> {
        lock(&self.router).writes.clone()
    }
}

async fn store(dev_bench: bool) -> (tempfile::TempDir, Store, i64) {
    let root = tempfile::tempdir().unwrap();
    let db_path = root.path().join("data/manager.db");
    let database = Database::open(&db_path).await.unwrap();
    let recovery = SecretStore::open(
        database.pool().clone(),
        root.path().join("keys"),
        root.path().join("backups"),
    )
    .await
    .unwrap();
    let key = recovery.setup(false).await.unwrap();
    recovery.verify(&key, &Admin::for_test()).await.unwrap();
    let version = recovery
        .stage_secret(
            "routeros",
            br#"{"username":"fixture","password":"fixture"}"#,
        )
        .await
        .unwrap();
    recovery.verify_secret("routeros", version).await.unwrap();
    let store = Store::open(recovery, &db_path)
        .await
        .unwrap()
        .with_dev_firmware_bench(dev_bench);
    let grant = sqlx::raw_sql(
        "INSERT INTO sites(id,name) VALUES (1,'lab');
         INSERT INTO devices(id,site_id,ip,vendor,model,role,verified_serial,pinned_fingerprint,
            pin_approved_at,firmware_version,pin_transport,secret_id,secret_version)
            VALUES (1,1,'127.0.0.1','mikrotik','CHR','router','chr:FixtureSSH',zeroblob(32),
            unixepoch(),'7.20.8','ssh','routeros',1);
         INSERT INTO users(id,username,password_hash,role) VALUES (9,'boss','','admin');
         INSERT INTO hardware_keys(id,user_id,credential_id,public_key_sec1,label,hardware_attested,dev_bench_key)
            VALUES (1,9,x'01',x'02','bench',0,1),(2,9,x'03',x'04','yubikey',1,0);
         INSERT INTO armed_grants(id,plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at,consumed_at)
            VALUES (1,'plan','fixture',1,9,1,unixepoch(),unixepoch()+7200,unixepoch()),
                   (2,'plan','fixture',2,9,1,unixepoch(),unixepoch()+7200,unixepoch());",
    )
    .execute(&store.database)
    .await
    .map(|_| 1)
    .unwrap();
    (root, store, grant)
}

fn context(address: SocketAddr, pin: Fingerprint) -> Context {
    Context {
        address,
        pin,
        vendor: "mikrotik".into(),
        expected: ExpectedIdentity {
            model: "CHR".into(),
            role: Role::Router,
            verified_serial: Some("chr:FixtureSSH".into()),
        },
        secret: DeviceSecret {
            username: Zeroizing::new("fixture".into()),
            password: Zeroizing::new("fixture".into()),
        },
        secret_id: "routeros".into(),
        secret_version: 1,
    }
}

struct Run {
    attempt: Attempt,
    writes: Vec<String>,
    snapshots: Vec<Vec<u8>>,
    running: &'static str,
}

async fn upgrade(fault: Fault, stopped: bool) -> Run {
    let (fake, address, pin) = Fake::serve(fault).await;
    let (root, store, grant_id) = store(true).await;
    let path = root.path().join("image");
    tokio::fs::write(&path, IMAGE).await.unwrap();
    let digest = super::super::hex_digest(Sha256::new_with_prefix(IMAGE));
    sqlx::query("INSERT INTO firmware_artifacts(sha256,filename,size) VALUES (?,?,?)")
        .bind(&digest)
        .bind(PACKAGE)
        .bind(i64::try_from(IMAGE.len()).unwrap())
        .execute(&store.database)
        .await
        .unwrap();
    sqlx::query("INSERT INTO firmware_approvals(sha256,vendor,model,running_version,target_version) VALUES (?,'mikrotik','CHR',?,?)")
        .bind(&digest).bind(STARTING).bind(TARGET)
        .execute(&store.database).await.unwrap();
    sqlx::query("INSERT INTO firmware_attempts(id,device_id,artifact_sha256,model,starting_version,target_version,state,grant_id)
        VALUES (1,1,?,'CHR',?,?,'eligible',?)")
        .bind(&digest).bind(STARTING).bind(TARGET).bind(grant_id)
        .execute(&store.database).await.unwrap();
    let context = context(address, pin);
    let (fresh, _) = context.read_vendor(DEVICE_TIMEOUT).await.unwrap();
    let ReadOutcome::Verified { identity, .. } = &fresh else {
        unreachable!()
    };
    let protocol = context
        .protocol(identity, TARGET, &digest, store.dev_firmware_bench)
        .unwrap();
    let (protocol, backup) = Snapshot::capture(&context, protocol).await.unwrap();
    let mut tx = store.database.begin().await.unwrap();
    preupdate::check_grant(&mut tx, &store, &context, grant_id)
        .await
        .unwrap();
    backup
        .save(&store, &mut tx, 1, Timestamp::now().as_millisecond())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(fake.writes(), Vec::<String>::new());
    if stopped {
        sqlx::query("UPDATE config_stop SET stopped_at=unixepoch(),actor='fixture',reason='test stop' WHERE singleton=1")
            .execute(&store.database)
            .await
            .unwrap();
    }
    let dispatch = Dispatch {
        protocol,
        database: store.database.clone(),
        filename: PACKAGE.into(),
        gate: WriteGate {
            plan_digest: "plan".into(),
            window_key: "fixture".into(),
            rollout_id: None,
            grant_id,
            weather: crate::weather::Guard::default(),
            weather_hold: std::sync::OnceLock::new(),
            start_utc_ms: None,
            cutoff_utc_ms: None,
        },
        context,
        stage_started: AtomicBool::new(false),
        pre_update_uptime: Mutex::new(None),
        reconnect_trust: Mutex::default(),
    };
    let mut attempt = Attempt::load(&store.database, 1).await.unwrap();
    if stage_attempt(
        &store.database,
        &mut attempt,
        Some(&fresh),
        Timestamp::now(),
        &path,
        4096,
        &dispatch,
    )
    .await
    .is_ok()
    {
        let _ = activate_attempt(&store.database, &mut attempt, Timestamp::now(), &dispatch).await;
    }
    let snapshots = sqlx::query_scalar("SELECT ciphertext FROM config_snapshots WHERE device_id=1")
        .fetch_all(&store.database)
        .await
        .unwrap();
    let running = lock(&fake.router).running;
    Run {
        attempt: Attempt::load(&store.database, 1).await.unwrap(),
        writes: fake.writes(),
        snapshots,
        running,
    }
}

fn uploaded_and_rebooted() -> Vec<String> {
    vec![format!("upload {PACKAGE}"), "reboot".into()]
}

#[tokio::test]
async fn routeros_backs_up_uploads_reboots_and_verifies() {
    let run = upgrade(Fault::None, false).await;
    assert_eq!(run.attempt.state, AttemptState::Succeeded);
    assert_eq!(run.writes, uploaded_and_rebooted());
    assert_eq!(run.running, TARGET);
    // One encrypted pre-update export. The plain export never reaches storage.
    assert_eq!(run.snapshots.len(), 1);
    assert!(
        !run.snapshots[0]
            .windows(b"private-marker".len())
            .any(|w| w == b"private-marker")
    );
}

#[tokio::test]
async fn routeros_holds_when_the_release_does_not_change() {
    let run = upgrade(Fault::SameRelease, false).await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(run.writes, uploaded_and_rebooted());
}

#[tokio::test]
async fn routeros_holds_without_an_uptime_drop() {
    let run = upgrade(Fault::NoUptimeDrop, false).await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(run.writes, uploaded_and_rebooted());
    assert_eq!(run.running, TARGET);
}

#[tokio::test]
async fn routeros_holds_on_interface_drift_after_reboot() {
    let run = upgrade(Fault::Drift, false).await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(run.writes, uploaded_and_rebooted());
}

#[tokio::test]
async fn routeros_refuses_a_package_for_another_architecture() {
    let run = upgrade(Fault::Architecture, false).await;
    assert_eq!(run.attempt.state, AttemptState::Failed);
    assert_eq!(run.writes, Vec::<String>::new());
    assert_eq!(run.running, STARTING);
}

#[tokio::test]
async fn routeros_corrupt_upload_never_reboots() {
    let run = upgrade(Fault::Corrupt, false).await;
    assert_eq!(run.attempt.state, AttemptState::Held);
    assert_eq!(run.writes, [format!("upload {PACKAGE}")]);
    assert_eq!(run.running, STARTING);
}

#[tokio::test]
async fn stop_refuses_the_routeros_upload() {
    let run = upgrade(Fault::None, true).await;
    assert_eq!(run.attempt.state, AttemptState::Failed);
    assert_eq!(run.writes, Vec::<String>::new());
}

#[tokio::test]
async fn changed_host_key_sends_no_credentials_and_takes_no_backup() {
    let (fake, address, mut pin) = Fake::serve(Fault::None).await;
    pin[0] ^= 1;
    let context = context(address, pin);
    assert!(
        Snapshot::capture(&context, Protocol::RouterOs(None))
            .await
            .is_err()
    );
    assert_eq!(lock(&fake.router).logins, 0);
    assert_eq!(fake.writes(), Vec::<String>::new());
}

#[tokio::test]
async fn production_refuses_routeros_until_models_are_proven() {
    let versions = crate::firmware::protocol::Versions {
        model: "CHR",
        starting: STARTING,
        target: TARGET,
        digest: "",
    };
    assert!(!vendor::model_proven("mikrotik", "CHR"));
    assert!(!vendor::model_proven("mikrotik", "E60iUGS"));
    for bench in [false, true] {
        // Rollouts never plan RouterOS.
        assert!(!protocol_allowed("mikrotik", versions, bench));
    }
    assert!(!manual_allowed("mikrotik", versions, false));
    assert!(manual_allowed("mikrotik", versions, true));

    let (_fake, address, pin) = Fake::serve(Fault::None).await;
    let context = context(address, pin);
    let identity = context.read_vendor_identity().await.unwrap();
    let refused = context.protocol(&identity, TARGET, "", false);
    assert!(refused.is_err_and(|(status, _)| status == axum::http::StatusCode::CONFLICT));
    assert!(context.protocol(&identity, TARGET, "", true).is_ok());
    assert!(context.protocol(&identity, "7.22rc1", "", true).is_err());
}

#[tokio::test]
async fn dev_bench_accepts_only_a_dev_bench_grant() {
    let (_root, store, _) = store(true).await;
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 22));
    let context = context(address, [0; 32]);
    let mut conn = store.database.acquire().await.unwrap();
    assert!(
        preupdate::check_grant(&mut conn, &store, &context, 1)
            .await
            .is_ok()
    );
    assert!(
        preupdate::check_grant(&mut conn, &store, &context, 2)
            .await
            .is_err_and(|(status, _)| status == axum::http::StatusCode::CONFLICT)
    );
}
