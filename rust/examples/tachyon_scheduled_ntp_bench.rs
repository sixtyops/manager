//! Run one scheduled NTP intent on an owner-reserved Tachyon AP.
//!
//! Supply the path to a mode-0600 JSON file on stdin. Use the same AP and
//! reservation fields as `tachyon_ntp_bench`. The scheduled bench uses a temporary
//! Manager database and ignores the round-trip workspace and window fields.
//! Use `--dry-run` to validate the input without contacting the AP.

#[path = "ntp_support/reservation.rs"]
mod reservation;

use std::{
    fs::File,
    io,
    net::SocketAddr,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::PathBuf,
    process::ExitCode,
};

use serde::Deserialize;
use serde_json::{Value, json};
use sixtyops_manager::{
    device_bench,
    read_contract::{Credential, ExpectedIdentity, Fingerprint, Role, Target},
};
use zeroize::Zeroizing;

#[derive(Deserialize)]
struct Input {
    run_name: String,
    access_file: PathBuf,
    address: SocketAddr,
    pin: Fingerprint,
    model: String,
    firmware: String,
    serial: String,
    username: Zeroizing<String>,
    password: Zeroizing<String>,
    server: String,
}

fn input() -> Result<Input, &'static str> {
    let mut path = String::new();
    io::stdin()
        .read_line(&mut path)
        .map_err(|_| "Read the input path from stdin.")?;
    let file = File::open(path.trim_end()).map_err(|_| "Open the bench input file.")?;
    let metadata = file
        .metadata()
        .map_err(|_| "Read the input file permissions.")?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.permissions().mode() & 0o7777 != 0o600
    {
        return Err("Use an owner-owned bench input file with mode 0600.");
    }
    let input: Input = serde_json::from_reader(io::BufReader::new(file))
        .map_err(|_| "Check the bench input JSON fields.")?;
    if input.address.port() != 443
        || !matches!(input.model.as_str(), "TNA-301" | "TNA-303X")
        || [
            &input.run_name,
            &input.firmware,
            &input.serial,
            &input.server,
        ]
        .iter()
        .any(|value| value.trim().is_empty())
        || input.username.is_empty()
        || input.password.is_empty()
    {
        return Err("Use a named reservation, an exact AP identity, and one NTP server.");
    }
    Ok(input)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => {
            eprintln!(
                "Expected a missing-evidence hold, zero write requests, and unchanged NTP settings."
            );
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<bool, Box<dyn std::error::Error>> {
    let dry_run = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [arg] if arg == "--dry-run" => true,
        _ => return Err("Use --dry-run or no arguments.".into()),
    };
    let sha = option_env!("MANAGER_BENCH_SHA")
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or("Set MANAGER_BENCH_SHA to the full commit SHA before building the example.")?;
    let input = input()?;
    reservation::check(&input).map_err(|_| "Check the protected AP reservation and run name.")?;
    let redact = |value: &str| {
        value
            .replace(input.password.as_str(), "[redacted]")
            .replace(input.username.as_str(), "[redacted]")
    };
    println!("SHA {sha}");
    println!(
        "Target {} firmware {}",
        input.model,
        redact(&input.firmware)
    );
    if dry_run {
        println!("Dry run passed. The input and reservation are valid. No device requests.");
        return Ok(true);
    }
    let expected = ExpectedIdentity {
        model: input.model,
        role: Role::Ap,
        verified_serial: Some(input.serial),
    };
    let target = Target {
        address: input.address,
        approved_pin: Some(input.pin),
        expected: &expected,
        deadline: tokio::time::Instant::now(),
    };
    let credential = Credential {
        username: &input.username,
        password: &input.password,
    };
    let report = device_bench::run(&target, &credential, &input.firmware, &input.server).await?;
    println!("Job {}", report.job_id);
    for (from, to, detail) in &report.transitions {
        println!("{from} -> {to} ({detail})");
    }
    println!("State {}", report.state);
    println!(
        "Outbound config write requests {}",
        report.outbound_write_requests
    );
    println!("NTP before {}", display_ntp(&report.before, &redact));
    println!("NTP after {}", display_ntp(&report.after, &redact));
    Ok(report.passed())
}

fn display_ntp(ntp: &Value, redact: &impl Fn(&str) -> String) -> Value {
    let servers: Vec<_> = ntp["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|value| value.as_str().map(redact))
        .collect();
    json!({"enabled": ntp["enabled"].as_bool(), "servers": servers})
}
