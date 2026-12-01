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
  members, books, loans…).

## Before pushing

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
DATABASE_URL=postgres://user:password@localhost:5432/postgres cargo test --workspace
```

- Tests need a Postgres server reachable through `DATABASE_URL` with a **superuser**
  connection (sptesting creates and drops its own `scn_*` databases and a read-only role).
- Clippy and the tests must pass without warnings or failures.

## Compatibility rules

- When the public API or the behavior visible to users changes (configuration, scenario
  format, `#[scenario]` arguments, `ScenarioContext`), update `README.md` in the same change.
- Templates are shared between checkouts and named after the hash of their content. When the
  content **built** into a template changes for the same schema and scenarios (loading,
  introspection, generated values, id derivation…), bump `FORMAT_VERSION` in
  `crates/sptesting/src/graph.rs` so that stale templates are not reused.

## Commits

- [Conventional commits](https://www.conventionalcommits.org/): `feat:`, `fix:`, `test:`,
  `docs:`, `refactor:`, `build:`, `chore:`…, with an optional scope (`feat(macros): …`).
- Each commit compiles and passes clippy.
