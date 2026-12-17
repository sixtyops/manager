# MikroTik hardware lab

Use a dedicated device with no customer traffic. Keep its installed RouterOS
and RouterBOOT versions until you record the baseline. This procedure covers
read-only discovery. Have the operator approve any setup changes separately.

## Prepare the hEX S bench

The table describes the intended setup. Verify the running configuration
locally before you rely on it for recovery. Do not reset a configured router.

| Connection | Expected behavior |
| --- | --- |
| ether1 | Accept tagged VLAN 12 from the lab trunk. |
| Bridge CPU port | Tag VLAN 12. Attach the management VLAN interface to the bridge and obtain a DHCP lease there. |
| ether2 through ether4 | Assign untagged traffic to VLAN 12 with PVID 12. Connect trusted lab devices only. |
| ether5 | Keep this port outside the test bridge. Verify local recovery with the uplink disconnected. |

1. Start with local access. If the factory LAN address remains on the recovery bridge, use a static client address on that subnet. Verify WinBox access before changing VLAN filtering.
2. Check the upstream VLAN and bridge membership. Disable the lab DHCP server, NAT and routing for this switch setup. Keep the recovery port isolated. Test local access again before connecting the trunk.
3. Connect the uplink. Verify the management lease and restrict SSH on TCP 22 to the approved bench source. Keep web and API services off. Check the input firewall and service restrictions separately.
4. Create a dedicated user in a custom group with only `ssh,read`. The built-in [RouterOS read group](https://help.mikrotik.com/docs/spaces/ROS/pages/8978504/User) includes reboot and sensitive access. Use separate credentials for privileged operations. Follow the [private access procedure](dev-hardware-validation.md#private-access-records).

## Verify discovery

1. Follow the [hardware SOP](dev-hardware-validation.md#mikrotik-read-only-bench). Check the wrapper in dry-run mode first. Keep credentials out of command arguments, test output and Git.
2. Capture the host key without logging in. Compare its SHA-256 fingerprint through an independent trusted path. Repeated matches show stability only. Obtain operator approval before login.
3. Use the [Manager SSH reader](vendors/mikrotik.md#identity-and-role-parsing) twice in separate sessions. Bind the second read to the first verified identity. For E60iUGS, require the ARM board, matching serial and matching RouterOS version.
4. Stop on a changed key, login failure or identity mismatch. Check the device locally. Never replace a pin automatically or try the administrator account as a fallback.
5. Record the commit, model, architecture, release, method and result. Keep addresses, serials, fingerprints and account details private. Record RouterBOOT separately if observed.

### Run the hEX S reader

Use the bench build on the approved host. Build the web assets first as
described in [local development](../README.md#local-development).
For sign-off, verify a clean worktree at the exact review commit.

Set `SIXTYOPS_BENCH_MIKROTIK_ACCESS_FILE` to the absolute path of the
private file outside the repository. It must have one line each for `IP`,
`Username` and `Password`, in that order. Separate each field name and
value with a colon and one space. Use a regular file with mode 600 in
a directory with mode 700. Both must belong to the account running the check.
Keep the approved endpoint separate. Set `APPROVED_ENDPOINT` to a private
file containing one line in the form `<IP> SHA256:<OpenSSH fingerprint digest>`.
Use the independently approved value. Never populate it from the live scan.

Run from the repository root with the [shared Cargo target](../AGENTS.md#rust)
set for the active toolchain. Test the wrapper offline before using the device.

```sh
git rev-parse HEAD
cargo run --locked --manifest-path rust/Cargo.toml --features bench \
  --example mikrotik_read -- --dry-run < "$APPROVED_ENDPOINT"
```

After the dry run passes, run the following command within the approved brief.

```sh
cargo run --locked --manifest-path rust/Cargo.toml --features bench \
  --example mikrotik_read -- --read < "$APPROVED_ENDPOINT"
```

The command makes two connections to TCP 22. It compares the serial, model,
RouterOS version, running and bundled RouterBOOT versions, automatic upgrade
setting, installed package count and count of running VLAN 12 interfaces.
It also reports initial free space. The VLAN count does not verify bridge
membership. Compare the tagged path separately. The reader does not enroll
a device or save a pin in Manager.
A passing read gives no evidence of write permission or reboot recovery.

### Check the proposed account before enrollment

Use an isolated Manager instance built with the `bench` feature. Leave both
write workers off. Set `SIXTYOPS_BENCH_MIKROTIK_IP` and
`SIXTYOPS_BENCH_MIKROTIK_KEY_USER` before startup. Verify recovery setup,
the approved SSH pin and the E60iUGS serial in inventory first.

1. As an authorized operator, send `POST /api/configs/{ip}/poll` with an
   `Idempotency-Key` that starts with `hex-access-`. Use a new key for each observation.
2. Follow `status_url` until the operation finishes. Require `success: true`.
3. Read `GET /api/configs/{ip}/latest`. Check the snapshot ID and hash.
   Require scope `ssh-account-before-enrollment` and zero candidate accounts and keys.

Manager streams `/export terse` through SSH twice. It writes no router file.
A missing end marker, an export error or inconsistent commands reject the capture.
Manager stores the first export inside the encrypted snapshot and verifies the
decrypted payload in the same transaction. The history view shows the command
digest, account counts, device binding and automatic RouterBOOT setting.
The raw script stays private. The export omits users and hidden secrets.
It cannot prove full recovery and does not clear backup alerts.
Keep writes disabled until the applicable recovery checks pass.

### Compare password and public-key login

Keep the password account unchanged. Have the operator enroll only the public
half of a dedicated Ed25519 key on a second read-only account. Restrict both
accounts to the bench source. Never change the router's global password policy
to make the test pass. Follow [MikroTik's SSH guidance](https://manual.mikrotik.com/docs/management-tools/ssh/).

Set `SIXTYOPS_BENCH_MIKROTIK_KEY_USER` to the separate account and
`SIXTYOPS_BENCH_MIKROTIK_KEY_FILE` to the absolute path of its private
OpenSSH key. The unattended bench requires a dedicated unencrypted key
with the same file and directory protections as the access record.
The command does not consult an SSH agent. Remove the lab authorization
when the test series ends.

```sh
cargo run --locked --manifest-path rust/Cargo.toml --features bench --example mikrotik_read -- --dry-run-both < "$APPROVED_ENDPOINT"
```

After enrollment and a successful dry run, repeat with `--read-both`.
The command alternates password and key logins twice. Each session must
verify the same host key and device identity. Stop at the first failure.
A password-only pass cannot qualify a release. Compare the private serial
record before and after every reboot. A new invocation cannot prove serial
continuity across runs.

### RouterOS 7.20.8 guest observations

On an isolated ARM64 CHR, the read-only Ed25519 login and a separate password
login each returned the installed version twice. The SSH key count matched
when filtered by username. Passing the result of `/user find` as the user
filter returned zero for the same enrolled account. Use the username.
Verify that the uploaded public file is complete before import. Require both a
matching key count and a fresh key-only login before recording success.
A guest login cannot verify a physical upgrade or an hEX S login.

## Physical RouterOS 6.x case

Hardware and installed patch version are TBD. Keep the v7 bench intact.
When a dedicated v6 device is available, record its starting state before any
upgrade. Verify local recovery, SSH trust and identity with HTTPS disabled.
Collect redacted fixtures for its exact model. Repeat discovery after the
model has a registered reader. Keep any SSH incompatibility visible.
Do not weaken the shared verifier to make a legacy device pass.

See the [firmware acceptance plan](mikrotik-firmware.md) for migration tests.
