# Vendored Rust Best Practices skill

Claude Code loads this directory from `.claude/skills/`. Codex uses the link in
`.agents/skills/`. Update the files in this directory for both tools.

- **Skill source.** Apollo GraphQL `skills/rust-best-practices` at commit
  [`13ff45733a4baad1ce6e935450c93eb2655ebae4`](https://github.com/apollographql/skills/tree/13ff45733a4baad1ce6e935450c93eb2655ebae4/skills/rust-best-practices).
  The [MIT license](LICENSE-MIT) includes the upstream copyright notice.
- **Handbook source.** Apollo GraphQL `rust-best-practices/book` at commit
  [`92ecb8f81d391dccc9fd86872948225867912d00`](https://github.com/apollographql/rust-best-practices/tree/92ecb8f81d391dccc9fd86872948225867912d00/book).
  Chapters 1 through 9 in `references/` derive from this handbook. The
  [Apache License 2.0](LICENSE-APACHE) applies to that material.
- **SixtyOps edits.** The skill points to Manager's standards for the toolchain
  and uses the session's tool permissions. The chapters include handbook
  attribution and whitespace cleanup. Chapter 9 corrects the `&mut T` row.
  [Rust reference rules](https://doc.rust-lang.org/std/marker/trait.Sync.html)
