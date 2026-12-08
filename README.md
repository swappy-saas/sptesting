# sptesting

Rust tests against a **real Postgres database**, an **in-memory S3 store** and a **real Redis
server**, on data **scenarios** written in [Jsonnet](https://jsonnet.org/).

> **Status: work in progress.** The API may change at any time and the crates are not
> published on crates.io yet.

## Why

Tests that talk to Postgres usually pay twice: once to write the fixtures (long `INSERT`
scripts that break whenever the schema changes), and once at run time (every test rebuilds its
data). sptesting addresses both:

- **Scenarios are data, not SQL.** A scenario is a Jsonnet object whose `pg` namespace
  holds tables and rows. Rows are named, reference each other with `'@pg.<table>.<key>'`, can
  be nested under their parent, and only
  need the columns the test cares about: required columns get generated values. Scenarios
  inherit from each other through their folder layout.
- **Scenarios are cached as Postgres templates.** Each scenario is built once into a template
  database (from the template of its parent), and every test gets a copy with
  `CREATE DATABASE … TEMPLATE`, which takes milliseconds. Templates are named after the hash of
  their content: only the scenarios that changed (and their descendants) are rebuilt.
- **Tests run on the real thing.** Real schema, real constraints, real triggers: no mocks.
- **Nothing to install.** Without `DATABASE_URL`, sptesting runs its own Postgres server under
  `target/`; Redis is a Valkey server it downloads and starts; S3 is an in-memory store.

## Requirements

- A Postgres server: either the one of `DATABASE_URL`, with a **superuser** connection, or,
  when `DATABASE_URL` is not set, the [embedded server](#embedded-postgres) that sptesting runs
  itself. sptesting creates its own databases next to the one the URL names (all prefixed with
  `sptesting_`) and a `NOLOGIN` read-only role, `sptesting_reader`.
- A schema file (for instance the output of `pg_dump --schema-only`).
- Tests use [sqlx](https://github.com/launchbadge/sqlx) (`PgPool`) and run on
  [tokio](https://tokio.rs/).
- For scenarios with Redis data: Linux (x86_64, aarch64) or macOS (arm64, x86_64), where
  sptesting downloads Valkey, or any Unix with a `valkey-server` binary named by
  `SPTESTING_VALKEY_BIN` (see [Redis](#redis-namespace)).

## Installation

```toml
[dev-dependencies]
sptesting = "0.5"
sqlx = { version = "0.9", features = ["postgres", "runtime-tokio"] }
```

`sptesting` 0.2.x to 0.5.x require sqlx 0.9 (`ctx.db()` returns a sqlx 0.9 `PgPool`);
sptesting 0.1.x requires sqlx 0.8. Version 0.3 changes the scenario format: tables move under
a `pg` namespace (see [Scenario format](#scenario-format)). Version 0.5 adds the `s3` and
`redis` namespaces and the embedded Postgres server; see [CHANGELOG.md](CHANGELOG.md).

## Quick start

1. A `sptesting.toml` at the root of your crate (or of any parent directory, typically the
   workspace root). Paths are relative to this file:

   ```toml
   schema = "tests/schema.sql"
   scenarios = "tests/scenarios"
   # relations = "tests/relations.jsonnet"  # optional, see below
   # retention = "24h"                      # optional, unused databases are dropped after it (s, m, h, d)
   # min_age = "1h"                         # optional, the size cap never drops a database used more recently
   # max_cache_size = "4GB"                 # optional, cap on the size of all sptesting databases
   # build_concurrency = 8                  # optional, templates built at once, at least 1
   # servers_dir = "~/.cache/sptesting"     # optional, where the embedded Postgres and Valkey live (default: target/sptesting)
   ```

2. A schema, `tests/schema.sql`:

   ```sql
   CREATE TABLE public.authors (
       id serial PRIMARY KEY,
       name text NOT NULL
   );

   CREATE TABLE public.books (
       id serial PRIMARY KEY,
       author_id integer NOT NULL REFERENCES public.authors(id),
       title text NOT NULL,
       published_on date
   );
   ```

3. A scenario, `tests/scenarios/shelf.jsonnet`:

   ```jsonnet
   {
     pg: {
       authors: {
         ursula: { name: 'Ursula' },
       },
       books: {
         earthsea: { author_id: '@pg.authors.ursula', title: 'A Wizard of Earthsea' },
       },
     },
   }
   ```

4. A test:

   ```rust
   use sptesting::{ScenarioContext, scenario};

   #[scenario("shelf")]
   async fn books_have_an_author(ctx: ScenarioContext) -> Result<(), sqlx::Error> {
       let author: i32 = sqlx::query_scalar("SELECT author_id FROM books WHERE id = $1")
           .bind(ctx.id::<i32>("@pg.books.earthsea"))
           .fetch_one(ctx.db())
           .await?;
       assert_eq!(author, ctx.id::<i32>("@pg.authors.ursula"));
       Ok(())
   }
   ```

5. Run the tests, on the embedded Postgres server:

   ```sh
   cargo test
   ```

   or on a Postgres server of your own:

   ```sh
   DATABASE_URL=postgres://user:password@localhost:5432/postgres cargo test
   ```

## The `#[scenario]` attribute

```rust
#[scenario("library/arrival")]                       // read-only, real date
#[scenario("library/arrival", today = "2026-03-01")] // frozen date
#[scenario("library", mut)]                          // writable copy
#[scenario("library", flavor = "multi_thread")]      // multi-thread tokio runtime
#[scenario("library", flavor = "multi_thread", worker_threads = 2)]
```

The attribute turns an `async fn(ctx: ScenarioContext)` into a `#[tokio::test]`. Other
attributes (`#[should_panic]`, `#[ignore]`…) are kept.

By default the test runs on tokio's `current_thread` runtime. Code under test that needs the
multi-thread runtime (for instance a call to `tokio::task::block_in_place`) takes
`flavor = "multi_thread"`; `worker_threads = N` (a positive integer) sets the number of worker
threads and is only valid with `flavor = "multi_thread"`. Both are forwarded to
`#[tokio::test]`. The macro fails to compile on an unknown argument, an argument given twice,
a `flavor` other than `"current_thread"` / `"multi_thread"`, a `worker_threads` that is not a
positive integer, or a `worker_threads` without `flavor = "multi_thread"`.

The test returns either `()` or `Result<(), E>` where `E: Debug`. An `Err` fails the test with
the `Debug` rendering of the error, so the body can use `?`.

`ScenarioContext` gives access to:

| Method | Returns |
| --- | --- |
| `ctx.db()` | the `sqlx::PgPool` connected to the test database |
| `ctx.id::<T>("@pg.<table>.<key>")` | the id of a scenario row, as `i16`, `i32`, `i64`, `Uuid` or `String`; panics on an unknown reference |
| `ctx.id::<String>("@s3.<bucket>.<object>")` | the key of an S3 object of the scenario |
| `ctx.id::<String>("@redis.<database>.<entry>")` | the key of a Redis entry of the scenario |
| `ctx.try_id::<T>(…)` | same as `ctx.id`, as a `Result` |
| `ctx.s3()` | the in-memory [S3 store](#s3-namespace) of the test (`S3Store`) |
| `ctx.redis_url("<database>")` | `redis://127.0.0.1:<port>/<db>`, the [Redis database](#redis-namespace) of the test; panics if the scenario has no such database |
| `ctx.try_redis_url("<database>")` | same as `ctx.redis_url`, as a `Result` |
| `ctx.today()` | the date given by `today = "…"`, otherwise the real date (UTC) |
| `ctx.now()` | noon UTC on `today` when it is given, otherwise the real time |
| `ctx.database()` | the name of the test database |
| `ctx.access()` | `Access::ReadOnly` or `Access::Mutable` |

sptesting does not impose a clock abstraction: build your own from `ctx.today()` /
`ctx.now()` and inject it into the code under test.

### Loading row ids with `ScenarioRefs`

A test that needs several ids can declare them once in a struct. `#[derive(ScenarioRefs)]`
resolves each `#[scenario_ref("@pg.<table>.<key>")]` field like `ctx.id` does (the field has the type of
the id column: `i16`, `i32`, `i64`, `Uuid` or `String`; a `String` for the key of
`@s3.<bucket>.<object>` or `@redis.<database>.<entry>`), and `#[scenario]` passes the struct as
an optional second argument of the test:

```rust
use sptesting::{ScenarioContext, ScenarioRefs, scenario};

#[derive(ScenarioRefs)]
struct Ids {
    #[scenario_ref("@pg.authors.ursula")]
    ursula: i32,
    #[scenario_ref("@pg.books.earthsea")]
    earthsea: i32,
}

#[scenario("shelf", mut)]
async fn renames_a_book(ctx: ScenarioContext, ids: Ids) { /* ids.ursula, ids.earthsea */ }
```

The ids are loaded once the database is ready. An unknown reference, or an id that does not
convert to the type of the field, fails the test with a message naming the struct, the field and
the reference. `ScenarioRefs::load(&ctx)` returns the same error as a `Result`, and
`ctx.try_id::<T>("@pg.<table>.<key>")` is the fallible `ctx.id`. The macros fail to compile on a
`#[scenario]` test with more than two arguments or a second argument that is not a plain
identifier, and on a derive whose field lacks `#[scenario_ref("…")]`.

## Scenario format

A scenario file must evaluate to an object whose only keys are the namespaces `pg`, `s3`
and `redis`. Any other key at the root is an error that names the key and the scenario file:

```text
scenario tests/scenarios/shelf.jsonnet has the top-level key `authors`: the root of a scenario only holds the namespaces `pg`, `s3` and `redis`; put the tables under `pg: { … }`
```

- `pg`: tables and rows, loaded into Postgres and cached as templates;
- `s3`: buckets and objects of the [in-memory S3 store](#s3-namespace) of each test;
- `redis`: databases and entries of the [Redis databases](#redis-namespace) of each test.

Every namespace is optional. Only `pg` is part of the templates and of their hash: changing the
`s3` or `redis` data of a scenario rebuilds nothing.

### `pg` namespace

The `pg` namespace is an object whose keys are tables of the `public` schema. Each
table is an object of **named rows**: the key of a row (`ursula`) is its name in the scenario,
never stored in the database. The rest of this section describes the content of `pg`.

### References

`'@pg.<table>.<key>'` stands for the primary key of a row of the scenario. References work in
foreign key columns, but also in text columns and in arrays:

```jsonnet
{
  pg: {
    audit_events: {
      created: { target: '@pg.members.alice', member_ids: ['@pg.members.alice', '@pg.members.claire'] },
    },
  },
}
```

A reference starts with the namespace of the row it designates. Writing the table without its
namespace (`'@members.alice'`) is an error that suggests the right form:

```text
unknown reference "@members.alice": references are namespaced, did you mean "@pg.members.alice"?
```

The same rules apply wherever a reference is written: scenario values, relation aliases,
`#[scenario_ref("…")]`, `ctx.id` and `ctx.try_id`. In tests, `'@s3.<bucket>.<object>'` and
`'@redis.<database>.<entry>'` give the key of an S3 object or of a Redis entry. A `pg` value
cannot reference them (the rows would depend on data outside the template): write the key
itself, for instance `$.s3.covers.earthsea.key` in the same object.

A reference in a foreign key column is checked against the referenced table. Unknown tables,
columns and rows are reported with a "did you mean …?" suggestion.

### Deterministic ids

Ids of rows are derived from their table and key (integers from a hash, UUID v5 for `uuid`
primary keys), so they do not move when rows are added elsewhere. Sequences are realigned after
loading: rows inserted by the test itself do not collide. An id written explicitly is kept.

### Nested rows

Rows of a table that has a foreign key to the parent table can be nested in the parent row,
either as a list (anonymous rows) or as an object (named rows, which can be referenced):

```jsonnet
{
  pg: {
    members: {
      alice: {
        first_name: 'Alice',
        subscriptions: [{ start_date: '2026-01-01' }],          // anonymous rows
        'loans.lender_id': { first_loan: { day: '2026-03-02' } }, // named rows, explicit column
      },
    },
  },
}
```

The link column is filled from the parent. When the child table has several foreign keys to
the parent table, name the column as `'table.column'`, as for `loans` above.

### Defaults and generated values

Columns left out keep their `DEFAULT` (or `NULL`). A `NOT NULL` column without a default gets a
generated value of its type. A required foreign key left unset points to a minimal parent row,
`@pg.<table>._auto`, created on the fly. Generated columns (`GENERATED ALWAYS AS … STORED`) cannot be
written.

### Relation aliases

A `relations` file declares shortcuts through link tables. With

```jsonnet
{
  'members.roles': { via: ['library_cards', 'library_card_roles'], target: 'roles' },
}
```

a row of `members` can write `roles: ['@pg.roles.borrower']`, and sptesting creates the rows of
`library_cards` and `library_card_roles` that connect them.

### Inheritance by folder

The scenario id is its path relative to the `scenarios` folder, without the extension.
`scenarios/library/arrival.jsonnet` (id `library/arrival`) is a child of
`scenarios/library.jsonnet`, and must have that parent file. A child usually starts from its
parent and extends it with Jsonnet:

```jsonnet
(import '../library.jsonnet') + {
  pg+: {
    members+: {
      bruno: { first_name: 'Bruno' },
      alice+: { email: 'alice@elsewhere.test' },  // update a row of the parent
    },
    audit_events: {},                              // delete all rows of a table
  },
}
```

The template of a child is built from the template of its parent by applying the difference
(inserts, updates, deletes). Shared helpers can live in `.libsonnet` files: changing one
rebuilds exactly the scenarios whose rows change.

### Loading order, cycles and triggers

Tables are written in foreign key order, with their triggers. For a table in a foreign key
cycle (self-references included), the columns that close the cycle are written as `NULL` first,
then set by an `UPDATE`. When one of those columns is `NOT NULL`, the table is written with
`session_replication_role = replica` and its foreign keys are checked afterwards: a scenario
that violates them is rejected.

### `s3` namespace

The `s3` namespace is an object of **buckets**; a bucket is an object of **named objects**. An
object has a `key`, a body (`body`, text, or `body_base64`, binary) and an optional
`content_type`:

```jsonnet
{
  s3: {
    covers: {
      earthsea: { key: 'covers/earthsea.txt', body: 'A Wizard of Earthsea', content_type: 'text/plain' },
      logo: { key: 'logo.png', body_base64: 'iVBORw0KGgo=' },
    },
  },
}
```

Every test gets its own `S3Store` (`ctx.s3()`), filled from the scenario: what a test writes is
invisible to the other tests, read-only tests included. The store can be read and written:

| Method | Does |
| --- | --- |
| `get(bucket, key)` | the `S3Object` (`body`, `content_type`) stored under `key`, if any |
| `put(bucket, key, body, content_type)` | stores an object (the bucket is created if needed) |
| `delete(bucket, key)` | removes an object; `true` if there was one |
| `list(bucket, prefix)` | the keys that start with `prefix`, in lexicographic order |

sptesting does not depend on an S3 SDK: the application wraps its S3 calls in a trait of its
own and implements it on a clone of the store for its tests (clones share the same content),
then the test asserts on what the code wrote:

```rust
#[scenario("shelf")]
async fn exports_the_catalog(ctx: ScenarioContext) {
    let storage = InMemoryStorage(ctx.s3().clone()); // implements the application's trait
    export_catalog(ctx.db(), &storage).await;
    assert_eq!(ctx.s3().list("exports", "catalog/"), ["catalog/books.csv"]);
}
```

Two objects of a bucket cannot have the same key. Bucket names may contain dots: a reference
`@s3.<bucket>.<object>` is matched against the buckets of the scenario.

### `redis` namespace

The `redis` namespace is an object of **databases**; a database is an object of **named
entries**. An entry has a `key`, exactly one of `value` (a string), `hash` (an object),
`list` or `set` (lists), and an optional `ttl` in seconds. Values are strings or numbers:

```jsonnet
{
  redis: {
    cache: {
      greeting: { key: 'greeting', value: 'hello', ttl: 3600 },
      alice: { key: 'member:alice', hash: { name: 'Alice', visits: 3 } },
      queue: { key: 'jobs', list: ['first', 'second'] },
      tags: { key: 'tags', set: ['fiction', 'poetry'] },
    },
    sessions: {},   // an empty database
  },
}
```

A test whose scenario has a `redis` namespace runs against a **real Valkey server** (Redis
compatible): one server per test process, on a free port of `127.0.0.1`, with its files under
`<servers dir>/valkey/` (`target/sptesting/valkey/` by default, see
[Embedded Postgres](#embedded-postgres)). Each database of the scenario is a logical database of that server,
dedicated to the test: filled before the test, emptied (`FLUSHDB`) after it, even when it fails.
Tests running at the same time never share a database. `ctx.redis_url("cache")` returns its URL
(`redis://127.0.0.1:<port>/<db>`), for the Redis client of the application.

The server binary is the first of:

1. the `valkey-server` (or `redis-server`) that `SPTESTING_VALKEY_BIN` names;
2. Valkey 9.2.1, downloaded once into `<servers dir>/valkey/` and checked against its
   SHA-256: on Linux (x86_64, aarch64), the official builds of
   [download.valkey.io](https://valkey.io/download/); on macOS (arm64, x86_64), builds attached to
   the `binaries-valkey-9.2.1` release of this repository by the `Valkey binaries` workflow.

The server stops shortly after the test process exits.

### Helpers: `sptesting.libsonnet`

`import 'sptesting.libsonnet'` (resolved by sptesting, there is no file to copy) gives helpers
that build each namespace without repeating its structure. Each helper returns a fragment;
fragments are combined with `+`, and a fragment is merged into a row, object or entry of the
same name that already exists (for instance in the parent scenario):

```jsonnet
local m = import 'sptesting.libsonnet';

(import '../library.jsonnet')
+ m.pg('members', 'dora', { library_id: '@pg.libraries.central', first_name: 'Dora' })
+ m.pg('members', 'alice', { email: 'alice@elsewhere.test' })   // updates a row of the parent
+ m.s3('covers', 'earthsea', 'covers/earthsea.txt', body='A Wizard of Earthsea', content_type='text/plain')
+ m.s3('covers', 'logo', 'logo.png', body_base64='iVBORw0KGgo=')
+ m.redis('cache', 'greeting', 'greeting', value='hello', ttl=3600)
+ m.redis('cache', 'alice', 'member:alice', hash={ name: 'Alice' })
```

| Helper | Builds |
| --- | --- |
| `m.pg(table, row, fields={})` | `{ pg+: { [table]+: { [row]+: fields } } }` |
| `m.s3(bucket, object, key, body=null, body_base64=null, content_type=null)` | an object of the `s3` namespace |
| `m.redis(database, entry, key, value=null, hash=null, list=null, set=null, ttl=null)` | an entry of the `redis` namespace |

## Embedded Postgres

When `DATABASE_URL` is not set, sptesting uses its own Postgres server (PostgreSQL 18.7, from
the [`postgresql_embedded`](https://crates.io/crates/postgresql_embedded) crate):

- its binaries are downloaded once and its data lives under `postgres/` in the **servers
  directory**, `target/sptesting/` by default (see below);
- it runs without durability (`fsync`, `synchronous_commit` and `full_page_writes` off):
  test data never needs to survive a crash;
- there is one server per machine and servers directory: the first test process installs and
  starts it under a file lock, the next ones (other test binaries, later `cargo test` runs,
  other projects or git worktrees that use the same directory) reuse it, even if another
  checkout started it. It keeps running after the tests, like a server in a container; stop it
  with `<servers dir>/postgres/install/18.7.0/bin/pg_ctl stop -D <servers dir>/postgres/data`
  (the next test run starts it again). With the default directory, `cargo clean` removes it
  with the rest of `target/`.

### Servers directory

By default the servers and binaries that sptesting launches (embedded Postgres, the Valkey
download and the per-process Valkey directories) live under `target/sptesting/`, so each
checkout of a project has its own Postgres server and its own set of templates, several GB each.
To share them between checkouts and git worktrees, name another directory, in `sptesting.toml`:

```toml
servers_dir = "~/.cache/sptesting"
```

or with the `SPTESTING_SERVERS_DIR` environment variable, which takes precedence over the key
(for instance in a shell profile or in the CI configuration):

```sh
SPTESTING_SERVERS_DIR=/var/cache/sptesting cargo test
```

The path is absolute, starts with `~/` (the user's home directory), or is relative: to the
directory of `sptesting.toml` for the key, to the current directory for the variable. All the
projects that name the same directory use the same Postgres server (the file lock guarantees
that only one is started, whichever checkout runs first), and since templates are named after
the hash of their content, the ones built from a checkout are reused by the others. Valkey is
still started once per test process, its files under `valkey/run/<pid>`.

`sptesting::database_url()` returns the URL the tests use (`DATABASE_URL` or the embedded
server), and `sptesting::embedded_postgres_url()` the URL of the embedded server.

## Read-only vs `mut`

By default a test is **read-only**: all the read-only tests of a scenario share a single copy,
and connect through the `sptesting_reader` role, which can only `SELECT`. A test that writes
fails, with a hint to add `mut`.

With `mut`, the test gets its own copy, created from the template in milliseconds and dropped
at the end of the test, even when it panics or returns an error.

## Template tree and shared cache

Every scenario is a node of a tree whose root is the schema alone. A node's hash covers the
schema, the relations, the evaluated `pg` namespace and its ancestors, but not the name of the
scenario: renaming or moving a scenario without changing what it evaluates to rebuilds nothing,
and two scenarios with the same content under the same parent share one template and one read
copy. Databases are named after the hash:

- `sptesting_t_<hash>`: template of a node;
- `sptesting_r_<hash>`: shared read-only copy of a scenario;
- `sptesting_m_<…>`: copy of a `mut` test;
- `sptesting_meta`: metadata (introspected schema, last use of each database).

Because names only depend on content, several checkouts of the same repository (git
worktrees, CI jobs on a shared server…) reuse each other's templates. Builds happen under an
advisory lock per hash, so concurrent test processes never build the same template twice.

Every `#[scenario]` registers its scenario when the test binary starts. The first test of a
process builds the templates of all the registered scenarios and of their ancestors at once, not
one test after the other: each template starts as soon as its parent is built, with at most
`build_concurrency` builds in flight (default: the number of CPUs, at most 8). A registered
scenario that cannot be built or does not exist only fails the tests that use it. Running a
single test therefore also builds the templates of the other scenarios of its binary, the first
time.

## Cleanup and retention

Every use of a scenario records the last use of its template, of the templates of its
ancestors and of its read copy. On the first test of a process, sptesting drops:

- templates and read copies unused for more than `retention` (default `"24h"`; units `s`, `m`,
  `h`, `d`);
- interrupted builds and abandoned `mut` copies;
- then, while all the sptesting databases of the server take more than `max_cache_size` (default
  `"4GB"`; units `B`, `KB`, `MB`, `GB`, `TB`, powers of 1024), the least recently used templates
  and read copies, oldest first. A database with an open connection, or used less than `min_age`
  ago (default `"1h"`), is never dropped, so a template another process has just built is safe.

The cleanup runs after the templates of the registered scenarios are built, so what has just
been built is spared. `retention_days = N` is deprecated: it still works (as `retention = "Nd"`)
and logs a warning; setting both is an error. Every template is switched back from
`IS_TEMPLATE` before it is dropped.

Only databases whose name follows this naming scheme are managed: any other database on the
server, even one starting with `sptesting_`, is never touched. A database is never dropped just
because the current project no longer uses it: another checkout may still need it.

## Limitations

- Only the `public` schema is introspected and loadable.
- Read-only tests switch role with `SET ROLE`: a test that runs `RESET ROLE` gets the
  privileges of the `DATABASE_URL` user back.
- `DATABASE_URL` must be a superuser (databases, role, `session_replication_role`).
- Redis scenarios need a Unix system (the Valkey server is supervised by `sh`); prebuilt
  binaries are downloaded for Linux and macOS only.

## Development

The workspace has two crates: `crates/sptesting` (the library) and
`crates/sptesting_macros` (the `#[scenario]` attribute).

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace   # embedded Postgres, or DATABASE_URL=… for a server of your own
```

Clippy denies `unwrap` and `expect` everywhere, tests included. See [AGENTS.md](AGENTS.md) for
the contribution conventions.

Releases are published to crates.io from tags `vX.Y.Z`; see the Releasing section of
[AGENTS.md](AGENTS.md).

## License

MIT, see [LICENSE](LICENSE).
