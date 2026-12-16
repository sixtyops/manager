# Manager acceptance tests

From the repository root, install the test dependencies with Python 3.12 or later:

```sh
python -m pip install -r requirements.txt
```

Build the Rust service using the [local development instructions](../README.md#local-development). Set `ACCEPTANCE_START_COMMAND` to the absolute path to that binary. Each test starts Manager in a temporary workspace.

```sh
ACCEPTANCE_TARGET=rust ACCEPTANCE_START_COMMAND=/absolute/path/to/sixtyops-manager \
  python -m acceptance.rust_contracts
```

The Tachyon fake needs port 443 on loopback. Linux CI runs both one-AP and two-AP contracts. The two-AP case needs a second loopback address and skips on macOS.

The harness splits the command into arguments without a shell. It substitutes
`{host}`, `{port}`, `{data_dir}`, and `{db_path}` after it splits the arguments.
The command runs in a temporary workspace. It also receives
`ACCEPTANCE_HOST`, `ACCEPTANCE_PORT`, `ACCEPTANCE_DATA_DIR`, and
`ACCEPTANCE_DB_PATH`. Keep the service in the foreground. Bind the supplied
loopback address and use the supplied data directory. For database fault tests,
use the supplied SQLite path.
If the custom command exits and reports an address conflict, the harness
tries up to two more times with fresh ports.

The process gets a private home directory. The harness passes a local proxy
that refuses external HTTP requests for clients that honor proxy settings.
Start fake devices on loopback. Pass their addresses to
`target.start(fake_device_ips=...)` for proxy bypass. Register the addresses
through the API.
Use local targets and test data.

## Run the Tachyon reader contract

The Rust gate builds and runs the local `tachyon_read_probe` example by
default. To use a supplied reader, set `ACCEPTANCE_READER_COMMAND`. The
harness splits the command into arguments without a shell.

```sh
ACCEPTANCE_TARGET=rust \
ACCEPTANCE_READER_COMMAND=/absolute/path/to/tachyon_read_probe \
python -m pytest -v acceptance/test_vendor_reads.py
```

The command reads one JSON object from standard input and exits after one
poll. The object includes a loopback `address`, a nullable `approved_pin`
(32 SHA-256 bytes), `username`, `password`, and `budget_ms` for the whole
poll. The `expected` object includes `model`, `role` (`ap` or `cpe`), and an
optional `verified_serial`. Write one JSON object to standard output with
`identity` (model, serial, role, and running firmware) and `observed_at`,
a `pending_pin`, or an `error` code.

Set the optional `config_export` boolean to `true` to read the config export.
It defaults to `false`. This read requires an approved pin and a verified
serial. The probe returns `{"config_read": true}` on success or an `error`
code on failure. The probe omits the export from its output.

## Run the scheduled queue claim contract

The Rust gate builds the `queue_claim_probe` example on demand. Set
`ACCEPTANCE_QUEUE_CLAIM_COMMAND` to use a prebuilt probe. Like the reader
command, this command accepts arguments without a shell.

Create jobs and save the schedule through HTTP. Read the saved schedule back
before stopping Manager. Pass the workspace database path, site and job IDs,
schedule, and UTC claim and expiry times to the probe as JSON on standard
input. The probe uses the same queue lock, claim transaction, and audit writer
as Manager. It returns one JSON object with the claim result. Restart Manager
to read the job state and claim audit through HTTP.

Build the probe with `cargo build --locked --example queue_claim_probe` from
`rust/`. The release build selects only the Manager binary. Rust CI checks
that the binary omits the probe's clock input marker.

## Add a test

- Use `manager.client()` for HTTP. Each client has its own cookies. Use
  `manager.url` to build WebSocket URLs.
- Use `target.start()` when a test needs to restart the process. Each start
  attempt waits up to 20 seconds for HTTP 200 from `/healthz`. The signal
  timeout lets pytest stop the process group if a test hangs.
- Seed state through the API when possible. For state that needs a SQLite
  seed, pass a checkpointed fixture file to `target.start(seed_db=path)`
  before the first start.
- Use monotonic deadlines for readiness and database fault polling. Set the
  time zone and temperature explicitly when the contract depends on them.
- Keep required acceptance tests in `acceptance/rust_contracts.py`.

## Run the backup clock contract

The Rust gate builds the `backup_clock_probe` example on demand.
Set `ACCEPTANCE_BACKUP_CLOCK_COMMAND` to use a prebuilt example.
The example runs Manager and uses the shared `ACCEPTANCE_CLOCK_FILE` input
for backup scheduling and result timestamps. Write one UTC timestamp in
RFC 3339 format. Replace the file to advance the clock. I/O and shutdown
deadlines use monotonic time. The release binary uses the system clock.
