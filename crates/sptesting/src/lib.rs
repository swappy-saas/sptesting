//! Rust tests against a real Postgres database, on data "scenarios" described in Jsonnet.
//!
//! - `sptesting.toml` (looked up in the crate directory, then in its parents, typically at the
//!   root of the workspace; the `SPTESTING_ROOT` environment variable, read when the test runs,
//!   replaces the directory the search starts from): `schema = "schema.sql"`, `scenarios = "scenarios"`,
//!   `relations = "relations.jsonnet"` (optional), `retention = "24h"`, `min_age = "1h"`,
//!   `max_cache_size = "4GB"` and `servers_dir = "~/.cache/sptesting"` (all optional).
//! - Postgres server: the one of `DATABASE_URL`, with a superuser connection (creation of
//!   databases and of the read-only role, `SET ROLE`); without it, an embedded server
//!   (`postgresql_embedded`) whose files are under `postgres` in the servers directory
//!   (`~/.cache/sptesting` unless `servers_dir` or `SPTESTING_SERVERS_DIR` says otherwise), started
//!   once and shared by the test processes of that directory (see `embedded.rs`). The database the
//!   URL names is only used for administration: sptesting creates its own databases next to it,
//!   all prefixed with `sptesting_`. Read-only tests connect with the same identity, then switch
//!   to the `sptesting_reader` role (NOLOGIN, created when needed) with `SET ROLE`: they can only
//!   read the tables of `public`.
//! - Only the `public` schema is known: tables of other schemas are neither introspected nor
//!   loadable from a scenario.
//! - Loading: tables are written in foreign key order, triggers included. For a table that is
//!   part of a foreign key cycle (self-reference included), the columns that close the cycle are
//!   first written as NULL, then set with an UPDATE (and cleared before deletions). Only
//!   exception: when one of those columns is NOT NULL, the table is written with
//!   `session_replication_role = replica` (its triggers and foreign key checks are suspended,
//!   and its foreign keys are verified afterwards).
//! - Every `#[scenario]` registers its scenario when the binary starts: the first test of a
//!   process builds the templates of all the registered scenarios and their ancestors at once
//!   (each as soon as its parent is built, at most `build_concurrency` at a time), instead of
//!   one test after the other.
//! - Running the tests: `cargo test -p <crate>` (embedded server), or e.g.
//!   `DATABASE_URL=postgres://user:password@localhost:5432/postgres cargo test -p <crate>`.
//! - A scenario evaluates to an object whose only keys are the namespaces `pg` (tables and
//!   rows), `s3` (buckets and objects), `redis` (databases and entries), `sftp` (servers and
//!   files) and `pennylane` (collections and resources); any other key is an error. Only `pg`
//!   lives in the templates and their hash: `s3`, `sftp` and `pennylane` fill the in-memory
//!   stores of each test (`ctx.s3()`, `ctx.sftp()`, `ctx.pennylane()`), and `redis` fills
//!   logical databases of a Valkey server of the process, one per database of the scenario and
//!   per test (`ctx.redis_url("<database>")`). `import 'sptesting.libsonnet'` gives helpers that
//!   build these namespaces.
//! - Every test also gets empty in-memory outboxes that record what the code under test sends:
//!   push notifications (`ctx.push()`), emails (`ctx.mail()`) and Slack messages
//!   (`ctx.slack()`). No server is involved: the application implements its own client traits
//!   on these mocks, which can also simulate failures.
//! - A scenario `scenarios/library/arrival.jsonnet` inherits from `scenarios/library.jsonnet`
//!   (`(import '../library.jsonnet') + { pg+: { … } }`); every scenario becomes a Postgres
//!   template built from the template of its parent.
//! - `#[scenario("library/arrival", today = "2026-03-01")] async fn t(ctx: ScenarioContext)`
//!   generates a `#[tokio::test]`: read-only on a shared copy by default, dedicated copy with
//!   `mut`. The test returns `()` or `Result<(), E>` with `E: Debug` (an `Err` fails the test).
//! - Databases shared between projects (e.g. git worktrees of the same repository): a template
//!   (and its read copy) is named after the hash of its content (`sptesting_t_<hash>`, `sptesting_r_<hash>`,
//!   see `server.rs`), without any reference to the project; two projects with identical schema
//!   and scenarios reuse the same databases, built once under an advisory lock per hash.
//! - Cleanup by last use: every opening of a scenario and every build records, in
//!   `sptesting_meta.last_used`, the use of the template of the scenario and of all its ancestors (and
//!   of its read copy). On the first test of a process, templates and read copies unused for
//!   `retention` are dropped, as well as interrupted builds and abandoned `mut` copies; then, while
//!   the managed databases take more than `max_cache_size`, the least recently used ones are
//!   dropped (never one with a connection, nor one used less than `min_age` ago).
//!   A database missing from the current graph is never dropped for that reason alone: another
//!   project may use it. Only databases whose name follows the naming scheme are managed: any
//!   other database, even one starting with `sptesting_`, is never touched.
//! - `ctx.today()` / `ctx.now()`: date and instant of the test (frozen at noon UTC on `today`,
//!   otherwise the real ones), from which to build the clock injected into the tested code.

mod config;
mod context;
mod dataset;
mod diff;
mod embedded;
mod error;
mod eviction;
mod graph;
mod jsonnet;
mod loader;
mod mail;
mod order;
mod pennylane;
mod project;
mod push;
mod relations;
mod resp;
mod s3;
mod scheduler;
mod schema;
mod server;
mod sftp;
mod slack;
mod stores;
mod valkey;

pub use config::Config;
pub use context::{Access, FromId, ScenarioContext, ScenarioRefs, TestOutcome};
pub use dataset::{Dataset, IdValue, Row, RowKey};
pub use embedded::{SERVERS_DIR_VARIABLE, embedded_postgres_url};
pub use error::{MappingError, ReferenceError, Result, ScenarioError, StoreError, Suggestion};
pub use graph::{NodeStatus, Plan, PlanEntry, SCHEMA_LABEL, ScenarioGraph, ScenarioNode};
pub use mail::{Attachment, Mail, MailFailure, Mailbox};
pub use pennylane::{PennylaneCall, PennylaneError, PennylaneStore};
pub use project::{DATABASE_URL_VARIABLE, Project, database_url};
pub use push::{PushFailure, PushMessage, PushOutbox};
pub use s3::{S3Object, S3Store};
pub use schema::Schema;
pub use server::READER_ROLE;
pub use sftp::{SftpError, SftpOperation, SftpStore};
pub use slack::{SlackFailure, SlackMessage, SlackOutbox, SlackPost, SlackUpdateRecord};
pub use sptesting_macros::{ScenarioRefs, scenario};
pub use valkey::VALKEY_BIN_VARIABLE;

/// Support for the code generated by `#[scenario]` (not stable).
#[doc(hidden)]
pub mod __private {
    use std::collections::HashMap;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};

    use chrono::NaiveDate;

    use crate::context::{Access, FromId, ScenarioContext, ScenarioRefs, TestOutcome};
    use crate::error::ScenarioError;
    use crate::project::{Project, Usage};

    pub use {inventory, tokio};

    /// A scenario named by a `#[scenario]` test, registered when the binary starts.
    pub struct RegisteredScenario {
        pub manifest_dir: &'static str,
        pub scenario: &'static str,
    }

    inventory::collect!(RegisteredScenario);

    /// Announces `scenarios` to `project` as the registered ones (integration tests of the
    /// preparation of all the scenarios at once).
    pub fn register_scenarios(project: &Project, scenarios: &[&str]) {
        project.register_scenarios(scenarios.iter().copied());
    }

    /// Records the use of the templates with these hashes in `last_used` (integration tests of
    /// the concurrent writes to that table).
    pub async fn touch_templates(project: &Project, hashes: &[String]) -> crate::Result<()> {
        let usages: Vec<(String, Usage)> = hashes
            .iter()
            .map(|hash| (hash.clone(), Usage::Template))
            .collect();
        project.touch(&usages).await
    }

    /// Parameters of a `#[scenario]` test.
    pub struct TestSpec {
        pub manifest_dir: &'static str,
        pub scenario: &'static str,
        pub today: Option<&'static str>,
        pub access: Access,
    }

    /// Projects opened in the process, by crate directory: the graph, the schema and the
    /// evaluated scenarios are shared by all the tests of the binary.
    static PROJECTS: OnceLock<Mutex<HashMap<PathBuf, Arc<Project>>>> = OnceLock::new();

    fn shared_project(manifest_dir: &str) -> Arc<Project> {
        let projects = PROJECTS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut projects = projects.lock().unwrap_or_else(PoisonError::into_inner);
        let key = PathBuf::from(manifest_dir);
        if let Some(project) = projects.get(&key) {
            return project.clone();
        }
        let project = match Project::from_env(Path::new(manifest_dir)) {
            Ok(project) => Arc::new(project),
            Err(error) => panic!("sptesting: {error}"),
        };
        project.register_scenarios(
            inventory::iter::<RegisteredScenario>()
                .filter(|registered| registered.manifest_dir == manifest_dir)
                .map(|registered| registered.scenario),
        );
        projects.insert(key, project.clone());
        project
    }

    pub async fn run_test<F, Fut>(spec: TestSpec, body: F)
    where
        F: FnOnce(ScenarioContext) -> Fut,
        Fut: Future,
        Fut::Output: TestOutcome,
    {
        let today = spec.today.map(|value| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .unwrap_or_else(|_| panic!("`today = \"{value}\"` is not a YYYY-MM-DD date"))
        });
        shared_project(spec.manifest_dir)
            .run(spec.scenario, spec.access, today, body)
            .await;
    }

    /// Same as [`run_test`] for a test that takes a [`ScenarioRefs`] as second argument, loaded
    /// once the database is ready.
    pub async fn run_test_with_refs<R, F, Fut>(spec: TestSpec, body: F)
    where
        R: ScenarioRefs,
        F: FnOnce(ScenarioContext, R) -> Fut,
        Fut: Future,
        Fut::Output: TestOutcome,
    {
        run_test(spec, async move |ctx: ScenarioContext| {
            let refs = match R::load(&ctx) {
                Ok(refs) => refs,
                Err(error) => panic!("{error}"),
            };
            body(ctx, refs).await
        })
        .await;
    }

    /// Resolves the field `field` of a `#[derive(ScenarioRefs)]` struct.
    pub fn load_ref<T: FromId>(
        ctx: &ScenarioContext,
        field: &str,
        reference: &str,
    ) -> Result<T, ScenarioError> {
        ctx.try_id(reference)
            .map_err(|source| ScenarioError::ScenarioRefField {
                field: field.to_owned(),
                source: Box::new(source),
            })
    }
}
