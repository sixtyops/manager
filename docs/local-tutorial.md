# Local offline developer tutorial

This walkthrough builds and runs SixtyOps Manager on loopback with an isolated temporary database. It makes no network calls to live radios or external hosts.

## Prerequisites

- Rust toolchain pinned in [`rust/rust-toolchain.toml`](../rust/rust-toolchain.toml) (`1.100.1`, with `clippy` and `rustfmt`)
- Node.js 24 (`npm`)
- Python 3.12 or newer (for repository linters and acceptance tests)

## 1. Build the embedded SvelteKit console

Manager embeds the built web console into the Rust binary. From the repository root, build `web/` first:

```sh
(cd web && npm ci --ignore-scripts && npm run build)
```

## 2. Start Manager against an isolated loopback workspace

Create a private temporary directory outside the checkout so local test state never touches your working tree. Set `CARGO_TARGET_DIR` to the shared host cache per [`AGENTS.md`](../AGENTS.md#rust):

```sh
dev_dir=$(mktemp -d)
mkdir -p "$dev_dir/data" "$dev_dir/keys"
chmod 700 "$dev_dir/data" "$dev_dir/keys"

export CARGO_TARGET_DIR="$HOME/.cache/manager/cargo-target/$(cd rust && rustup show active-toolchain | cut -d' ' -f1)"
MANAGER_DB_PATH="$dev_dir/data/manager.db" \
MANAGER_KEY_DIR="$dev_dir/keys" \
MANAGER_ALLOW_GENERIC_ADMIN_SETUP=1 \
  cargo run --manifest-path rust/Cargo.toml --locked --bin sixtyops-manager
```

`MANAGER_ALLOW_GENERIC_ADMIN_SETUP=1` is for local development only. Production installs omit it and require a named human administrator account.

## 3. Complete local setup and inspect the console

In a second terminal, confirm the loopback health check responds with HTTP 200:

```sh
curl -fsS http://127.0.0.1:8000/healthz
```

Then open `http://127.0.0.1:8000/` in a browser:

1. **Create the local admin** on `/setup` (passwords require at least 12 characters) and sign in on `/login`.
2. **Initialize the recovery key** under **More** so encrypted secret storage is ready before creating credentials (`GET /api/recovery/status` reports verified status).
3. **Create a sample site** under **Fleet** (or via `POST /api/sites`) without adding any live radio.
4. **Preview a config standard** under **Config** (or `POST /api/config-jobs/preview`). Because the shipped production capability evidence table is empty and no live devices exist, preview stays read-only and fail-closed (`held` / `Unknown`).

Stop the service with `Ctrl+C` when finished.

## 4. Run offline checks

From the repository root, run the deterministic linters and unit tests:

```sh
python3 scripts/lint_manager.py
python3 -m unittest discover -s tests -p "test_lint_*.py" -v
(cd rust && cargo fmt --all -- --check && cargo test --workspace --all-features --locked)
```

To run the full black-box loopback acceptance suite against the compiled binary (using local fake devices, no real hardware), follow the [acceptance suite guide](../acceptance/README.md).

## 5. Clean up

Remove your temporary workspace when done:

```sh
rm -rf "$dev_dir"
```

## Next steps

- [Rust standards](rust-standards.md) for error handling, async cancellation, and CI Cargo gates
- [Vendor onboarding guide](vendor-onboarding.md) to add a model or vendor driver
- [Repository & API guide](repository-guide.md) for module-level HTTP/WS API references
- [Deployment](deployment.md) for production Docker Compose and HTTPS reverse-proxy controls
