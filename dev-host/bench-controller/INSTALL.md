# Install the bench controller on the Manager dev host

Use the authorized dev host console as root. This procedure installs a runner
account, a bounded spool, and systemd units. Start request pickup only after the
trusted hook and preflight checks pass.

## Prepare the host

Start with the working Docker Engine and running `sixtyops-dev` container from
the dev-host procedure. The Docker daemon must use user namespace remapping.
Remapping changes which Docker objects are visible. If the operator needs to
enable it, restore the working dev container under the remapped daemon before
continuing. Keep the runner account dedicated to this bench.

```bash
cd /root
```

Expect: The root home directory is current.

```bash
apt-get update
```

Expect: The host refreshes its approved package indexes.

```bash
apt-get install -y git python3 gh sudo
```

Expect: Git, Python 3, GitHub CLI, and sudo are installed. Use an approved GitHub
CLI package with `gh attestation verify --signer-digest` support.

```bash
/usr/bin/docker info --format '{{json .SecurityOptions}}'
```

Expect: The daemon reports `name=userns`.

```bash
/usr/bin/docker container inspect --format '{{.State.Running}} {{.Config.Image}}' sixtyops-dev
```

Expect: Docker reports `true` and the Manager registry image reference.

```bash
git clone --branch main https://github.com/sixtyops/manager.git /root/sixtyops-manager
```

Expect: The checkout contains the approved controller on `main`. If the checkout
already exists, use it after confirming it contains the approved revision.

```bash
cd /root/sixtyops-manager/dev-host/bench-controller
```

Expect: The current directory contains `controller.py` and the bench unit files.

## Install the controller and spool

```bash
groupadd --system sixtyops-bench-spool
```

Expect: The dedicated spool group exists.

```bash
useradd --system --user-group --groups sixtyops-bench-spool --create-home --home-dir /var/lib/gh-runner-bench --shell /usr/sbin/nologin gh-runner-bench
```

Expect: The runner has a private primary group and the spool group.

```bash
install -d -o root -g root -m 0700 /var/lib/sixtyops-bench /var/lib/sixtyops-bench/gh /var/lib/sixtyops-bench/docker /var/spool/sixtyops-bench
```

Expect: The state, lock, and credential directories are private. The spool
mount point stays private when the mount is down.

```bash
install -o root -g root -m 0750 controller.py /usr/local/sbin/sixtyops-bench-controller
```

Expect: Root can execute the controller.

```bash
install -o root -g root -m 0755 submit.py /usr/local/bin/sixtyops-bench-submit
```

Expect: The runner can execute the request publisher.

```bash
install -o root -g root -m 0644 sixtyops-bench.path sixtyops-bench.service sixtyops-bench-recover.service 'var-spool-sixtyops\x2dbench.mount' /etc/systemd/system/
```

Expect: systemd can read the three bench units and the spool mount unit.

```bash
install -o root -g root -m 0644 sixtyops-bench-tmpfiles.conf /etc/tmpfiles.d/sixtyops-bench.conf
```

Expect: The tmpfiles configuration sets permissions inside the mount at boot.

```bash
systemctl daemon-reload
```

Expect: systemd reads the installed units.

```bash
systemctl enable --now 'var-spool-sixtyops\x2dbench.mount'
```

Expect: systemd mounts a 1 MiB tmpfs with 64 inodes and mounts it again at boot.

```bash
systemd-tmpfiles --create /etc/tmpfiles.d/sixtyops-bench.conf
```

Expect: The runner group can publish to the sticky spool and read files in
`results`. Only root can write to `results` or access `.claim`.

## Install the hook and check access

Install the hook and its probe files from the reviewed checkout at
`/root/sixtyops-manager`. Keep request pickup disabled until these files are
available.

```bash
install -d -o root -g root -m 0755 /usr/local/libexec
```

Expect: Root owns the hook directory. Group and other users lack write access.

```bash
install -o root -g root -m 0750 /root/sixtyops-manager/scripts/bench/controller_hook.py /usr/local/libexec/sixtyops-bench-hook
install -o root -g root -m 0644 /root/sixtyops-manager/scripts/bench/storage_verifier.py /usr/local/libexec/
install -o root -g root -m 0644 /root/sixtyops-manager/dev-host/bench-controller/acceptance_contract.py /usr/local/libexec/
```

Expect: Root can execute the trusted hook, and `gh-runner-bench` can read `/usr/local/libexec/acceptance_contract.py`. On an upgraded host, remove any old `/usr/local/libexec/memory_probe_contract.py` if present. The memory workload is the hidden command `sixtyops-manager __snapshot-memory 100|200` inside the verified candidate image. The hook starts it offline as UID and GID 1500 with writable tmpfs paths owned by that user, serves fixtures, freezes the container, and measures cgroup peak and RSS from the host. The workload reports no measurement.
The controller records each probe container name before it starts that probe
and passes the verified image digest to the hook. Recovery removes containers that
match the recorded names, image, and run label. The controller rejects images
that declare Docker volumes. Docker logging is disabled for bench containers.

Install the host distribution's `busybox-static`, `binutils`, and
`python3-cryptography` packages. The host verifier (`storage_verifier.py`) uses
the `nobody` account and the system Python to verify Manager 2.0 storage
(`bench.db`, `bench.db-wal`, `bench.key`): the exact device set, one snapshot
per device, decrypted snapshot content matching the fixture, and snapshots
stored only in the WAL. Each size (`100` and `200`) runs once before the
controller stops the dev service. After recovery, the bench summary shows
the host memory measurements. Check the service journal for both storage
verdicts.
The hook uses `readelf` to check that `/usr/bin/busybox` has no dynamic loader.
Install the updated service unit with the controller and hook. The unit allows
the hook to write to the cgroup freezer and reset the memory peak.

Before each request can stop the dev service, the hook checks cgroup v2
memory and freeze controls and host RSS access. It then freezes the fixture
setup container with responses disabled and records its identity in the
service journal. Both setup containers must be removed before the dev service
stops. If an interrupted setup leaves a reserved container, inspect
`sixtyops-bench-preflight` and `sixtyops-bench-fixture-setup` before retrying.

The controller allows each hook call up to 65 seconds, subject to the
remaining run time. It sets the hook deadline 2 seconds earlier. The hook
reserves the last 10 seconds for cleanup. Each 100- or 200-config workload
has a 1 GiB memory limit, 5 seconds for startup and 30 seconds for measurement.
The hook allows up to 2 seconds for each freeze and up to 10 seconds for
storage verification. It samples host RSS every 0.1 seconds.

```bash
env GH_CONFIG_DIR=/var/lib/sixtyops-bench/gh gh auth login --hostname github.com --web
```

Expect: The approved verifier identity can read the Manager attestations.

If GHCR requires authentication, enter the approved verifier credentials at
the Docker prompts.

```bash
env DOCKER_CONFIG=/var/lib/sixtyops-bench/docker /usr/bin/docker login ghcr.io
```

Expect: Docker reports `Login Succeeded` and stores the registry configuration
in the private Docker directory.

```bash
id gh-runner-bench
```

Expect: Group membership lists only `gh-runner-bench` and `sixtyops-bench-spool`.

```bash
sudo -l -U gh-runner-bench
```

Expect: sudo reports that the runner cannot run sudo.

```bash
runuser -u gh-runner-bench -- sh -c 'test -w /var/spool/sixtyops-bench && test -x /var/spool/sixtyops-bench/results && test ! -w /var/spool/sixtyops-bench/results && test ! -x /var/spool/sixtyops-bench/.claim && test ! -r /run/docker.sock && test ! -w /run/docker.sock && test ! -x /root && test ! -x /var/lib/sixtyops-bench && test ! -e "$HOME/.ssh" && test ! -r /var/lib/gh-runner-bench/.git-credentials && test ! -e "$HOME/.docker/config.json"'
```

Expect: Exit status 0. The runner can publish in the spool. The checks reject
access to the private claim, Docker socket, root home, state, and runner
credentials. Keep the runner free of SSH keys and host credentials.

```bash
env GH_CONFIG_DIR=/var/lib/sixtyops-bench/gh DOCKER_CONFIG=/var/lib/sixtyops-bench/docker /usr/local/sbin/sixtyops-bench-controller --preflight
```

Expect: Exit status 0. The hook, spool limits, GitHub authentication, and
Docker namespace checks pass.

## Enable recovery and request pickup

```bash
systemctl enable --now sixtyops-bench-recover.service
```

Expect: Recovery exits successfully. At boot, the request service waits for
recovery to finish.

```bash
systemctl enable --now sixtyops-bench.path
```

Expect: The path unit begins watching `/var/spool/sixtyops-bench/request.json`.

## Submit a request

Write the complete JSON to a new temporary file in the spool and close it.
Set `request_tmp` to the full path of that file and run this command as the
runner.

```bash
/usr/local/bin/sixtyops-bench-submit "$request_tmp"
```

Expect: Exit status 0. The publisher renames the staging file to `request.json`
in one operation. If a request is pending, the publisher reports a busy slot
and exits with status 1. Retry with the same staging file after the slot clears.
Do not edit a published file.

The JSON contains exactly `digest`, `sha`, `tag`, and `request_id`. Use `sha256:`
followed by 64 lowercase hex digits, a 40-digit lowercase hex commit SHA, and
a `vX.Y.Z-devN` tag or `v2.0.0`. For `request_id`, join the run ID and attempt number with
a hyphen, for example `123456-1`. Use 1 to 20 decimal digits for the ID and
1 to 10 for the attempt. Use a fresh ID and attempt pair for each request.
Read the diagnostic result in `results/<request_id>.result.json`. The request
file must belong to the runner, have one link, and fit within 1,024 bytes. The
journal records rejected requests, including requests received while recovery
is incomplete.

The hosted caller uses the approved build workflow at
`sixtyops/manager/.github/workflows/build-provenance.yml@f14e5b35ac8595de48960473f5536ad41f3caab1`.
The controller verifies build provenance and the signed source statement for
the requested digest, SHA, and tag before Docker pulls the image.

## Retry recovery

If recovery fails, leave `previous.json` in place. It contains private dev
configuration. Use the journal to find the failed operation and correct the
cause before retrying. If the spool mount failed, recovery can still restore
the service and retain a recent pending result. Start the spool mount and run
the tmpfiles command from the installation steps before you retry publication.

```bash
journalctl -u sixtyops-bench.service -u sixtyops-bench-recover.service -n 50 --no-pager
```

Expect: The journal shows the failed bench or recovery operation.

```bash
systemctl stop sixtyops-bench.path
```

Expect: The watcher stops starting new runs. Wait for an active bench service
to finish before starting manual recovery.

```bash
systemctl start sixtyops-bench-recover.service
```

Expect: Recovery confirms the saved container and image IDs, checks
`/healthz`, and removes the run's disposable volumes before clearing state.

```bash
test ! -e /var/lib/sixtyops-bench/previous.json
```

Expect: Exit status 0. Recovery cleared the saved state.

```bash
systemctl reset-failed sixtyops-bench.service sixtyops-bench-recover.service sixtyops-bench.path
```

Expect: systemd resets any failed state and start limits.

```bash
systemctl start sixtyops-bench.path
```

Expect: The watcher starts again.

```bash
systemctl status sixtyops-bench.path --no-pager
```

Expect: The watcher reports `active (waiting)` or `active (running)` if a
request is already pending.

## Install the candidate network route

Install the distribution's `nftables` package. Install the route module and
trusted client next to the controller.

```bash
install -o root -g root -m 0644 candidate_route.py /usr/local/sbin/
install -o root -g root -m 0644 /root/sixtyops-manager/scripts/bench/trusted_api/client.py /usr/local/sbin/trusted_client.py
```

Keep `candidate-route.json` absent until all six API bench slices are
installed and the operator approves hardware execution. To enable the route,
use root-owned files with mode `0600` in `/var/lib/sixtyops-bench`.
Provide `candidate-route.json` with the dedicated lab interface and two
approved IPv4 TCP endpoints. This example uses documentation addresses.

```json
{"interface":"lab0","ap":["192.0.2.10",443],"cpe":["192.0.2.11",443]}
```

Provide `candidate-route.pem` with a certificate for IP SAN `127.0.0.1`,
`candidate-route.key` with its private key. Install the issuing CA as
`/usr/local/sbin/candidate-ca.pem` with mode `0644` so the client can read it.
Verify that the lab devices cannot forward traffic onward. Leave the controller's
nftables table installed while candidate cleanup is unconfirmed.

### Candidate accounts and firmware inputs

Install the current controller, route module and trusted client together.
Keep the route disabled until the installation and operator approval are
complete.

In the controller state directory, prepare a root-owned
`candidate-inputs.json` file with mode `0600`. Set these fields.

| Field | Value |
| --- | --- |
| `endpoints` | The exact AP and CPE address and port pairs from `candidate-route.json`, in AP then CPE order. |
| `username`, `password` | Dedicated lab device credentials. |
| `firmware` | A map from each approved firmware filename to its lowercase SHA-256 digest in hex. |

Place the approved artifacts in the root-owned `candidate-firmware/`
directory with mode `0700`. Name each file after its digest and set mode
`0600`. The combined size limit is 128 MiB. The controller verifies the
bytes before forwarding them. The candidate uses a fresh admin password
and a fresh operator password on each run. Provisioning keeps device egress
blocked and requires empty device inventory. Candidate cleanup removes the
accounts and uploaded files with the disposable volumes.

### Independent device observer

Install the observer beside the current controller.

```bash
install -o root -g root -m 0644 device_observer.py /usr/local/sbin/
```

Prepare `device-observer.json` in the controller state directory. Set owner
`root` and mode `0600`. Use the exact keys `ap` and `cpe`. For each device,
set these fields.

| Field | Value |
| --- | --- |
| `address`, `port` | The approved IPv4 address and HTTPS port from the corresponding route entry. |
| `model`, `serial` | The exact values from the approved device's system status. |
| `certificate_sha256` | Lowercase hex SHA-256 of the exact device leaf certificate in DER format. Obtain it through an approved independent channel. Require a distinct certificate and private key for each device. |
| `username`, `password` | An account that can read system status and boot bank. Use credentials separate from the candidate's lab credentials. |

Keep the observer manifest in controller state, outside candidate mounts
and provisioning inputs. Replace a certificate pin only after you verify
the replacement independently. Keep the route disabled until all six slices
are installed and the operator approves hardware execution.

### Lab firmware runner

Install the runner next to the controller. Install the matching trusted client
and observer from the same revision.

```bash
install -o root -g root -m 0644 lab_firmware.py /usr/local/sbin/
```

Keep hardware execution off until the acceptance slice is installed. The
request watcher cannot approve a hardware run. The operator must approve use of
the dedicated AP and CPE and the staged target and baseline images for each.
The acceptance caller must pass `operator_approved_hardware=True` explicitly.
Supply a plan with one entry each for `ap` and `cpe`. Each entry specifies
`target_file`, `target_version`, `baseline_file` and `baseline_version`.
Both filenames must be in the staged firmware inputs. The baseline version
must match the independent observation.

If the controller reports unverified lab recovery, it retains `previous.json`
after restoring the dev service and removing disposable resources. Keep that
journal until the operator verifies lab recovery. New requests remain blocked
while the journal is present.

## Enable acceptance for one request

Before the first bench run, create the GitHub Actions `dev-bench` environment with a required reviewer so the bench job pauses for operator approval instead of starting immediately after the build.

Install the fixed manifest beside the installed trusted client.

```bash
install -o root -g root -m 0644 /root/sixtyops-manager/scripts/bench/trusted_api/manifest.json /usr/local/sbin/manifest.json
```

Run each bench in this order:
1. Dispatch Dev bench with the signed tag, then wait for its build job to publish the candidate digest.
2. While the bench job waits on the `dev-bench` environment reviewer, put a root-owned file with mode `0600` at `/var/lib/sixtyops-bench/lab-approval.json`. Set `request` to an object with the exact `request_id`, `sha` and `digest` from the approved bench request. Set `firmware` to the AP and CPE plan described above.
3. Approve the waiting `dev-bench` environment review so the job submits the request.

The controller consumes this file before accessing the lab. A new attempt
requires a new approval. Keep the route configuration absent for offline runs.

Read `results/<request_id>.acceptance.json` for release evidence. The
version 1 record contains the request ID, SHA, image digest, run ID,
suite revision, lab manifest fingerprint, completion time in Unix seconds,
fixed API cases, independent device observations, and storage and recovery
verdicts. The suite revision hashes the installed trusted files. The lab
manifest fingerprint covers the approved device identities, endpoints,
certificate pins, interface and firmware plan. Both fingerprints exclude
credentials. Check the ownership and mode of the result directory and file,
the exact bindings, and the evidence age (less than 40 minutes). The
controller retains the current request's result files on the spool.

The workflow still reads `results/<request_id>.result.json` for its
memory summary. That file alone gives no release evidence.
