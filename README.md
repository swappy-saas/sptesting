# sptesting

Rust tests against a **real Postgres database**, a **real Redis server** and **in-memory mocks**
of S3, SFTP, the Pennylane API, push notifications, email and Slack, on data **scenarios**
written in [Jsonnet](https://jsonnet.org/).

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
  `target/`; Redis is a Valkey server it downloads and starts; S3, SFTP, Pennylane, push
  notifications, email and Slack are [in-memory mocks](#service-mocks), without any server or
  port, that record what the code under test sent.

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
sptesting = "0.7"
sqlx = { version = "0.9", features = ["postgres", "runtime-tokio"] }
```

`sptesting` 0.2.x to 0.5.x require sqlx 0.9 (`ctx.db()` returns a sqlx 0.9 `PgPool`);
sptesting 0.1.x requires sqlx 0.8. Version 0.3 changes the scenario format: tables move under
a `pg` namespace (see [Scenario format](#scenario-format)). Version 0.5 adds the `s3` and
`redis` namespaces and the embedded Postgres server; version 0.6 adds the `sftp` and
`pennylane` namespaces and the push, mail and Slack mocks; version 0.7 adds
`Project::close_scenario` and the `ffi` feature; see [CHANGELOG.md](CHANGELOG.md).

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
   # servers_dir = "~/.cache/sptesting"     # optional, where the embedded Postgres and Valkey live (default: ~/.cache/sptesting)
   # icu_locale = "en-US"                   # optional, ICU locale of the test databases (default: the one of the cluster)
   ```

   The file is searched for from the directory of the test crate (fixed at compile time), then
   in its parents. To start from another directory, set `SPTESTING_ROOT` when the test runs
   (absolute, or relative to the current directory; the search still goes up through the
   parents, and an empty value is ignored):

   ```sh
   SPTESTING_ROOT=/path/to/workspace cargo test
   ```

   This is for build systems with a shared cache (Buck2, for instance) that run a test binary
   compiled in another checkout, whose directory may no longer exist. The paths of
   `sptesting.toml` (schema, scenarios, ...) stay relative to the file that was found. If no
   `sptesting.toml` is found from `SPTESTING_ROOT`, the error names the variable.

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
| `ctx.id::<String>("@sftp.<server>.<file>")` | the path of an SFTP file of the scenario |
| `ctx.id::<i64>("@pennylane.<collection>.<entry>")` | the id of a Pennylane resource of the scenario (`i16`, `i32`, `i64` or `String`) |
| `ctx.try_id::<T>(…)` | same as `ctx.id`, as a `Result` |
| `ctx.s3()` | the in-memory [S3 store](#s3-namespace) of the test (`S3Store`) |
| `ctx.sftp()` | the in-memory [SFTP servers](#sftp-namespace) of the test (`SftpStore`) |
| `ctx.pennylane()` | the in-memory [Pennylane API](#pennylane-namespace) of the test (`PennylaneStore`) |
| `ctx.push()` | the [push notification outbox](#push-notifications) of the test (`PushOutbox`) |
| `ctx.mail()` | the [mailbox](#email) of the test (`Mailbox`) |
| `ctx.slack()` | the [Slack outbox](#slack) of the test (`SlackOutbox`) |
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
`@s3.<bucket>.<object>` or `@redis.<database>.<entry>` and for the path of
`@sftp.<server>.<file>`; an integer for the id of `@pennylane.<collection>.<entry>`), and `#[scenario]` passes the struct as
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

A scenario file must evaluate to an object whose only keys are the namespaces `pg`, `s3`,
`redis`, `sftp` and `pennylane`. Any other key at the root is an error that names the key and
the scenario file:

```text
scenario tests/scenarios/shelf.jsonnet has the top-level key `authors`: the root of a scenario only holds the namespaces `pg`, `s3`, `redis`, `sftp` and `pennylane`; put the tables under `pg: { … }`
```

- `pg`: tables and rows, loaded into Postgres and cached as templates;
- `s3`: buckets and objects of the [in-memory S3 store](#s3-namespace) of each test;
- `redis`: databases and entries of the [Redis databases](#redis-namespace) of each test;
- `sftp`: servers and files of the [in-memory SFTP servers](#sftp-namespace) of each test;
- `pennylane`: collections and resources of the [in-memory Pennylane API](#pennylane-namespace)
  of each test.

Every namespace is optional. Only `pg` is part of the templates and of their hash: changing the
`s3`, `redis`, `sftp` or `pennylane` data of a scenario rebuilds nothing.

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
`'@redis.<database>.<entry>'` give the key of an S3 object or of a Redis entry,
`'@sftp.<server>.<file>'` the path of an SFTP file and `'@pennylane.<collection>.<entry>'` the
id of a Pennylane resource. A `pg` value cannot reference them (the rows would depend on data
outside the template): write the key or the path itself, for instance
`$.s3.covers.earthsea.key` in the same object, or give the Pennylane resource an `id` and write
that id.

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
`<servers dir>/valkey/` (`~/.cache/sptesting/valkey/` by default, see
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

### `sftp` namespace

The `sftp` namespace is an object of **servers**; a server is an object of **named files**. A
file has an absolute `path` and a body (`body`, text, or `body_base64`, binary). Server names
are made of letters, digits and `_`:

```jsonnet
{
  sftp: {
    partner: {
      orders: { path: '/in/orders.csv', body: 'isbn;quantity\n9780000000001;2\n' },
      logo: { path: '/in/logo.png', body_base64: 'iVBORw0KGgo=' },
    },
    archive: {},   // a server without files
  },
}
```

Every test gets its own `SftpStore` (`ctx.sftp()`): one in-memory file system per server,
filled from the scenario, invisible to the other tests. A server named for the first time
starts empty. Its operations mirror those of an SFTP client:

| Method | Does |
| --- | --- |
| `read(server, path)` | the content of a file |
| `write(server, path, body)` | writes a file, replacing it if it exists; its missing parent directories are created |
| `list(server, directory)` | the names of the files and directories directly inside `directory`, in lexicographic order |
| `remove(server, path)` | removes a file (its directory stays) |
| `rename(server, from, to)` | moves a file or a directory; `to` must not exist (as with SFTP version 3) |
| `mkdir(server, path)` | creates a directory and its missing parents |
| `exists(server, path)` | `true` for a file or a directory |
| `fail_next(error)` | the next operation fails with `error`, e.g. `SftpError::Failure { message }` |
| `operations()` | every operation requested so far, in order, failed ones included (`SftpOperation`) |
| `peek(server, path)` / `peek_paths(server)` | a file's content / all the file paths, **without** being recorded |

Operations return a `Result<_, SftpError>`: `NoSuchFile`, `AlreadyExists`, `IsADirectory`,
`NotADirectory`, `InvalidPath` (a path is absolute, without empty, `.` or `..` segments; a
trailing `/` is ignored), or the `Failure` given to `fail_next`. Two files of a server cannot
have the same path, nor be one inside the other. `@sftp.<server>.<file>` gives the path of a
file.

The application wraps its SFTP calls in a trait of its own and implements it on a clone of the
store for its tests:

```rust
// Application code: the trait its SFTP client implements in production.
trait PartnerFiles {
    fn download(&self, path: &str) -> Result<Vec<u8>, String>;
    fn upload(&self, path: &str, body: &[u8]) -> Result<(), String>;
}

// Test code: the same trait on the in-memory server `partner`.
struct InMemoryPartner(SftpStore);

impl PartnerFiles for InMemoryPartner {
    fn download(&self, path: &str) -> Result<Vec<u8>, String> {
        self.0.read("partner", path).map_err(|error| error.to_string())
    }
    fn upload(&self, path: &str, body: &[u8]) -> Result<(), String> {
        self.0.write("partner", path, body).map_err(|error| error.to_string())
    }
}

#[scenario("shelf")]
async fn acknowledges_the_orders(ctx: ScenarioContext) {
    import_orders(&InMemoryPartner(ctx.sftp().clone())).await;
    assert_eq!(ctx.sftp().peek("partner", "/out/orders.csv.ack"), Some(b"ok".to_vec()));
}
```

### `pennylane` namespace

The `pennylane` namespace is an object of **collections** (`customers`, `invoices`,
`products`…: any name made of letters, digits and `_`); a collection is an object of **named
resources**, each a JSON object. A resource may fix its integer `id`; the others get, in the
order of their names, the smallest positive ids their collection does not use. A string
`'@pennylane.<collection>.<entry>'` anywhere in a resource is replaced by the id of that
resource when the scenario is loaded:

```jsonnet
{
  pennylane: {
    customers: {
      central: { id: 42, name: 'Central library' },
      branch: { name: 'Branch library' },          // id 1
    },
    invoices: {
      first: {
        customer_id: '@pennylane.customers.central', // 42
        amount: '12.50',
        lines: [{ label: 'Membership', quantity: 2 }],
      },
    },
  },
}
```

Every test gets its own `PennylaneStore` (`ctx.pennylane()`), filled from the scenario and
invisible to the other tests. Resources are `serde_json::Value` objects that always hold their
`id`; whole numbers are integers:

| Method | Does |
| --- | --- |
| `get(collection, id)` | the resource |
| `list(collection)` | the resources, by increasing id |
| `list_where(collection, field, value)` | the resources whose `field` equals `value`, by increasing id |
| `create(collection, body)` | creates a resource from the object `body` and returns its id, the next one of the collection (ids are never reused) |
| `update(collection, id, patch)` | sets the fields of the object `patch` (the others, and the `id`, are kept) and returns the resource |
| `delete(collection, id)` | deletes the resource |
| `fail_next(error)` | the next call fails with `error`, e.g. `PennylaneError::Api { status: 429, message }` |
| `calls()` | every call made so far, in order, failed ones included (`PennylaneCall`: method, collection, id, body) |
| `peek(collection, id)` / `peek_all(collection)` | a resource / all the resources of a collection, **without** being recorded |

Calls return a `Result<_, PennylaneError>`: `NotFound`, `NotAnObject` (a body or a patch that
is not an object), or the `Api` error given to `fail_next`. Two resources of a collection cannot
have the same id, and a reference to a resource that does not exist is an error.
`@pennylane.<collection>.<entry>` gives the id of a resource.

```rust
// Application code: the trait its Pennylane HTTP client implements in production.
trait Accounting {
    fn create_invoice(&self, customer_id: i64, amount: &str) -> Result<i64, String>;
}

// Test code: the same trait on the in-memory API.
impl Accounting for InMemoryAccounting {   // struct InMemoryAccounting(PennylaneStore)
    fn create_invoice(&self, customer_id: i64, amount: &str) -> Result<i64, String> {
        self.0
            .create("invoices", json!({ "customer_id": customer_id, "amount": amount }))
            .map_err(|error| error.to_string())
    }
}

#[scenario("shelf")]
async fn invoices_the_central_library(ctx: ScenarioContext) {
    let accounting = InMemoryAccounting(ctx.pennylane().clone());
    invoice_month(ctx.db(), &accounting).await;
    let central = ctx.id::<i64>("@pennylane.customers.central");
    assert_eq!(
        ctx.pennylane().calls(),
        [PennylaneCall::Create {
            collection: "invoices".to_owned(),
            body: json!({ "customer_id": central, "amount": "30.00" }),
        }]
    );
}
```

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
+ m.sftp('partner', 'orders', '/in/orders.csv', body='isbn;quantity')
+ m.pennylane('customers', 'central', { id: 42, name: 'Central library' })
```

| Helper | Builds |
| --- | --- |
| `m.pg(table, row, fields={})` | `{ pg+: { [table]+: { [row]+: fields } } }` |
| `m.s3(bucket, object, key, body=null, body_base64=null, content_type=null)` | an object of the `s3` namespace |
| `m.redis(database, entry, key, value=null, hash=null, list=null, set=null, ttl=null)` | an entry of the `redis` namespace |
| `m.sftp(server, file, path, body=null, body_base64=null)` | a file of the `sftp` namespace |
| `m.pennylane(collection, entry, fields={})` | `{ pennylane+: { [collection]+: { [entry]+: fields } } }` |

## Service mocks

Push notifications, emails and Slack messages are only sent by the code under test: their mocks
have no scenario namespace. Every test gets its own **empty** outbox of each kind, which
**records every call** and can **simulate failures**; there is no server, port or network. Like
the stores above, an outbox is `Clone` (clones share the same content, so the application holds
one behind its own client trait while the test asserts on another), thread-safe, and isolated
from the other tests, including the tests running at the same time. sptesting depends on no SDK
of these services: the code that really sends (HTTP, SMTP) stays in the application, behind its
trait.

Each outbox keeps what it accepted and what it refused apart, in order. A failure set with
`fail_next` applies to the next call only (successive calls queue failures); a failure set for a
token, an address or a channel applies to every later call that targets it. `clear()` forgets
what was recorded so far and keeps the failures still to come.

### Push notifications

`ctx.push()` is a `PushOutbox` for Firebase Cloud Messaging:

| Method | Does |
| --- | --- |
| `send(PushMessage { token, title, body, data })` | records the notification and returns its message id (`message-<n>`), or a `PushFailure` |
| `fail_token(token, failure)` | every later notification to `token` fails, e.g. with `PushFailure::Unregistered` (an expired token) |
| `fail_next(failure)` | the next notification fails, e.g. with `PushFailure::Unavailable` |
| `sent()` / `sent_to(token)` | the notifications accepted (`PushMessage`) |
| `rejected()` | the notifications refused, with their `PushFailure` |
| `clear()` | forgets the notifications recorded |

`PushFailure` follows the error codes of the FCM HTTP v1 API: `Unregistered`,
`InvalidArgument`, `SenderIdMismatch`, `QuotaExceeded`, `Unavailable`, `Internal`,
`ThirdPartyAuthError`. `data` is a `BTreeMap<String, String>`; `title` and `body` are optional
(data messages).

```rust
// Application code.
trait Notifier {
    /// `Ok(false)` when the device token is no longer valid.
    fn notify(&self, token: &str, title: &str) -> Result<bool, String>;
}

// Test code.
impl Notifier for InMemoryNotifier {   // struct InMemoryNotifier(PushOutbox)
    fn notify(&self, token: &str, title: &str) -> Result<bool, String> {
        let message = PushMessage { token: token.into(), title: Some(title.into()), ..Default::default() };
        match self.0.send(message) {
            Ok(_) => Ok(true),
            Err(PushFailure::Unregistered) => Ok(false),
            Err(other) => Err(other.to_string()),
        }
    }
}

#[scenario("shelf", mut)]
async fn forgets_expired_devices(ctx: ScenarioContext) {
    ctx.push().fail_token("expired-token", PushFailure::Unregistered);
    remind_borrowers(ctx.db(), &InMemoryNotifier(ctx.push().clone())).await;
    assert_eq!(ctx.push().sent_to("phone-token").len(), 1);
    // …and the application removed `expired-token` from its database.
}
```

### Email

`ctx.mail()` is a `Mailbox` for SMTP:

| Method | Does |
| --- | --- |
| `send(Mail { from, to, cc, bcc, reply_to, subject, text, html, attachments, headers })` | records the email, or returns a `MailFailure` |
| `fail_recipient(address, failure)` | every later email with `address` among its recipients (`to`, `cc` or `bcc`) fails |
| `fail_next(failure)` | the next email fails |
| `sent()` / `sent_to(address)` | the emails accepted (`Mail`), `sent_to` matching `to`, `cc` and `bcc` |
| `rejected()` | the emails refused, with their `MailFailure` |
| `clear()` | forgets the emails recorded |

A `MailFailure` carries an SMTP reply code and message: `MailFailure::new(550, "mailbox
unavailable")` (permanent), `MailFailure::new(421, "service not available")` (transient).
Attachments are `Attachment { filename, content_type, bytes }`; `headers` is a
`BTreeMap<String, String>`.

```rust
// Application code.
trait Mailer {
    fn deliver(&self, mail: OutgoingMail) -> Result<(), String>;
}

// Test code.
impl Mailer for InMemoryMailer {   // struct InMemoryMailer(Mailbox)
    fn deliver(&self, mail: OutgoingMail) -> Result<(), String> {
        let mail = Mail { from: mail.from, to: mail.to, subject: mail.subject, text: Some(mail.body), ..Default::default() };
        self.0.send(mail).map_err(|failure| failure.to_string())
    }
}

#[scenario("shelf")]
async fn sends_the_overdue_notice(ctx: ScenarioContext) {
    send_overdue_notices(ctx.db(), &InMemoryMailer(ctx.mail().clone())).await;
    let mails = ctx.mail().sent_to("alice@example.test");
    assert_eq!(mails[0].subject, "Your loan is overdue");
}
```

### Slack

`ctx.slack()` is a `SlackOutbox` for `chat.postMessage` and `chat.update`:

| Method | Does |
| --- | --- |
| `post(SlackMessage { channel, text, blocks, thread_ts })` | records the message and returns its timestamp, or a `SlackFailure` |
| `update(channel, ts, text, blocks)` | replaces the text (and the `blocks`, when given) of the message `ts` of `channel`, or fails with `SlackFailure::new("message_not_found")` |
| `fail_channel(channel, failure)` | every later message or modification to `channel` fails, e.g. with `SlackFailure::new("channel_not_found")` |
| `fail_next(failure)` | the next message or modification fails, e.g. with `SlackFailure::new("ratelimited")` |
| `posted()` / `posted_in(channel)` | the messages accepted, with their timestamp (`SlackPost { ts, message }`), in their current state: a modified message holds its new text |
| `updates()` | the journal of the modifications accepted (`SlackUpdateRecord { channel, ts, previous_text, text }`) |
| `rejected()` | the messages and the modifications refused, with their `SlackFailure` (a modification as a `SlackMessage` with the new text and blocks) |
| `clear()` | forgets the messages, modifications and refusals recorded (timestamps keep increasing) |

Timestamps are deterministic and increase with each accepted message (`1000000000.000001`,
`1000000000.000002`…), so a reply's `thread_ts` can be compared with the `ts` of its parent.
`blocks` is the Block Kit JSON (`serde_json::Value`); a `SlackFailure` carries the error code of
the Slack API. As with the Slack API, `update` without `blocks` keeps the blocks of the message
(pass `Some(json!([]))` to remove them).

```rust
// Application code.
trait Chat {
    fn say(&self, channel: &str, text: &str, thread: Option<&str>) -> Result<String, String>;
}

// Test code.
impl Chat for InMemoryChat {   // struct InMemoryChat(SlackOutbox)
    fn say(&self, channel: &str, text: &str, thread: Option<&str>) -> Result<String, String> {
        let message = SlackMessage {
            channel: channel.into(),
            text: text.into(),
            thread_ts: thread.map(str::to_owned),
            ..Default::default()
        };
        self.0.post(message).map_err(|failure| failure.error)
    }
}

#[scenario("shelf")]
async fn announces_late_loans_in_a_thread(ctx: ScenarioContext) {
    announce_late_loans(ctx.db(), &InMemoryChat(ctx.slack().clone())).await;
    let posts = ctx.slack().posted_in("#loans");
    assert_eq!(posts[1].message.thread_ts.as_deref(), Some(posts[0].ts.as_str()));
}
```

To test the code that edits a message it published (`chat.update`), implement the same way the
update method of the application's client:

```rust
// Application code.
trait Chat {
    fn edit(&self, channel: &str, ts: &str, text: &str) -> Result<(), String>;
}

// Test code.
impl Chat for InMemoryChat {
    fn edit(&self, channel: &str, ts: &str, text: &str) -> Result<(), String> {
        self.0.update(channel, ts, text, None).map_err(|failure| failure.error)
    }
}

#[scenario("shelf")]
async fn refreshes_the_late_loans_announcement(ctx: ScenarioContext) {
    refresh_announcement(ctx.db(), &InMemoryChat(ctx.slack().clone())).await;
    // `posted()` holds the current text; `updates()` holds the history.
    assert_eq!(ctx.slack().posted_in("#loans")[0].message.text, "1 late loan");
    let updates = ctx.slack().updates();
    assert_eq!(updates[0].previous_text, "2 late loans");
    assert_eq!(updates[0].text, "1 late loan");
}
```

## Native bridge for other languages

Tests written in another language (Dart through `dart:ffi`, Node, Python…) can drive an
in-memory Rust HTTP application on a scenario, through a native library. This is the `ffi`
cargo feature, off by default:

```toml
# Cargo.toml of a `cdylib` crate
[lib]
crate-type = ["cdylib"]

[dependencies]
sptesting = { version = "0.7", features = ["ffi"] }
```

The application implements `sptesting::ffi::FfiApp`, then `sptesting::export_ffi!` generates
the exported functions:

```rust,ignore
use sptesting::ScenarioContext;
use sptesting::ffi::{BoxError, FfiApp, bytes::Bytes, http::{Request, Response}};

struct Library { /* router, state… */ }

impl FfiApp for Library {
    /// Builds the application on a session: clone what it needs out of `ctx`
    /// (`ctx.db()`, `ctx.push()`, `ctx.mail()`, `ctx.slack()`, `ctx.redis_url(…)`…).
    async fn build(ctx: &ScenarioContext) -> Result<Self, BoxError> { /* … */ }

    /// Handles an HTTP request in memory.
    async fn handle(&self, request: Request<Bytes>) -> Response<Bytes> { /* … */ }

    /// Token for a reference of the scenario, e.g. `@pg.members.alice`.
    async fn login(&self, ctx: &ScenarioContext, reference: &str) -> Result<String, BoxError> {
        /* … */
    }
}

sptesting::export_ffi!(Library);
```

The library exports six C functions. Every function is **synchronous** (it blocks the calling
thread on a process-wide multi-thread tokio runtime), can be called from several threads at
once, and never unwinds across the boundary: a panic becomes an error.

| function | arguments | result |
|---|---|---|
| `sptesting_open` | `root`, `scenario`, `today` (nullable, `YYYY-MM-DD`) | `{"session": 1}` |
| `sptesting_login` | `session`, `reference` | `{"token": "…"}` |
| `sptesting_request` | `session`, `request_json` | `{"status": 200, "headers": {…}, "body_base64": "…"}` |
| `sptesting_outbox` | `session` | `{"push": […], "mail": […], "slack": […]}` |
| `sptesting_close` | `session` | `{"closed": true}` |
| `sptesting_free` | a pointer returned by the functions above | nothing |

- **Memory**: arguments are NUL-terminated UTF-8 strings owned by the caller. Every function
  but `sptesting_free` returns a NUL-terminated UTF-8 JSON string allocated by sptesting; free it
  with `sptesting_free`, once (`NULL` is accepted).
- **Errors**: any failure is `{"error": "<message>"}` in place of the result.
- **Sessions**: `sptesting_open` starts from the directory `root` (where `sptesting.toml` is
  looked up, as `Project::from_env`), opens the scenario with its own database copy (`mut`),
  and builds the application. Sessions are independent. `sptesting_close` drops the copy and
  empties the Redis databases of the scenario, like the end of a `mut` test; always call it. A
  session used after its close is an error.
- **Requests**: `{"method": "POST", "url": "/members?page=2", "headers": {"content-type": "…"},
  "body_base64": "…"}` (`headers` and `body_base64` are optional). Bodies are base64, so
  multipart and binary content go through unchanged. Response headers that occur several times
  are joined with `, `. A request that cannot be built (unknown method, invalid URL, header or
  base64) is an error, not a response.
- **Outbox**: what the application sent through the mocks of the session, in order. `push`:
  `token`, `title`, `body`, `data`. `mail`: `from`, `to`, `cc`, `bcc`, `reply_to`, `subject`,
  `text`, `html`, `attachments` (`filename`, `content_type`, `body_base64`), `headers`.
  `slack`: `ts`, `channel`, `text`, `blocks`, `thread_ts`.

Language bindings live in [`bindings/`](bindings): [`bindings/dart`](bindings/dart/README.md)
(Dart and Flutter, on pub.dev as `sptesting`). A complete example application is in
[`examples/ffi_library`](examples/ffi_library).

Without the macro, `Project::close_scenario(ctx)` closes a context opened with
`Project::open_scenario`, with the same cleanup as `Project::run`.

## Embedded Postgres

When `DATABASE_URL` is not set, sptesting uses its own Postgres server (PostgreSQL 18.7, from
the [`postgresql_embedded`](https://crates.io/crates/postgresql_embedded) crate):

- its binaries are downloaded once and its data lives under `postgres/` in the **servers
  directory**, `~/.cache/sptesting/` by default (see below);
- it runs without durability (`fsync`, `synchronous_commit` and `full_page_writes` off):
  test data never needs to survive a crash;
- there is one server per machine and servers directory: the first test process installs and
  starts it under a file lock, the next ones (other test binaries, later `cargo test` runs,
  other projects or git worktrees that use the same directory) reuse it, even if another
  checkout started it. It keeps running after the tests, like a server in a container; stop it
  with `<servers dir>/postgres/install/18.7.0/bin/pg_ctl stop -D <servers dir>/postgres/data`
  (the next test run starts it again): with the default directory,
  `pg_ctl stop -D ~/.cache/sptesting/postgres/data`. `cargo clean` does not remove it, since it
  is outside `target/`.

### Servers directory

By default the servers and binaries that sptesting launches (embedded Postgres, the Valkey
download and the per-process Valkey directories) live in a cache directory of the user, shared
by all the projects, checkouts and git worktrees of the machine, which therefore use one
Postgres server and one set of templates (several GB):

1. `$XDG_CACHE_HOME/sptesting` when `XDG_CACHE_HOME` is set, not empty and absolute;
2. otherwise `$HOME/.cache/sptesting` (on macOS too);
3. otherwise, when neither is usable, `target/sptesting` in the cargo target directory.

To use another directory, name it in `sptesting.toml`:

```toml
servers_dir = "/srv/sptesting"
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

To keep the servers of a project in its own target directory (the behavior before 0.6.1, one
server and one set of templates per checkout, removed by `cargo clean`), name that directory:

```toml
servers_dir = "target/sptesting"   # relative to sptesting.toml: put it at the root of the workspace
```

or `SPTESTING_SERVERS_DIR=target/sptesting` (relative to the current directory). A repository
can also set the variable for all its cargo commands in `.cargo/config.toml`, which cargo
resolves to an absolute path:

```toml
[env]
SPTESTING_SERVERS_DIR = { value = "target/sptesting", relative = true }
```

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

A test builds the templates it needs, on demand: its scenario and its ancestors, those that do
not exist yet. Running a single test builds nothing else. Tests of a process that need different
templates build them at the same time, with at most `build_concurrency` builds in flight
(default: the number of CPUs, at most 8); a template that several tests need is built once, and
the others wait for it. A template that cannot be built (a scenario that does not map onto the
schema, for instance) only fails the tests that depend on it.

## Locale of the test databases

By default the databases created by sptesting inherit the locale of the Postgres cluster, which
is the one of the machine that ran `initdb`: `C` on a minimal build host, `en_US.UTF-8` on a
laptop. `lower('É')` returns `É` in the first case and `é` in the second, and text is ordered
by bytes or by dictionary, so the same test can pass on one machine and fail on another. To
test against the locale of production, set `icu_locale`:

```toml
icu_locale = "en-US"
```

The root database of the schema is then created in UTF-8 with the ICU provider and that locale
(`CREATE DATABASE … TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER icu ICU_LOCALE 'en-US'
LC_COLLATE 'C' LC_CTYPE 'C'`), whatever the cluster: case mapping, `ILIKE`, regular
expressions and ordering come from ICU. Every template and copy derived from it inherits the
locale, and the value is part of the hash of the templates, so databases built with another
value (or without the key) are never reused. ICU is used rather than libc because it does not
depend on the locales installed on the machine (a minimal container may have none, and the
libc ordering rules of macOS differ from glibc's).

- The embedded Postgres (PostgreSQL 18, macOS and Linux, x86_64 and aarch64) is built with ICU.
  An external server (`DATABASE_URL`) must be PostgreSQL 16 or later built with ICU; otherwise
  sptesting stops with an error naming `icu_locale`. A value the server does not know is
  refused the same way, and a value that is not shaped like a locale identifier (`en-US`,
  `fr_FR`, `und`, `zh-Hant-TW`…) when `sptesting.toml` is read.
- **Remaining difference with a production server on libc `en_US.UTF-8`**: ICU en-US follows
  the Unicode CLDR collation tables and glibc `en_US.UTF-8` the ISO 14651 ones (which vary with
  the glibc version), so the relative order of punctuation, spaces and symbols, and of some
  rare accented or case-variant characters, can still differ between the two. Case mapping and
  `ILIKE` on letters agree, and so does the ordering of plain alphabetic text; a test whose
  expectation depends on how punctuation or symbols sort against letters and digits can still
  differ from production.

## Cleanup and retention

Every use of a scenario records the last use of its template, of the templates of its
ancestors and of its read copy. On the first test of a process, sptesting drops:

- templates and read copies unused for more than `retention` (default `"24h"`; units `s`, `m`,
  `h`, `d`), except those of the scenarios the project has today (their hashes are in its
  graph): the tests of the binary that have not run yet are about to ask for them, and only the
  size cap below applies to them;
- interrupted builds and abandoned `mut` copies;
- then, while all the sptesting databases of the server take more than `max_cache_size` (default
  `"4GB"`; units `B`, `KB`, `MB`, `GB`, `TB`, powers of 1024), the least recently used templates
  and read copies, oldest first. A database with an open connection, or used less than `min_age`
  ago (default `"1h"`), is never dropped, so a template another process has just built is safe.

The cleanup runs after the templates of the first scenario of the process are built, so what
has just been built is spared. `retention_days = N` is deprecated: it still works (as `retention = "Nd"`)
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

The workspace has two published crates: `crates/sptesting` (the library) and
`crates/sptesting_macros` (the `#[scenario]` attribute), plus the unpublished example
`examples/ffi_library`. The bindings for other languages are in `bindings/<language>`.

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features   # embedded Postgres, or DATABASE_URL=… for a server of your own
```

Clippy denies `unwrap` and `expect` everywhere, tests included. See [AGENTS.md](AGENTS.md) for
the contribution conventions.

Releases are published to crates.io from tags `vX.Y.Z`; see the Releasing section of
[AGENTS.md](AGENTS.md).

## License

MIT, see [LICENSE](LICENSE).
