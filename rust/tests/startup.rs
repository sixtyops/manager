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
        format!("port = {toml_port}\ndb_path = \"toml/manager.db\"\n"),
    )?;
    drop(default_socket);

    let mut default_process = ManagerProcess::start(
        manager(defaults.path()).env("MANAGER_PORT", default_port.to_string()),
    )?;
    default_process.wait_for_health(default_port)?;
    assert!(defaults.path().join("data/manager.db").is_file());
    drop(default_process);

    drop(toml_socket);
    let mut toml_process =
        ManagerProcess::start(manager(toml.path()).env("MANAGER_CONFIG", &config))?;
    toml_process.wait_for_health(toml_port)?;
    assert!(toml.path().join("toml/manager.db").is_file());
    assert!(!toml.path().join("data").exists());

    drop(override_socket);
    let mut env_process = ManagerProcess::start(
        manager(environment.path())
            .env("MANAGER_CONFIG", &config)
            .env("MANAGER_PORT", override_port.to_string())
            .env("MANAGER_DB_PATH", "env/manager.db"),
    )?;
    env_process.wait_for_health(override_port)?;
    assert!(environment.path().join("env/manager.db").is_file());
    assert!(!environment.path().join("toml").exists());
    assert!(!environment.path().join("data").exists());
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
