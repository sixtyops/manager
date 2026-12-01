# Install the bench controller on sixtyops manager dev

Use the sixtyops manager dev host console as root. These steps install the
controller and systemd units. They do not change the live host. The runner user
does not get sudo, Docker access, SSH keys, or access to host files.

The controller verifies each image with `gh attestation verify` against
`sixtyops/manager`. Install and authenticate GitHub CLI as root before enabling
the controller. The verifier needs access to GitHub's attestation service.

## Install paths

Install `controller.py` as `/usr/local/sbin/sixtyops-bench-controller`. Install
the three unit files in `/etc/systemd/system/` with the same file names shown
below. Install the later slice's trusted test hook at
`/usr/local/libexec/sixtyops-bench-hook`. Do not put repository files or host
credentials in that directory.

Create the runner account and the root-owned state and spool paths:

```bash
cd dev-host/bench-controller
```

Expect: The current directory contains the controller and systemd unit files.

```bash
useradd --system --create-home --home-dir /var/lib/gh-runner-bench --shell /usr/sbin/nologin gh-runner-bench
```

Expect: The command creates `gh-runner-bench` without sudo rights or login keys.

```bash
install -d -o root -g gh-runner-bench -m 0730 /var/spool/sixtyops-bench
```

Expect: Root owns the request spool. The runner group can create request files.

```bash
install -d -o root -g root -m 0700 /var/lib/sixtyops-bench
```

Expect: Only root can read the saved image configuration.

Create a private GitHub CLI configuration directory for attestation checks:

```bash
install -d -o root -g root -m 0700 /var/lib/sixtyops-bench/gh
```

Expect: Only root can read the attestation credentials.

Authenticate GitHub CLI as root:

```bash
GH_CONFIG_DIR=/var/lib/sixtyops-bench/gh gh auth login --hostname github.com --web
```

Expect: GitHub CLI can verify attestations from `sixtyops/manager`.

Copy the controller and units into these fixed paths, then set ownership and
permissions:

```bash
install -o root -g root -m 0750 controller.py /usr/local/sbin/sixtyops-bench-controller
```

Expect: The controller is executable by root only.

```bash
install -o root -g root -m 0644 sixtyops-bench.path sixtyops-bench.service sixtyops-bench-recover.service /etc/systemd/system/
```

Expect: systemd can read all three unit files.

The controller needs `/usr/bin/docker`, `/usr/bin/gh`, and the fixed hook path.
Install Docker Engine and GitHub CLI from the host's approved package sources.
Authenticate GitHub CLI as root. Do not copy its credentials to the runner.

## Enable recovery and request pickup

Reload systemd:

```bash
systemctl daemon-reload
```

Expect: systemd reads the installed units.

```bash
systemctl enable sixtyops-bench-recover.service
```

Expect: boot recovery will run before bench requests are accepted.

```bash
systemctl start sixtyops-bench-recover.service
```

Expect: any saved container state is recovered before request pickup starts.

```bash
systemctl enable --now sixtyops-bench.path
```

Expect: systemd watches for `/var/spool/sixtyops-bench/request.json`.

## Request format

The runner writes one JSON file to `/var/spool/sixtyops-bench/request.json`.
It contains exactly `digest`, `sha`, and `tag`. `digest` uses the form
`sha256:` followed by 64 lowercase hex digits. `sha` contains 40 lowercase hex
digits. `tag` uses the form `vX.Y.Z-devN`. The controller accepts no commands,
paths, mounts, or Compose data.

The candidate runs with no network, Docker socket, host namespace, privilege,
repository mount, or private host mount. It uses new disposable volumes for
`/app/data`, `/app/firmware`, and `/app/backups`. It is removed after the hook
returns. The controller restores the previous image and checks `/healthz`
before it clears saved state. A failed restore leaves the state file in place
and blocks every later request until boot recovery succeeds.
