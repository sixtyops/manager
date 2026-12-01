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

Expect: The runner group can publish to the sticky spool. Only root can access
`.claim`.

## Install the hook and check access

Use the approved hook from the trusted bench slice. Stage that reviewed file
at `/root/sixtyops-bench-hook` from a trusted checkout. Keep request pickup
disabled until this file is available.

```bash
install -d -o root -g root -m 0755 /usr/local/libexec
```

Expect: Root owns the hook directory. Group and other users lack write access.

```bash
install -o root -g root -m 0750 /root/sixtyops-bench-hook /usr/local/libexec/sixtyops-bench-hook
```

Expect: Root can execute the trusted hook. Its journal output contains only
sanitized test results.

Install the trusted bench programs and test copy:

```bash
install -d -o root -g root -m 0750 /usr/local/libexec/sixtyops-bench/trusted/trusted-source/tests/integration
install -o root -g root -m 0640 /root/sixtyops-manager/scripts/bench/integration_runner.py /root/sixtyops-manager/scripts/bench/memory_probe.py /usr/local/libexec/sixtyops-bench/trusted/
python3 -m venv /usr/local/libexec/sixtyops-bench/venv
```

Copy `tests/conftest.py`, `tests/integration/conftest.py`, and the five test
files listed in `scripts/bench/integration_runner.py` from the reviewed `main`
checkout under `trusted-source/tests`. Do not copy tests from the candidate
tag. Install the trusted test requirements into the fixed virtual environment.
Keep the Manager account and lab read-only account files under
`/etc/sixtyops-bench`, root-owned with mode `0600`. Keep the dev CA at
`/etc/sixtyops-bench/dev-ca.pem`. The memory probe receives no credentials.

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
runuser -u gh-runner-bench -- sh -c 'test -w /var/spool/sixtyops-bench && test ! -x /var/spool/sixtyops-bench/.claim && test ! -r /run/docker.sock && test ! -w /run/docker.sock && test ! -x /root && test ! -x /var/lib/sixtyops-bench && test ! -e "$HOME/.ssh" && test ! -r /var/lib/gh-runner-bench/.git-credentials && test ! -e "$HOME/.docker/config.json"'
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

After the controller restores and checks the previous Manager container, it
writes the bounded result to `/var/spool/sixtyops-bench/<sha>.result.json`.
The runner can read the result but cannot replace it. The result contains only
the candidate digest and version, health, integration counts, and the two RSS
measurements.

The JSON contains exactly `digest`, `sha`, and `tag`. Use `sha256:` followed
by 64 lowercase hex digits, a 40-digit lowercase hex commit SHA, and a
`vX.Y.Z-devN` tag. The file must belong to the runner, have one link, and fit
within 1,024 bytes. The journal records rejected requests, including requests
received while recovery is incomplete.

The hosted caller uses the approved build workflow at
`sixtyops/manager/.github/workflows/build-provenance.yml@58461f30890142ea3d2da2b45cf2dfba670f7346`.
The controller verifies build provenance and the signed source statement for
the requested digest, SHA, and tag before Docker pulls the image.

## Retry recovery

If recovery fails, leave `previous.json` in place. It contains private dev
configuration. Use the journal to find the failed operation and correct the
cause before retrying.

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
