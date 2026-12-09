# Manager 2.0.0 Rust standards

Apply these rules to first-party Rust code and review. Use the
[Pragmatic Rust Guidelines checklist](https://microsoft.github.io/rust-guidelines/guidelines/checklist/index.html)
for correctness, application, and project review. The Manager rules take priority
over the general advice in the [vendored skill](../.claude/skills/rust-best-practices/SKILL.md).

## Crates and modules

- Keep the Cargo workspace and all first-party Rust code in `rust/`.
  Python remains the default service until the 2.0.0 cutover.
- Start with one application package, a thin `main.rs`, and application modules in `lib.rs`.
  This keeps startup separate from code that tests need to call.
- Group code by responsibility. Put HTTP and templates, job execution, storage, and vendor I/O in separate modules.
  This gives each boundary one place to translate external types and errors.
- Keep axum, MiniJinja, SQLx, and vendor protocol types in their respective adapters.
  Manager policy can then use its own types and run without a server, database, or device.
- Use SQLx with SQLite first. Keep SQL and migrations in storage, with separate migration sets when PostgreSQL arrives.
  This keeps backend transaction details out of job policy.
- Ship one static binary with assets and migrations included. Keep core operations independent of Treehouse.
  An operator can install and recover Manager on one server.
- Keep items private by default. Add a trait, wrapper, or crate only for a current need.
  Each new interface adds code that callers and reviewers must understand.

## Errors and device writes

- Return `Result` with typed `thiserror` errors at boundaries. Preserve the source error when it is safe to do so.
  Callers can act on an error variant and operators can trace its cause.
- Use `anyhow` only in `main.rs` for top-level context. Use typed errors for expected failures.
  Callers can handle expected failures without parsing text or losing the error type.
- Deny `unwrap_used`, `expect_used`, and `panic` in service code.
  Invalid input and device failures must leave the process able to serve other work.
- Distinguish rejected requests, safe retries, and writes that require readback.
  Mark a failed write safe to retry only with evidence it had no effect.
  A timeout, disconnect, or cancellation after dispatch can hide a successful write.
- Persist write intent before dispatch. If a write can have reached the device, read back state before retry.
  A lost response or a process restart can leave the device and the job record out of sync.
- If readback cannot establish the device state, block the retry and keep the recovery record.
  A second write must wait until Manager can decide whether it is necessary and safe.
- Require readback even after the lease expires. Lease expiry alone cannot authorize replay of an uncertain write.
  The device can apply a write after Manager loses contact with the worker.
- Use the common executor to enforce durable approval, Stop, ownership, and rollout gates before dispatch.
  Web handlers and vendor adapters must share the same write rules.

## Async work and cancellation

- Use Tokio with a named owner for each task. Retain a join handle or register the task with a supervisor.
  The owner must observe failures and wait for task completion during shutdown.
- Bound work before spawning tasks. Give device and network calls explicit deadlines.
  A slow device must consume only a limited share of worker capacity.
- Use monotonic time for in-process deadlines and elapsed time. Persist UTC timestamps for audit and cross-restart decisions.
  A wall-clock adjustment must leave a running deadline intact.
- Keep blocking I/O and CPU-heavy work off async workers. Limit blocking work before submission.
  Blocking work can otherwise delay unrelated requests and shutdown.
- Release locks and database transactions before awaiting network I/O. Deny `await_holding_lock`.
  Short critical sections keep other jobs and requests moving.
- Use cancel-safe futures in `tokio::select!`. If dropping a future loses progress, retain it across selections or keep it in its owning task.
  A losing branch is dropped and can leave partial I/O or state changes.
- On shutdown, stop new claims and permits, signal task owners, and wait within a defined deadline.
  Shutdown must stop new work while active work can finish or record recovery state.
- Preserve enough durable state to recover each in-flight write if shutdown expires or the process stops.
  A dropped future cannot undo a device write.

## Unsafe code

- Set `unsafe_code = "deny"` in workspace lints and inherit it in each crate. Require design review before a local exception.
  A first-party change to memory safety needs an explicit decision.
- Isolate any approved exception behind a safe interface. Deny `unsafe_op_in_unsafe_fn`.
  Reviewers can inspect each unsafe operation and its caller contract.
- Put a `SAFETY:` comment at each unsafe block or unsafe implementation. State the invariant and how the code satisfies it.
  A reviewer must be able to verify the safety argument from the code.

## Tests

- Put unit tests next to their modules. Test parsers, state transitions, and policy as small deterministic units.
  These tests locate failures without service setup.
- Keep black-box acceptance tests in `acceptance/`. Run them in offline CI against the built binary and fake devices.
  They verify operator-visible behavior through the same interfaces an operator uses.
- Use property tests for rollout order, Stop, leases, and other invariants.
  Generated inputs and action sequences exercise cases that examples can miss.
- Use fakes and sanitized fixtures at external boundaries. Exercise Manager's own code directly and use real temporary databases for storage contracts.
  Tests must detect integration failures and remain valid when internal calls change.
- Test recovery at the dispatch boundary. Let a fake radio apply the write and withhold the reply.
  Abort the worker or inject a panic before it records success. Verify that the supervisor observes the failure.
  Restart Manager. Verify that committed intent survives and readback precedes any second dispatch.
  If readback fails, verify that the attempt stays blocked and no second write goes out.
  This sequence tests recovery after a device applies a write that Manager cannot confirm.
- Simulate a wall-clock jump during a pending write. Verify that the monotonic deadline holds and lease expiry cannot authorize replay.
  A clock adjustment must leave the pending write subject to the same readback rule.

## Tracing and configuration

- Use structured `tracing` spans for requests, jobs, and attempts. Record the operation, outcome, and stable correlation IDs.
  Operators can follow one failure from admission through recovery.
- Keep metrics labels bounded. Keep the durable write audit in SQL.
  Metrics stay affordable and audit records survive log rotation.
- Redact secrets from errors, logs, traces, and test artifacts. Record allowlisted fields from device responses.
  Device credentials and tokens must stay out of diagnostic output.
- Omit or redact credentials in `Debug` for secret-bearing types. Use a synthetic marker to check `Display` and `Debug`
  for errors and each source in the chain. Check captured tracing events and span fields for the same marker.
  Include a secret-bearing function argument, because instrumentation can format it with `Debug`.
- Load typed configuration at startup. Apply defaults, TOML, and prefixed environment overrides in that order.
  Explicit precedence gives operators one way to predict the effective configuration.
- Validate configuration before starting work. Store operator settings in the database and read secrets from protected storage.
  Startup can reject invalid limits before jobs run, and operators can manage settings without exposing secrets.

## Dependencies and CI

- Use Rust edition 2024. Pin the validated stable toolchain, including rustfmt and Clippy, when the workspace starts.
  Developers and CI must format and check with the same tools.
- Commit `Cargo.lock` so CI checks the dependency graph used to ship.
- Declare and test a separate minimum supported Rust version (`rust-version`) only when a caller or deployment needs one.
  The application toolchain pin controls release builds.
- Enable only needed Cargo features. Review new dependencies for license, maintenance, and impact on the static build.
  Each feature can add compile time, dependencies, or deployment requirements.
- Set `publish = false` on Manager packages and inherit `license-file` from the workspace.
  The [root license](../LICENSE) applies to Manager. Cargo Deny checks third-party licenses against the allowlist.
- Run a pinned Cargo Deny version to check advisories, licenses, bans, and sources.
  Review duplicate versions and record the owner, reason, and expiry of any advisory exception.
  The dependency graph must meet the policy in [rust/deny.toml](../rust/deny.toml).
- Validate the first locked release graph on the static musl target. Inspect transitive features for the release feature set.
  Record the specific dependency and license before expanding the allowlist. Target and feature choices can change the graph.
- Add these lints to `rust/Cargo.toml` when the workspace starts. Set `workspace = true` in each crate's `[lints]` table.
  This applies the service panic policy to local checks as well as CI.

  ```toml
  [workspace.lints.clippy]
  unwrap_used = "deny"
  expect_used = "deny"
  panic = "deny"
  ```

- Run the Cargo gates from `rust/` once the workspace exists. If features conflict, check each supported feature set separately.
  Every shipped feature set must pass the checks.

  ```sh
  cd rust
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets --all-features --locked -- \
    -D warnings -D clippy::pedantic -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic
  cargo deny --all-features --locked check
  cargo test --workspace --all-features --locked
  ```

  Use the templates in [rust/rustfmt.toml](../rust/rustfmt.toml) and
  [rust/clippy.toml](../rust/clippy.toml) for the workspace.

- Run the repository's `acceptance/` suite as a separate CI gate.
  A passing unit test can miss a regression at a public interface.
- Use `#[expect]` with a reason for a narrow Clippy exception.
  A narrow exception keeps the lint active elsewhere and flags stale exceptions.

## Performance and memory

- Use bounded queues and channels. Define what happens at capacity, such as backpressure or coalescing duplicate polls.
  Bursts must have a known memory limit and an explicit effect on callers.
- Limit task counts, connections, caches, and buffers. Stream firmware and cap device response sizes.
  Resource use must track configured limits as the fleet grows.
- Profile a release build with a replay of 2,000 devices on one server. Track memory, CPU, poll freshness, queue age, and backup completion.
  These measurements show if the first deployment target fits on one server.
- Use the same limits and measurements to test the path to 10,000 devices.
  Scaling decisions need workload evidence.

## Names and documentation

## API-first

- Map each UI action to one documented public API call. Make the UI use that call; do not add a UI-only path.
- Provide a read-only validate/preview call for standards and custom templates. Return schema errors, capability gaps by vendor, model, and firmware, blast radius, and change class.
- Route every API change, whether made by a user or agent, through the same write executor, safety layer, jobs, and audit as a UI change. Record the actor as the user or API token.
- Keep any future MCP server as a thin layer over this API with no independent logic.

- Use standard Rust casing. Name modules and types for their domain role and functions for their action.
  The name must tell readers where behavior belongs and what a call does.
- Use domain types for identifiers and quantities that must stay distinct. Name scalar units when a domain type adds no value.
  The compiler and code reviewers can detect unit or identifier mix-ups.
- Document public contracts with rustdoc. Include applicable errors, side effects, cancellation behavior, and safety requirements.
  A caller can use the interface without inspecting its implementation.
- Prefer clear names, small functions, types, and tests over explanatory comments. Delete a comment that restates what the code does.
  Code that explains itself cannot drift from its comment.
- Keep a comment only when it states a reason the code cannot show: a safety or `unsafe` invariant, a protocol or device quirk, or a link to a spec or issue. Keep the rustdoc that a public contract needs. Use doctests for public examples that can run.
  These comments carry facts that a reader cannot get from the code.
- Reviewers flag each comment that restates the code as NON-BLOCKING and ask to delete it or replace it with a better name, type, or test.
  The review loop enforces the rule on every PR.
