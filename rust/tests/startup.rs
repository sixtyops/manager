use std::{
    fs, io,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

#[cfg(unix)]
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
static LOOPBACK_STARTUP: Mutex<()> = Mutex::new(());

fn manager(workspace: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sixtyops-manager"));
    command.current_dir(workspace).env_clear();
    command
}

fn reserve_port() -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
}

fn request_health(address: SocketAddr) -> io::Result<String> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(100))?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status)?;
    Ok(status)
}

struct ManagerProcess(Child);

impl ManagerProcess {
    fn start(command: &mut Command) -> io::Result<Self> {
        command.stdout(Stdio::piped()).spawn().map(Self)
    }

    fn wait_for_health(&mut self, port: u16) -> io::Result<()> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            assert!(
                self.0.try_wait()?.is_none(),
                "Manager exited before serving health: {}",
                self.read_stdout()?
            );
            if let Ok(status) = request_health(address)
                && !status.is_empty()
            {
                assert!(status.starts_with("HTTP/1.1 200 "), "{status}");
                return Ok(());
            }
            assert!(
                Instant::now() < deadline,
                "Manager did not serve health at {address}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_exit(&mut self) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            assert!(Instant::now() < deadline, "Manager did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn read_stdout(&mut self) -> io::Result<String> {
        let mut output = String::new();
        self.0
            .stdout
            .as_mut()
            .unwrap()
            .read_to_string(&mut output)?;
        Ok(output)
    }

    #[cfg(unix)]
    fn terminate(&mut self) -> io::Result<()> {
        let status = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status()?;
        assert!(status.success());
        assert!(self.wait_for_exit()?.success(), "{}", self.read_stdout()?);
        Ok(())
    }
}

impl Drop for ManagerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn invalid_configuration_stops_startup_before_storage() -> io::Result<()> {
    let workspace = tempfile::tempdir()?;
    let database_path = workspace.path().join("data/manager.db");
    let mut process = ManagerProcess::start(
        manager(workspace.path())
            .env("MANAGER_PORT", "0")
            .env("MANAGER_DB_PATH", &database_path),
    )?;
    assert!(!process.wait_for_exit()?.success());
    assert!(
        process
            .read_stdout()?
            .contains("Set the Manager port to a value from 1 to 65535.")
    );
    assert!(!database_path.exists());
    Ok(())
}

#[test]
fn enabled_config_worker_starts_with_the_production_executor() -> io::Result<()> {
    let workspace = tempfile::tempdir()?;
    let database_path = workspace.path().join("data/manager.db");
    let listener = reserve_port()?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut process = ManagerProcess::start(
        manager(workspace.path())
            .env("MANAGER_CONFIG_WORKER_ENABLED", "true")
            .env("MANAGER_PORT", port.to_string())
            .env("MANAGER_DB_PATH", &database_path),
    )?;
    process.wait_for_health(port)?;
    assert!(database_path.exists());
    process.terminate()?;
    Ok(())
}

#[test]
fn remote_plaintext_listener_stops_startup_even_with_an_https_origin() -> io::Result<()> {
    let workspace = tempfile::tempdir()?;
    let mut process = ManagerProcess::start(
        manager(workspace.path())
            .env("MANAGER_HOST", "0.0.0.0")
            .env("MANAGER_PUBLIC_ORIGIN", "https://manager.example"),
    )?;
    assert!(!process.wait_for_exit()?.success());
    assert!(process.read_stdout()?.contains("use a TLS reverse proxy"));
    assert!(!workspace.path().join("data").exists());
    Ok(())
}

#[test]
fn startup_applies_defaults_then_toml_then_prefixed_environment() -> io::Result<()> {
    let _loopback = LOOPBACK_STARTUP.lock().unwrap();
    let defaults = tempfile::tempdir()?;
    let toml = tempfile::tempdir()?;
    let environment = tempfile::tempdir()?;
    let default_socket = reserve_port()?;
    let toml_socket = reserve_port()?;
    let override_socket = reserve_port()?;
    let default_port = default_socket.local_addr()?.port();
    let toml_port = toml_socket.local_addr()?.port();
    let override_port = override_socket.local_addr()?.port();
    let config = toml.path().join("manager.toml");
    fs::write(
        &config,
        format!("port = {toml_port}\ndb_path = \"toml/manager.db\"\nkey_dir = \"toml-keys\"\n"),
    )?;
    drop(default_socket);

    let mut default_process = ManagerProcess::start(
        manager(defaults.path()).env("MANAGER_PORT", default_port.to_string()),
    )?;
    default_process.wait_for_health(default_port)?;
    assert!(defaults.path().join("data/manager.db").is_file());
    assert!(defaults.path().join("keys").is_dir());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut database = SqliteConnection::connect_with(
                &SqliteConnectOptions::new().filename(defaults.path().join("data/manager.db")),
            )
            .await?;
            let queued: i64 =
                sqlx::query_scalar("SELECT count(*) FROM queue_jobs WHERE state = 'queued'")
                    .fetch_one(&mut database)
                    .await?;
            let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM config_write_attempts")
                .fetch_one(&mut database)
                .await?;
            assert_eq!(queued, 0);
            assert_eq!(attempts, 0);
            Ok::<_, sqlx::Error>(())
        })
        .map_err(io::Error::other)?;
    #[cfg(unix)]
    assert_eq!(
        defaults
            .path()
            .join("keys")
            .metadata()?
            .permissions()
            .mode()
            & 0o777,
        0o700,
    );
    drop(default_process);

    drop(toml_socket);
    let mut toml_process =
        ManagerProcess::start(manager(toml.path()).env("MANAGER_CONFIG", &config))?;
    toml_process.wait_for_health(toml_port)?;
    assert!(toml.path().join("toml/manager.db").is_file());
    assert!(!toml.path().join("data").exists());
    assert!(toml.path().join("toml-keys").is_dir());
    assert!(!toml.path().join("keys").exists());

    drop(override_socket);
    let mut env_process = ManagerProcess::start(
        manager(environment.path())
            .env("MANAGER_CONFIG", &config)
            .env("MANAGER_PORT", override_port.to_string())
            .env("MANAGER_DB_PATH", "env/manager.db")
            .env("MANAGER_KEY_DIR", "env-keys"),
    )?;
    env_process.wait_for_health(override_port)?;
    assert!(environment.path().join("env/manager.db").is_file());
    assert!(!environment.path().join("toml").exists());
    assert!(!environment.path().join("data").exists());
    assert!(environment.path().join("env-keys").is_dir());
    assert!(!environment.path().join("toml-keys").exists());
    assert!(!environment.path().join("keys").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn restart_checks_persisted_migration_checksum_before_bind()
-> Result<(), Box<dyn std::error::Error>> {
    let _loopback = LOOPBACK_STARTUP.lock().unwrap();
    let workspace = tempfile::tempdir()?;
    let config = workspace.path().join("manager.toml");
    let database_path = workspace.path().join("db/manager.db");
    let socket = reserve_port()?;
    let port = socket.local_addr()?.port();
    fs::write(
        &config,
        format!("port = {port}\ndb_path = \"db/manager.db\"\n"),
    )?;
    let mut command = manager(workspace.path());
    command.env("MANAGER_CONFIG", config);
    drop(socket);

    let mut first = ManagerProcess::start(&mut command)?;
    first.wait_for_health(port)?;
    first.terminate()?;
    let mut restarted = ManagerProcess::start(&mut command)?;
    restarted.wait_for_health(port)?;
    restarted.terminate()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut database = SqliteConnection::connect_with(
                &SqliteConnectOptions::new().filename(database_path),
            )
            .await?;
            let changed =
                sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = 1")
                    .execute(&mut database)
                    .await?;
            assert_eq!(changed.rows_affected(), 1);
            database.close().await
        })?;

    // Occupy the port so any attempt to bind first would fail before migration.
    let occupied = reserve_port()?;
    command.env("MANAGER_PORT", occupied.local_addr()?.port().to_string());
    let mut corrupt = ManagerProcess::start(&mut command)?;
    assert!(!corrupt.wait_for_exit()?.success());
    let output = corrupt.read_stdout()?;
    assert!(
        output.contains(
            "Database migration failed: migration 1 was previously applied but has been modified"
        ),
        "{output}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn startup_refuses_keys_in_the_database_directory_before_bind() -> io::Result<()> {
    let workspace = tempfile::tempdir()?;
    symlink("data", workspace.path().join("data-alias"))?;
    let occupied = reserve_port()?;
    for path in ["data", "data/keys", "data-alias/keys"] {
        let mut process = ManagerProcess::start(
            manager(workspace.path())
                .env("MANAGER_PORT", occupied.local_addr()?.port().to_string())
                .env("MANAGER_KEY_DIR", path),
        )?;
        assert!(!process.wait_for_exit()?.success());
        assert!(
            process
                .read_stdout()?
                .contains("Set the Manager key directory outside the database directory."),
            "{path}"
        );
    }
    assert!(!workspace.path().join("data/keys").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn startup_refuses_shared_key_directory_before_bind() -> io::Result<()> {
    let workspace = tempfile::tempdir()?;
    let keys = workspace.path().join("keys");
    fs::create_dir(&keys)?;
    let occupied = reserve_port()?;
    for mode in [0o750, 0o701] {
        fs::set_permissions(&keys, fs::Permissions::from_mode(mode))?;
        let mut process = ManagerProcess::start(
            manager(workspace.path())
                .env("MANAGER_PORT", occupied.local_addr()?.port().to_string()),
        )?;
        assert!(!process.wait_for_exit()?.success());
        assert!(
            process
                .read_stdout()?
                .contains("directories with mode 0700")
        );
        assert_eq!(keys.metadata()?.permissions().mode() & 0o777, mode);
    }
    Ok(())
}

#[cfg(unix)]
fn post_json(
    port: u16,
    path: &str,
    cookie: &str,
    body: &serde_json::Value,
    expected_status: u16,
) -> io::Result<String> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    stream.set_read_timeout(Some(STARTUP_TIMEOUT))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let body = zeroize::Zeroizing::new(body.to_string());
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {address}\r\nOrigin: http://{address}\r\n\
         Connection: close\r\nCookie: {cookie}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{}",
        body.len(),
        body.as_str()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    assert!(
        response.starts_with(&format!("HTTP/1.1 {expected_status} ")),
        "{path} did not return HTTP {expected_status}"
    );
    Ok(response)
}

#[cfg(unix)]
#[test]
fn named_user_routes_reject_shared_accounts_and_verify_audit()
-> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    use zeroize::Zeroizing;
    let _loopback = LOOPBACK_STARTUP.lock().unwrap();
    let workspace = tempfile::tempdir()?;
    let port = reserve_port()?.local_addr()?.port();
    let mut process =
        ManagerProcess::start(manager(workspace.path()).env("MANAGER_PORT", port.to_string()))?;
    process.wait_for_health(port)?;
    let password = Zeroizing::new(fernet::Fernet::generate_key());
    for username in ["admin", "root", "agent", "bot"] {
        let _ = post_json(
            port,
            "/setup",
            "",
            &json!({"username":username,"new_password":password.as_str(),"confirm_password":password.as_str()}),
            400,
        )?;
    }
    post_json(
        port,
        "/setup",
        "",
        &json!({"username":"alex.smith","new_password":password.as_str(),"confirm_password":password.as_str()}),
        303,
    )?;
    let login = Zeroizing::new(post_json(
        port,
        "/login",
        "",
        &json!({"username":"alex.smith","password":password.as_str()}),
        303,
    )?);
    let cookie = login
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.split(';').next())
                .flatten()
        })
        .ok_or("login cookie missing")?;
    for username in ["admin", "root", "agent", "bot"] {
        let _ = post_json(
            port,
            "/api/users",
            cookie,
            &json!({"username":username,"password":password.as_str(),"role":"viewer"}),
            400,
        )?;
    }
    post_json(
        port,
        "/api/users",
        cookie,
        &json!({"username":"jane.doe","password":password.as_str(),"role":"viewer"}),
        200,
    )?;
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    stream.set_read_timeout(Some(STARTUP_TIMEOUT))?;
    write!(
        stream,
        "GET /api/audit/verify HTTP/1.1\r\nHost: {address}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response.contains("\"verified\":true"), "{response}");
    process.terminate()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn recovery_verification_and_backup_export_record_admin_audit_events()
-> Result<(), Box<dyn std::error::Error>> {
    use serde_json::{Value, json};
    use zeroize::Zeroizing;

    let _loopback = LOOPBACK_STARTUP.lock().unwrap();
    let workspace = tempfile::tempdir()?;
    let port = reserve_port()?.local_addr()?.port();
    let mut process =
        ManagerProcess::start(manager(workspace.path()).env("MANAGER_PORT", port.to_string()))?;
    process.wait_for_health(port)?;

    let password = Zeroizing::new(fernet::Fernet::generate_key());
    post_json(
        port,
        "/setup",
        "",
        &json!({"username":"alex.smith", "new_password": password.as_str(), "confirm_password": password.as_str()}),
        303,
    )?;
    let login = Zeroizing::new(post_json(
        port,
        "/login",
        "",
        &json!({"username": "alex.smith", "password": password.as_str()}),
        303,
    )?);
    let cookie = login
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.split(';').next())
                .flatten()
        })
        .expect("Login must return a session cookie.");
    let setup = Zeroizing::new(post_json(
        port,
        "/api/recovery/setup",
        cookie,
        &json!({}),
        201,
    )?);
    let (_, body) = setup
        .split_once("\r\n\r\n")
        .expect("Setup must return a body.");
    let setup_result: Value = serde_json::from_str(body)?;
    let key = setup_result["recovery_key"]
        .as_str()
        .expect("Setup must return a key.");
    post_json(
        port,
        "/api/recovery/verify",
        cookie,
        &json!({"recovery_key": key}),
        200,
    )?;
    let export = post_json(port, "/api/backups", cookie, &json!({}), 201)?;
    let (_, body) = export
        .split_once("\r\n\r\n")
        .expect("Export must return a body.");
    let backup_id = serde_json::from_str::<Value>(body)?["backup_id"]
        .as_i64()
        .expect("Export must return a backup ID.");

    process.terminate()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut database = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(workspace.path().join("data/manager.db"))
                    .read_only(true),
            )
            .await?;
            let events: Vec<(String, String, String, String)> = sqlx::query_as(
                "SELECT action, actor, request_id, target FROM audit_events
             WHERE action IN ('recovery.key_verified', 'backup.ready') ORDER BY id",
            )
            .fetch_all(&mut database)
            .await?;
            assert_eq!(events.len(), 2);
            let [
                (verify, verify_actor, verify_request, generation),
                (export, export_actor, export_request, backup),
            ] = events.as_slice()
            else {
                unreachable!()
            };
            assert_eq!(
                (verify.as_str(), verify_actor.as_str(), generation.as_str()),
                ("recovery.key_verified", "alex.smith", "1")
            );
            assert_eq!(
                (export.as_str(), export_actor.as_str(), backup.as_str()),
                ("backup.ready", "alex.smith", backup_id.to_string().as_str())
            );
            assert!(!verify_request.is_empty() && !export_request.is_empty());
            assert_ne!(verify_request, export_request);
            database.close().await
        })?;
    Ok(())
}
