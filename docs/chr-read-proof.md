# Read-only CHR lab proof

Use this check only with an approved, isolated MikroTik Cloud Hosted Router (CHR) guest.
It compares two independent reads of a limited configuration snapshot. It cannot
restore a router or qualify physical hardware. Production backup scheduling,
SNMP site updates, configuration writes and firmware remain disabled for CHR.

## Check the command offline

From the repository root, use the exact commit under review. Use the shared
Cargo target on shared hosts.

```sh
cargo run --locked --manifest-path rust/Cargo.toml --features bench --bin sixtyops-manager -- __rust-chr-read --dry-run
```

The command prints `CHR dry run: PASS` without opening a socket or reading
standard input. A dry run checks command selection only. The proof requires
a Unix build with the `bench` feature. A regular Manager build rejects the
command and does not start a service.

## Before a guest run

1. Obtain separate approval for a Manager reader scenario in the CHR lease
   service. This command grants no permission to run a guest.
2. Use a lease with a verified image digest, blocked egress and a dedicated
   loopback forward to the guest. Verify the guest identity and SHA-256
   fingerprint independently. Use only temporary read-only lab credentials.
3. Have the approved orchestrator invoke `__rust-chr-read` with no additional
   arguments. Supply one UTF-8 JSON object through a private, anonymous stdin
   pipe and close the pipe within five seconds. Limit the entire input to
   4,096 bytes. Keep it out of shell history, command arguments, environment
   variables, files, logs and test reports.

All fields are required. Duplicate fields, unknown fields, file input and
interactive input fail the check.

| Field | Required value |
| --- | --- |
| `transport` | `ssh` for RouterOS v6 or v7, or `tls` for v7 REST over HTTPS |
| `port` | Integer from 1024 through 65535 on 127.0.0.1. The lease must forward to the selected guest service. |
| `approved_fingerprint` | Exactly 64 hexadecimal digits for the approved SSH public key or TLS leaf certificate SHA-256 digest |
| `expected_system_id` | CHR system ID without the Manager prefix |
| `expected_firmware` | Exact dotted RouterOS version without the release channel |
| `expected_location` | Confirmed SNMP location, up to 120 bytes. Use only ASCII letters, digits, spaces, underscores, hyphens and periods. Include at least one letter or digit. Placeholder values such as `unknown` are rejected. |
| `username` | Temporary lab account name |
| `password` | Temporary lab account password |

## Interpret the result

`CHR proof: PASS` requires two separate pinned connections within a shared
30-second deadline. Both reads must verify the CHR model, router role, system ID,
firmware and expected location. The scrubbed SNMP enabled flag, location and
IP forwarding setting must match across both reads. The command keeps these
observations in memory only. It never requests a full export or binary backup.

On failure, stop the scenario. Investigate the fixture or trust mismatch before
retrying. Do not switch transports automatically. Release the lease and verify
cleanup on every exit. Record the commit, image digest, version, transport, run
ID, status and cleanup result in the lab evidence. Do not publish raw inputs,
device output or fingerprints. Separate refusal tests and matching CHR proof
are required before any hardware contact.
