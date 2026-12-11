# Rust 2.0.0 agent rules

Follow [AGENTS.md](../AGENTS.md) first. Apply these rules to `rust/**`.

## Workspace and cutover scope

- Follow [Rust standards](../docs/rust-standards.md) and load [rust-best-practices](../.claude/skills/rust-best-practices/SKILL.md) for Rust work.
- Keep all Rust code and its Cargo workspace in `rust/` alongside Python on `main`.
- Before 2.0.0, keep Rust changes out of `scripts/install.sh`, the root `Dockerfile`, and the default service.
- Remove the Python implementation in one PR at the 2.0.0 cutover.

## Shared-host Cargo target directory

- On shared hosts, use one Cargo target per toolchain and host.
- Before any Cargo command, export `CARGO_TARGET_DIR=$HOME/.cache/manager/cargo-target/<toolchain>-<host triple>` (for example, `1.100.1-aarch64-apple-darwin`).
- Never build in `<worktree>/rust/target`. Each copy uses many GiB and filled the build host disk on 2026-12-10.
- Wait for Cargo's target-dir lock during parallel builds. Never work around the lock. CI stays unchanged.

## Design and safety boundaries

- Keep module boundaries narrow. Add abstractions only for a current need.
- Use typed `thiserror` errors at boundaries.
- Read back uncertain device writes before retry.
- Use cancel-safe selects and supervise tasks through shutdown.
- Deny unsafe code unless design review approves a local exception with a `SAFETY:` comment.

## Required Cargo checks

- Run Cargo checks from `rust/` with the commands in [Rust standards](../docs/rust-standards.md).
- Pass `rustfmt --check`, Clippy `-D warnings` with pedantic, `cargo deny`, `cargo test`, and the repository `acceptance/` suite (see [acceptance/README.md](../acceptance/README.md) and [tests/AGENTS.md](../tests/AGENTS.md)).
