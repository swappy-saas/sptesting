# Contributing to sptesting

Conventions for contributors and coding agents working on this repository.

## Language

- Everything is written in **English**: code, comments, documentation, error and log
  messages, test names, fixtures, commit messages.

## Code

- **No `unwrap` / `expect`**, tests included: clippy denies `unwrap_used` and `expect_used`
  for the whole workspace (`expect_err` / `unwrap_err` too). Library code propagates errors;
  tests return `Result` and use `?` (`#[scenario]` tests may return `Result<(), E>` with
  `E: Debug`). `panic!` and `assert!` remain available when a test must fail on purpose.
- **Typed errors** with `thiserror`: add a variant to `ScenarioError` / `MappingError` with an
  actionable message rather than returning strings.
- **No speculative generalization**: no option, parameter, variant or branch without a use
  today.
- Comments describe the code that exists; history and rationale for changes belong in commit
  messages and pull requests.
- **Never reference a third-party company, product or private project** anywhere in the
  repository: examples and fixtures use neutral domains (the test fixture is a library:
  members, books, loans…). The only exception is the public services that sptesting mocks
  (S3, Redis, SFTP, SMTP, Firebase Cloud Messaging, Slack, Pennylane), named for what they are.

## Before pushing

```sh
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

- Without `DATABASE_URL`, the tests run on the embedded Postgres server (under
  `~/.cache/sptesting/postgres`, or under `servers_dir` / `SPTESTING_SERVERS_DIR` when set); with it, on that server, through a **superuser** connection
  (sptesting creates and drops its own `sptesting_*` databases and a read-only role).
- The Redis tests download Valkey (Linux, macOS) or use the binary named by
  `SPTESTING_VALKEY_BIN`.
- Clippy and the tests must pass without warnings or failures.

## Compatibility rules

- When the public API or the behavior visible to users changes (configuration, scenario
  format, `#[scenario]` arguments, `ScenarioContext`), update `README.md` and `CHANGELOG.md` in
  the same change.
- Templates are shared between checkouts and named after the hash of their content. When the
  content **built** into a template changes for the same schema and scenarios (loading,
  introspection, generated values, id derivation…), bump `FORMAT_VERSION` in
  `crates/sptesting/src/graph.rs` so that stale templates are not reused.

## Commits

- [Conventional commits](https://www.conventionalcommits.org/): `feat:`, `fix:`, `test:`,
  `docs:`, `refactor:`, `build:`, `chore:`…, with an optional scope (`feat(macros): …`).
- Each commit compiles and passes clippy.

## Releasing

Both crates share the version of `[workspace.package]` in `Cargo.toml`; `sptesting` depends on
`sptesting_macros` by `path` and exact `version`, so `sptesting_macros` is always published
first.

1. **First publication (manual, once)**: from an up-to-date `main`, with a crates.io token of
   an owner account:

   ```sh
   cargo publish -p sptesting_macros
   cargo publish -p sptesting
   ```

2. **Trusted Publishing**: on crates.io, in the settings of each crate (`sptesting_macros`
   and `sptesting`), add a trusted publisher of type GitHub for the repository hosting this project (owner and
   repository `sptesting`), workflow `release.yml` (no environment).
3. **Owners**: add a GitHub team of the organization (`<org>/<team>`) as owner of both crates, so that
   publishing does not depend on one person:

   ```sh
   cargo owner --add github:<org>:<team> sptesting
   cargo owner --add github:<org>:<team> sptesting_macros
   ```

   The organization must have authorized the crates.io application on GitHub, and
   the person who adds the team must be a member of it.

4. **Valkey binaries for macOS**: when `VALKEY_VERSION` (`crates/sptesting/src/valkey.rs`)
   changes, run the `Valkey binaries` workflow (Actions → Valkey binaries → Run workflow, with
   that version) before publishing: it attaches the macOS builds to the release
   `binaries-valkey-<version>`, from which sptesting downloads them. The Linux checksums of
   `LINUX_ARCHIVES` come from the `.sha256` files of download.valkey.io.
5. **Next releases**: add the notes of the version to `CHANGELOG.md`, bump `version` in
   `[workspace.package]` (and the `version` of the `sptesting_macros` dependency in
   `[workspace.dependencies]`), merge into `main`, then push a tag `vX.Y.Z` matching that
   version. `.github/workflows/release.yml` checks that the tag
   matches the crate versions, gets a short-lived token from crates.io (Trusted Publishing) and
   publishes `sptesting_macros` then `sptesting`.
