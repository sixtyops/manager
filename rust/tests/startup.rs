use std::{env, io, process::Command};

#[test]
fn invalid_configuration_stops_startup_before_storage() -> io::Result<()> {
    let database_path = env::current_exe()?.join("sixtyops.db");
    let output = Command::new(env!("CARGO_BIN_EXE_sixtyops-manager"))
        .env_clear()
        .env("MANAGER_PORT", "0")
        .env("MANAGER_DB_PATH", database_path)
        .output()?;

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("Set the Manager port to a value from 1 to 65535.")
    );
    Ok(())
}
