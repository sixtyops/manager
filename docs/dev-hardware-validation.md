# Dev hardware validation

Only the operator or a peer with operator approval and a named run brief may
use the authorized dev host and dedicated lab devices. Keep credentials in
the private access files.

## Dev host access

The local host reaches the authorized dev host through a recorded SSH alias and
its approved network path. The alias, host details, and access record are on
the local disk and in the private system record. Check those
locations before reporting dev host access as missing. Keep the IP address,
alias, usernames and host paths in the private record. An authorized peer has full
access to the dev host within the run brief, including guest-local `sudo`
and Docker. Loop jobs have no host access. Apply these limits:

- Read the repository instructions first.
- Work in a separate git worktree.
- Use only the known test devices.
- Reach the dev host only through the recorded SSH alias and its approved
  network path.
- If access is blocked, stop that operation and report it.
- Keep every change inside the dev host itself; shared infrastructure,
  production and firewall rules stay as they are.
- Leave releases and merges to the normal release and merge process.
- Keep secrets in the private files, out of logs and Git.

When the lab has fewer devices than test roles, one dedicated lab AP can fill
several roles; its write tests then run one at a time.

### MikroTik read-only bench

Use the [hEX S lab procedure](mikrotik-lab-setup.md) for pinned SSH.
Name the reader revision, hardware, allowed reads and evidence in the run brief.
Keep the router access record separate from AP and switch credentials.
The radio bench wrapper does not accept the MikroTik record.
Use the [dedicated read-only command](mikrotik-lab-setup.md#run-the-hex-s-reader).
The [firmware plan](mikrotik-firmware.md) lists the outstanding write gates.

### Lab firmware authority

The operator approved firmware changes on dedicated lab devices and the dev host environment on 2026-11-03. Use firmware already in the Manager store for the device model. Follow the reservation, recovery, and readback requirements below. The run brief must name the head, hardware, operation, and evidence to collect.

### Run a scheduled firmware bench with the dev bench key

1. Reserve the bench and record the run brief below. Use only the dedicated
   radios on sixtyops manager dev. Build the exact clean candidate with
   `MANAGER_DEV_BENCH_BUILD_COMMIT="$(git rev-parse HEAD)"` in the Cargo build
   environment. Set `MANAGER_ALLOW_DEV_BENCH_KEY=true` only in that lab
   instance's service environment. Enable the firmware worker and configure the
   lab audit syslog receiver. Keep `arming.require_hardware_key` set to `true`.
2. Create a local admin named `dev-bench` in Manager. Store the password in the
   private lab access file. Create a dedicated ES256 private key outside the
   checkout. Use a new file path.

   ```sh
   (umask 077; set -C; openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 > "$bench_key")
   ```

3. Confirm the startup warning and the **Dev bench key active** badge. Run the
   driver with Python 3.12 or newer and `cryptography` installed. Start with
   `--register-only` to enroll the key. If another arming key is already
   registered, obtain an enrollment challenge by posting
   `{"operation":"enroll"}` to `/api/arming/keys/assertion-challenge` as
   `dev-bench`. Sign that challenge with the existing arming key. Pass the
   resulting assertion JSON with `--enrollment-proof-file` before it expires.
4. Set the family, downloaded release, and exact lab device IDs. Use
   `--window TIMEZONE DAYS START_HOUR END_HOUR` to set the schedule, or use
   the existing window. Use `--allow-downgrade` only for an approved downgrade.
   Use `--approve-pin DEVICE_ID SHA256` only after verifying that device's
   certificate fingerprint independently.

   ```sh
   python3 scripts/dev_bench_driver.py --base-url "$dev_origin" \
     --username dev-bench --password-file "$bench_password_file" \
     --key-file "$bench_key" --head "$candidate_sha" \
     --family "$lab_family" --version "$lab_version" --device-id "$lab_device_id"
   ```

5. Save the output with the run brief. A passing receipt requires a consumed
   grant, successful attempts, and online device readbacks at the target
   firmware. Keep the lab reservation until active recovery finishes. Turn off
   the setting and restart Manager when the bench is done. Startup revokes
   outstanding bench grants. For a database downgrade, restore a compatible
   backup made before the migration.

### Reserve the shared bench

Use the same dev host account as lab-update and hardware-acceptance. The
recovery record belongs to that account. From a current Manager checkout, run
this command in a dedicated terminal. Set `dev_host` to the approved SSH alias.

```sh
holder=$(base64 < scripts/bench/acceptance_lock.py | tr -d '\n')
ssh -T "$dev_host" "flock -n /var/lock/sixtyops-dev-hardware.lock python3 -c 'import base64;exec(base64.b64decode(\"$holder\"))'"
```

Start work only after the holder prints `ACQUIRED`. If it exits or fails to
print `ACQUIRED`, stop. An unresolved recovery record blocks all new bench
writes, even when the lock file is free.

Keep the terminal and SSH input open while the write and its read-backs run.
If the session drops, stop before the next write and verify the device state.
After the run and any required restore, send EOF with Ctrl+D in the lock
terminal. Wait for SSH to exit.

### Power-cycle a lab AP through the switch

**Key points:** Use this procedure when a lab AP answers ping but its web
service hangs, or when a run needs a clean reboot without a firmware write.
The operator approved this method on 2026-11-09. Hold the shared hardware lock
before changing PoE.

**Detail:** Find the AP's switch port in Manager's `switch_bridge_entries`
table. Match the AP MAC address and the CPE MAC address behind it; both appear
on the same switch port. Record the switch and port before continuing.

The TNS-100 controls PoE with `ethernet.ports.<port>.poe`. The live Ethernet
status is available from `GET /cgi.lua/status?type=ethernet`. For the port,
check `poe_out`, `poe_fault`, and `link`.

Follow [Reserve the shared bench](#reserve-the-shared-bench) before changing
PoE.

Use `TachyonClient.get_config()` to read the full config. Change only
`ethernet.ports.<port>.poe` and pass the full config to
`TachyonClient.apply_config()`. First call it with `dry_run=True`; after the
dry run succeeds, apply the same config with `preserve_user_passwords=True`.
Pass `preserve_user_passwords=True` on the dry run as well, so stored user
password hashes remain unchanged through the full-config round trip.

Power-cycle the port in this order:

1. Set PoE to `false` and apply it. Read back the config value for `poe` and
   Ethernet status values `poe_out`, `poe_fault`, and `link` twice.
2. Wait 15 seconds.
3. Set PoE to `true` and apply it. Read back `poe` and status values
   `poe_out`, `poe_fault`, and `link` twice.

If any step after PoE is disabled fails, restore PoE to `true` in a cleanup
step. Run the same dry-run and apply sequence for the restore, then read back
`poe`, `poe_out`, `poe_fault`, and `link` twice. Do not release the shared lock
until PoE has been restored or the restore failure has been recorded.

A TNA-301 on firmware 1.15.1 answers about 75 to 85 seconds after PoE returns.
On firmware 1.15.0, it took about 4.5 minutes. Wait about 90 seconds after boot
before the first login, then probe every 30 seconds. Fast repeated logins
during boot preceded web server hangs. Its management address can change after
reboot. Find it through the CPE's wireless peer report, then confirm its serial;
see
[#777](https://github.com/sixtyops/manager/issues/777). Do not use the TNA-30x
1.15.0 image for lab runs. It has a known web server hang that 1.15.1 fixes.
Read the vendor release notes before any lab flash.

### Dev host run procedure

Use the wrapper from trusted main. Run from the clean checkout under test:

```sh
/path/to/main/scripts/bench/run-readonly-bench.sh <full-commit-sha> --mode rust-peer-poll
```

Build the SvelteKit assets first with the [local development instructions](../README.md#local-development). Set the Manager and AP access file paths using `SIXTYOPS_BENCH_MANAGER_ACCESS_FILE` and `SIXTYOPS_BENCH_AP_ACCESS_FILE`. These must be private files outside the checkout.

Use `--dry-run` for input validation. The wrapper saves the run summary under `~/.local/state/sixtyops-bench/` by default. Only a successful hardware run supplies bench evidence.

For the live lane with an AP reservation, follow the [hardware acceptance contract](../acceptance/hardware/README.md). The hosted release bench requires compatible Rust candidate provisioning, a Rust memory probe, and storage verification before it can issue release evidence.

## Private access records

**Key points:** Keep the access manifest on the authorized private host. It
contains role names and references to existing credential fields. It does not
contain credential values or device inventory.

**Detail:** Store the manifest beside the existing private credential file.
Use an owner-only directory with mode `700` and a manifest with mode `600`.
Do not commit the manifest or its path. Do not copy usernames, passwords,
tokens, device addresses, or inventory into shared issues, pull requests, or
logs.

On the authorized dev host, the lab access manifest and credential files are
on local disk in owner-only folders in the operator's home directory. One
credential file covers the switch lanes; one covers the AP lanes. Check these
records before reporting access missing. Pass the correct file to the bench
wrapper with `SIXTYOPS_BENCH_ACCESS_FILE`. Do not ask the operator for access
already recorded there. Do not read, print, or copy these files. Only the
wrapper reads them.

Map each role to labels for fields that already exist in the private
credential file. Use references only. Do not copy secret values into the
manifest. This example shows the information to record. It does not define a
new manifest schema:

```yaml
role: <service-or-device-role>
credential_field_ref: <existing-field-label>
observation: <operator_reported|verified|failed|not_attempted>
observed_at_utc: <timestamp-or-unknown>
method: <method-or-unknown>
result: <result-or-unknown>
evidence_source: <source-or-unknown>
```

Append each new observation. Preserve earlier reports, successes, and failures.
Mark an operator report as `operator_reported`; it is not a verified login.
Mark a read or login as `verified` only after that operation succeeds for the
recorded role. Mark a failed operation as `failed`. Do not infer a cause from
an error code. Record unknown dates, methods, and sources as `unknown`.

For an update, write a temporary file in the same private directory. Set its
mode to `600`. Preserve the existing history. Validate the new record and its
field references without printing credential values. Keep the prior manifest
for rollback until the replacement passes read-back. Replace the manifest
atomically only after validation. Check its owner, modes, role names, field
references, and preserved history. Do not include manifest contents or its
path in shared output.

### Latest recorded lab access evidence

**Key points:** This dated record reports only the available evidence. It does
not establish access that was not verified.

**Detail:**

- On 2026-12-16, the local Rust reader based on `2ef59045` with uncommitted
  hEX S changes completed two pinned SSH reads on E60iUGS, RouterOS 7.20.8
  long-term. The model, serial and version matched. A separate SSH read showed
  RouterBOOT 7.20.8. The temporary test harness was removed. Repeat on the
  exact review commit for sign-off.
- On 2026-12-16, the hEX S accepted an administrator login for read-only
  inspection. The operator verified local recovery with the uplink disconnected.
  An isolated Manager instance verified the encrypted account record twice
  across a restart. The proposed account and key were absent. The record cannot
  restore device configuration. Physical key login, upgrades and v6 access
  still need proof.
- On 2026-10-06 at 12:59 UTC, the switch discovery and bridge-table reads
  returned HTTP 200 and listed an AP neighbor. This does not verify direct AP
  access or account binding.
- On 2026-10-06 at 12:59 UTC, access-point and Manager login requests returned
  HTTP 401. Their causes are unknown. Account binding remains unresolved.
- The operator reports earlier successful access-point and Manager logins.
  Their dates and methods are unknown. These reports are not current
  verification.
- No connected subscriber module was contacted or identified. A Manager
  deployed-commit read was not verified.
