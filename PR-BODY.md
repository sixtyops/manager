Adds durable firmware attempt states and the 0023 storage migration. The attempt record preserves its state across restart and limits each device to one active attempt.

Refs #1161
Part of #1068

Tests run: `cargo fmt --all`; `cargo test --locked recovery::restore::tests::accepts_catalogs_created_by_embedded_migrations` (pass). Full Cargo tests previously found a restore catalog fixture failure; the fixture now includes the migration gap rule and the focused test passes.

## Device test plan

- Bench: no device write; verify migration and state persistence offline.
- Canary: no device write; keep firmware dispatch disabled.
- Window: no device write; do not schedule a firmware window.
- Rollback: no device write; restore from a pre-change backup in offline validation.
- Waves: no device write; keep rollout disabled.

## Post-merge steps

- [ ] Confirm migration 0023 in the merged schema | owner: agent | check: read-back migration ledger
- [ ] Keep firmware dispatch disabled pending part 2b and proof gates | owner: agent | check: read-back rollout admission setting

🤖 Generated with [Claude Code](https://claude.com/claude-code)
