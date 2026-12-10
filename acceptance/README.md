# Manager acceptance tests

From the repository root, use Python 3.12 or later with the repository
dependencies installed.

```sh
python -m pip install -r requirements.txt
ACCEPTANCE_TARGET=python python -m pytest -v -rx acceptance
```

The Python job in CI uses this command. Allow one minute for the tests after
dependency installation. Plain `pytest` runs the repository tests in `tests/`.

## Run the fake device tests

The Tachyon fake uses HTTPS on port 443. Use a test host with
`127.0.0.1:443` available. Linux CI permits the runner to bind port 443 and
runs both the one-AP and two-AP tests. A bind failure fails the test.

On macOS, use an administrator shell command to bind port 443. From the
repository root, use the absolute path to your Python virtual environment.

```sh
sudo env ACCEPTANCE_TARGET=python PYTHONDONTWRITEBYTECODE=1 \
  /absolute/path/to/venv/bin/python -m pytest -p no:cacheprovider -v -rx acceptance
```

The one-AP test uses `127.0.0.1:443`. The two-AP test skips on macOS because
it needs a second loopback address.

## Start a target

The harness defaults to Python. It runs the Uvicorn command from `dev.sh` on a
loopback socket. It stages the application and static files in a temporary
workspace so file writes stay inside that workspace. Each test gets fresh
files and a new port. The workspace is outside the checkout and pytest's
base temp directory. Restarts can reuse the workspace within one test.
The harness removes the workspace after it stops Manager.

For Rust, build the binary from `rust/` with `cargo build --locked`. Set
`ACCEPTANCE_TARGET=rust` and give `ACCEPTANCE_START_COMMAND` the absolute
path to the binary. The Rust gate runs the required health and authentication tests.
The harness sets `MANAGER_HOST`, `MANAGER_PORT`, and `MANAGER_DB_PATH`
for the process.

```sh
ACCEPTANCE_TARGET=rust \
ACCEPTANCE_START_COMMAND="$PWD/rust/target/debug/sixtyops-manager" \
python -m acceptance.rust_contracts
```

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
- Python has no fixed-clock launch setting. These tests use a monotonic
  deadline for readiness and database fault polling. They use explicit
  settings for time zone and temperature. The health fault makes the
  SQLite schema unreadable, including on connections that are already open.
- For a known Python bug, assert the correct behavior and add
  `@pytest.mark.known_bug(reason="...", issue="https://github.com/org/repo/issues/123")`.
  Use `raises=` when you can name the exception for the known failure.
  An unexpected pass fails the Python run. Rust runs the same assertion as a
  regular test.

## Run the backup clock contract

The Rust gate builds the `backup_clock_probe` example on demand.
Set `ACCEPTANCE_BACKUP_CLOCK_COMMAND` to use a prebuilt example.
The example runs Manager and uses the shared `ACCEPTANCE_CLOCK_FILE` input
for backup scheduling and result timestamps. Write one UTC timestamp in
RFC 3339 format. Replace the file to advance the clock. I/O and shutdown
deadlines use monotonic time. The release binary uses the system clock.
