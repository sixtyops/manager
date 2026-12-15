# SixtyOps Manager

SixtyOps Manager keeps WISP firmware current and checks configuration compliance across a multi-vendor fleet. The Rust service embeds the SvelteKit operator console at `/`.

- [Deployment](docs/deployment.md)
- [North Star](docs/north-star.md)
- [Repository guide](docs/repository-guide.md)
- [Archived dashboard and graph behavior](docs/v1-dashboard/README.md)

## Local development

Build the console before starting the Rust service. From the repository root:

```sh
(cd web && npm ci --ignore-scripts && npm run build)
cd rust
export CARGO_TARGET_DIR="$HOME/.cache/manager/cargo-target/$(rustup show active-toolchain | cut -d' ' -f1)"
MANAGER_ALLOW_GENERIC_ADMIN_SETUP=1 cargo run --locked --bin sixtyops-manager
```

Open `http://127.0.0.1:8000/`. Run the [acceptance suite](acceptance/README.md) against the compiled service.
