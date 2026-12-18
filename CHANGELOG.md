# Changelog

## Unreleased

### Added

- **`Project::close_scenario(ctx)`**: closes a context opened with `Project::open_scenario`
  with the cleanup `Project::run` does at the end of a test (drops a `mut` copy, empties and
  returns the Redis databases). `run` uses it.
- **`ffi` cargo feature** (off by default): `sptesting::ffi`, a native bridge that lets tests in
  another language (Dart through `dart:ffi`, Node…) call an in-memory Rust HTTP application on a
  scenario. The application implements `ffi::FfiApp` (`build`, `handle`, `login`) and
  `sptesting::export_ffi!` generates the `extern "C"` functions of a `cdylib`
  (`sptesting_open`, `sptesting_login`, `sptesting_request`, `sptesting_outbox`,
  `sptesting_close`, `sptesting_free`), synchronous, JSON in and out, safe to call from several
  threads. See "Native bridge for other languages" in the README.

## 0.6.5

### Changed

- **Templates are built on demand.** Opening a scenario builds its own template and those of its
  ancestors that do not exist, instead of the templates of every scenario named by a
  `#[scenario]` of the test binary: running one test of a large binary no longer builds the
  templates of the other tests. Tests that need different templates build them at the same time
  (at most `build_concurrency` in flight), a template needed by several tests is built once, and
  a template that fails to build fails only the tests that depend on it. The hashes and names of
  the databases, and the content of the templates, are unchanged.
- The rename that publishes a template or a read copy waits for the session that loaded it to be
  gone, instead of paying the 100 ms check interval of the server.

- A process runs at most 4 `CREATE DATABASE` at a time (templates, read copies and `mut` copies):
  the copy is limited by the file system, and its throughput falls when many run together.
- Cleanup by retention spares the templates and read copies of the current graph of the
  project; only the size cap applies to them.
- `sptesting` requires exactly the same version of `sptesting_macros` (`=X.Y.Z`).

### Fixed

- `Project::prepare` rebuilds a template that was dropped since the previous call of the
  process, instead of answering without building it.
- The Jsonnet of a scenario is evaluated once per process even when several tests need it at the
  same time.

### Removed

- The registration of scenarios when a test binary starts (`inventory` dependency, hidden
  `__private` items): `#[scenario]` expands to the test alone.

## 0.6.4

### Added

- **`icu_locale`** key of `sptesting.toml` (e.g. `icu_locale = "en-US"`): the root database of a
  schema is created with `TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER icu ICU_LOCALE
  '<value>'` (`LC_COLLATE` and `LC_CTYPE` pinned to `C`), instead of inheriting the locale of the
  cluster, which depends on the machine that ran `initdb`. Case mapping (`lower('É')`), `ILIKE`,
  regular expressions and ordering then behave like a UTF-8 / en-US database on any machine,
  and the child templates, read-only copies and `mut` copies inherit it. The value is part of the
  hash of the root template, hence of every template: a cache built without the key (or with
  another locale) is never reused. Without the key nothing changes, templates included.
- `Config::icu_locale`, and the errors `ScenarioError::IcuUnavailable` (server older than
  PostgreSQL 16 or built without ICU, e.g. an external server behind `DATABASE_URL`) and
  `ScenarioError::IcuLocaleRejected` (the server does not accept the locale). A value that is not
  shaped like an ICU locale identifier is refused when `sptesting.toml` is read
  (`ScenarioError::InvalidSetting`).

## 0.6.3

### Added

- **`SPTESTING_ROOT`** environment variable, read when the test runs: when set and not empty, it
  replaces the directory from which `sptesting.toml` is searched for (absolute, or relative to
  the current directory; the search goes up through the parents as before). Without it nothing
  changes: the search starts from the crate directory fixed at compile time. This allows a test
  binary compiled in one checkout and reused from another by a build system with a shared cache
  (Buck2) to find its configuration. The paths of `sptesting.toml` stay relative to the file
  found.
- `ScenarioError::ConfigRootNotFound`: no `sptesting.toml` from the directory named by
  `SPTESTING_ROOT`; its message names the variable.

## 0.6.2

### Added

- **`SlackOutbox::update(channel, ts, text, blocks)`**, the equivalent of Slack's `chat.update`:
  replaces the text (and, when `blocks` is given, the Block Kit blocks) of a message already
  posted, which keeps its timestamp and its thread. It fails with
  `SlackFailure::new("message_not_found")` when the channel holds no message `ts`, and the
  failures set by `fail_channel` and `fail_next` apply to it like to `post`.
- `SlackOutbox::updates()`: the journal of the modifications accepted, as `SlackUpdateRecord {
  channel, ts, previous_text, text }`.

### Changed

- `SlackOutbox::posted()` and `posted_in()` return the current state of the messages: the text
  of a modified message is the new one.
- `SlackOutbox::rejected()` also lists the modifications refused (as a `SlackMessage` with the
  new text and blocks), and `clear()` also forgets the journal of the modifications.

## 0.6.1

### Changed

- **The default servers directory is shared by the whole machine.** Without `servers_dir` in
  `sptesting.toml` nor `SPTESTING_SERVERS_DIR`, the embedded Postgres server, its templates and
  Valkey now live in `$XDG_CACHE_HOME/sptesting` when `XDG_CACHE_HOME` is set and not empty,
  otherwise in `~/.cache/sptesting` (on macOS too), instead of `target/sptesting`: every project
  and git worktree of the machine reuses one server and one set of templates. Without a usable
  `XDG_CACHE_HOME` or `HOME`, the old default `target/sptesting` is kept. To get the previous
  behavior back, set `servers_dir = "target/sptesting"` in `sptesting.toml` (relative to that
  file, so to the target directory of a project whose `sptesting.toml` is at the root of the
  workspace) or `SPTESTING_SERVERS_DIR=target/sptesting`. A server already started in
  `target/sptesting` keeps running until stopped; `cargo clean` no longer removes the default
  directory.

## 0.6.0

### Added

- **Service mocks**, in memory, without any server or port, empty at the start of every test,
  that record every call and simulate failures: `ctx.push()` (`PushOutbox`, Firebase Cloud
  Messaging: `send`, `fail_token`, `fail_next`, `sent`, `sent_to`, `rejected`, `clear`; failures
  named after the FCM error codes, `PushFailure`), `ctx.mail()` (`Mailbox`, SMTP: `send` of a
  `Mail` with recipients, bodies, attachments and headers, `fail_recipient`, `fail_next`,
  `sent`, `sent_to`, `rejected`, `clear`; `MailFailure` with an SMTP reply code) and
  `ctx.slack()` (`SlackOutbox`, `chat.postMessage`: `post` returning a deterministic `ts`,
  `fail_channel`, `fail_next`, `posted`, `posted_in`, `rejected`, `clear`; `SlackFailure` with
  a Slack API error code).
- **`sftp` namespace**: servers of named files (`path`, `body` or `body_base64`). Every test gets
  its own in-memory `SftpStore` filled from the scenario (`ctx.sftp()`): `read`, `write`,
  `list`, `remove`, `rename`, `mkdir`, `exists`, `fail_next`, the journal of the operations
  (`operations`, `SftpOperation`) and `peek` / `peek_paths`, which are not recorded.
- **`pennylane` namespace**: collections of named JSON resources, with a given or assigned
  integer `id`; a string `'@pennylane.<collection>.<entry>'` in a resource is replaced by the
  id of that resource. Every test gets its own in-memory `PennylaneStore` filled from the
  scenario (`ctx.pennylane()`): `get`, `list`, `list_where`, `create`, `update`, `delete`,
  `fail_next`, the journal of the calls (`calls`, `PennylaneCall`) and `peek` / `peek_all`,
  which are not recorded.
- **References** `@sftp.<server>.<file>` (the path of the file, as a `String`) and
  `@pennylane.<collection>.<entry>` (the id of the resource, as an integer or a `String`) for
  `ctx.id`, `ctx.try_id` and `#[scenario_ref]`.
- **Helpers** `m.sftp(server, file, path, body=…, body_base64=…)` and
  `m.pennylane(collection, entry, fields)`.
- Like `s3` and `redis`, the `sftp` and `pennylane` namespaces are not part of the hash of the
  templates: changing them rebuilds nothing.

### Changed

- `ReferenceError::NotARow` has a `hint` field: what to write instead of the reference.
- The messages of `ScenarioError::UnknownNamespace` and `ScenarioError::UnknownReference` name
  the new namespaces.
- New `StoreError` variants: `InvalidContainerName`, `MissingPath`, `InvalidPath`,
  `DuplicatePath`, `PathConflict`, `InvalidId`, `DuplicateId`, `UnresolvedReference`.

## 0.5.1

### Added

- **`servers_dir`** in `sptesting.toml`, and the **`SPTESTING_SERVERS_DIR`** environment
  variable (which takes precedence): the directory of the servers and binaries that sptesting
  launches (embedded Postgres, Valkey), by default `target/sptesting`. It accepts an absolute
  path, a path starting with `~/` or a path relative to the `sptesting.toml` (relative to the
  current directory for the variable). Projects and git worktrees that name the same directory
  share one embedded Postgres server, its binaries and the Valkey download, instead of one
  copy of each per `target/`; the templates of that server are shared as well, since they are
  named after the hash of their content.
- `Config::servers_dir` and `SERVERS_DIR_VARIABLE`.

### Changed

- `embedded_postgres_url()` keeps one server URL per servers directory instead of one per
  process; without a project loaded, it reads the `servers_dir` of the `sptesting.toml` found
  from the current directory upwards.

## 0.5.0

### Added

- **`s3` namespace**: buckets of named objects (`key`, `body` or `body_base64`,
  `content_type`). Every test gets its own in-memory `S3Store` filled from the scenario
  (`ctx.s3()`), readable and writable (`get`, `put`, `delete`, `list` by prefix); clones share
  their content, so the code under test can write through a clone and the test can assert on
  it. No S3 SDK dependency: the application implements its own client trait on the store.
- **`redis` namespace**: databases of named entries (`key`, one of `value`, `hash`, `list`,
  `set`, optional `ttl`). Tests run against a real Valkey server, one per test process; each
  database of the scenario is a logical database dedicated to the test, filled before it and
  emptied after it (`ctx.redis_url("<database>")`). Valkey is downloaded into
  `target/sptesting/valkey` (official builds on Linux, builds of the new `Valkey binaries`
  workflow on macOS, checked against their SHA-256), or taken from `SPTESTING_VALKEY_BIN`.
- **References** `@s3.<bucket>.<object>` and `@redis.<database>.<entry>`: `ctx.id::<String>`,
  `ctx.try_id` and `#[scenario_ref]` fields of type `String` give the key of the object or
  entry.
- **Embedded Postgres**: without `DATABASE_URL`, the tests run on a PostgreSQL 18.7 server
  (`postgresql_embedded`) whose files are under `target/sptesting/postgres`, without
  durability (`fsync`, `synchronous_commit`, `full_page_writes` off), started once and shared
  by the test processes of the target directory. `sptesting::database_url()` and
  `sptesting::embedded_postgres_url()` expose the URLs.
- **Helpers** `import 'sptesting.libsonnet'`: `m.pg(table, row, fields)`,
  `m.s3(bucket, object, key, …)` and `m.redis(database, entry, key, …)` build the namespaces.

### Changed

- The hash of a template only covers the `pg` namespace: changing the `s3` or `redis` data of a
  scenario rebuilds nothing.
- `DATABASE_URL` is optional; `ScenarioError::MissingDatabaseUrl` is removed.
- A `pg` value that references an S3 object or a Redis entry is rejected
  (`ReferenceError::NotARow`); `ScenarioError::UnsupportedNamespace` and
  `ReferenceError::UnsupportedNamespace` are removed. `ReferenceError` and the new
  `StoreError` are exported.
