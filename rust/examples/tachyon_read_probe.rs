//! Local process entry point for the Tachyon reader acceptance test.

#[path = "../src/devices/read_contract/mod.rs"]
mod read_contract;
#[path = "../src/devices/tachyon/read.rs"]
mod tachyon;

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use read_contract::{Credential, ExpectedIdentity, Fingerprint, ReadOutcome, Target};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;
use zeroize::Zeroizing;

#[derive(Deserialize)]
struct Input {
    address: SocketAddr,
    approved_pin: Option<Fingerprint>,
    expected: ExpectedIdentity,
    budget_ms: u64,
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let output = match serde_json::from_reader::<_, Input>(io::stdin().lock()) {
        Ok(input) if input.address.ip().is_loopback() => run(input).await,
        _ => json!({"error": "invalid_probe_input"}),
    };
    println!("{output}");
}

async fn run(input: Input) -> Value {
    let target = Target {
        address: input.address,
        approved_pin: input.approved_pin,
        expected: &input.expected,
        deadline: Instant::now() + Duration::from_millis(input.budget_ms.min(10_000)),
    };
    let credential = Credential {
        username: &input.username,
        password: &input.password,
    };
    match tachyon::poll(target, &credential).await {
        Ok(ReadOutcome::Verified {
            identity,
            observed_at,
        }) => {
            json!({"identity": identity, "observed_at": observed_at.to_string()})
        }
        Ok(ReadOutcome::TrustPending(pin)) => json!({"pending_pin": pin}),
        Err(error) => json!({"error": error.to_string()}),
    }
}
