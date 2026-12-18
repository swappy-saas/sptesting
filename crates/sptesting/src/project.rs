//! Project: configuration, scenario graph, template building on the server and cleanup of
//! unused databases.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use chrono::NaiveDate;
use futures::future::join_all;
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, Executor as _, PgConnection, Row as _};
use tokio::sync::{OnceCell, Semaphore};
use tracing::{info, warn};

use crate::config::Config;
use crate::context::{Access, OpenedScenario, ScenarioContext};
use crate::dataset::Dataset;
use crate::diff::diff;
use crate::embedded::{embedded_postgres_url, embedded_postgres_url_in, servers_dir};
use crate::error::{Result, ScenarioError};
use crate::eviction::{Candidate, eviction_order};
use crate::graph::{ExistingTemplates, Plan, SCHEMA_LABEL, ScenarioGraph, ScenarioNode, hex};
use crate::jsonnet::{evaluate_file, evaluate_scenario};
use crate::loader::{apply_diff, apply_schema};
use crate::relations::Relations;
use crate::schema::{Schema, introspect};
use crate::server::{
    DatabaseInfo, DatabaseKind, SET_READER_ROLE, Server, is_abandoned, is_concurrency_conflict,
    is_missing_database, short,
};
use crate::stores::Stores;
use crate::valkey;

/// Environment variable holding the URL of the test Postgres server (superuser connection).
pub const DATABASE_URL_VARIABLE: &str = "DATABASE_URL";

/// URL of the test Postgres server: `DATABASE_URL` when it is set, otherwise the embedded server
/// (see [`embedded_postgres_url`]), installed and started if needed.
pub fn database_url() -> Result<String> {
    match std::env::var(DATABASE_URL_VARIABLE) {
        Ok(url) => Ok(url),
        Err(_) => embedded_postgres_url(),
    }
}

/// Like [`database_url`], with the embedded server in the servers directory configured by a
/// project (`configured`).
fn database_url_for(configured: Option<&Path>) -> Result<String> {
    match std::env::var(DATABASE_URL_VARIABLE) {
        Ok(url) => Ok(url),
        Err(_) => embedded_postgres_url_in(&servers_dir(configured)?),
    }
}

/// Prefix of the comment set on each template (`COMMENT ON DATABASE`), followed by the
/// fingerprint of the project that built it and the node label.
const TEMPLATE_COMMENT: &str = "sptesting template: ";

/// Comments of the copies, followed by the project fingerprint and the scenario id.
const READ_COPY_COMMENT: &str = "sptesting read copy: ";
const MUT_COPY_COMMENT: &str = "sptesting mut copy: ";

/// Connections a test opens to its database.
const TEST_POOL_SIZE: u32 = 5;

/// Attempts of the `last_used` upsert on a deadlock or a serialization failure.
const TOUCH_ATTEMPTS: u32 = 5;
/// Pause before the first retry of the upsert, multiplied by the attempt number.
const TOUCH_BACKOFF: std::time::Duration = std::time::Duration::from_millis(20);

/// Kind of usage recorded in `sptesting_meta.last_used`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Usage {
    Template,
    Read,
}

impl Usage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Template => "template",
            Self::Read => "read",
        }
    }

    fn of(kind: DatabaseKind) -> Option<Self> {
        match kind {
            DatabaseKind::Template => Some(Self::Template),
            DatabaseKind::Read => Some(Self::Read),
            DatabaseKind::Building
            | DatabaseKind::PendingRead
            | DatabaseKind::Mutable
            | DatabaseKind::Meta => None,
        }
    }
}

pub struct Project {
    config: Config,
    server: Server,
    graph: ScenarioGraph,
    /// Fingerprint of the project path, carried by the comment of the databases it creates (plan
    /// labels, [`Project::databases`], [`Project::purge`]); database names do not depend on it.
    namespace: String,
    /// Builds in flight within the process (`build_concurrency`); other processes are
    /// serialized by the advisory locks of each hash.
    build_gate: Semaphore,
    cache: std::sync::Mutex<Cache>,
    housekeeping: OnceCell<()>,
    meta_ready: OnceCell<()>,
}

#[derive(Default)]
struct Cache {
    schema: Option<Arc<Schema>>,
    relations: Option<Arc<Relations>>,
    datasets: HashMap<String, Arc<OnceCell<Arc<Dataset>>>>,
    stores: HashMap<String, Arc<Stores>>,
    prepared: HashSet<String>,
    readable: HashSet<String>,
    /// Templates known to exist (or being built), by hash: one cell per template, initialized by
    /// the first test that needs it while the others wait for it.
    built: HashMap<String, Arc<OnceCell<()>>>,
}

impl Project {
    /// Project whose `sptesting.toml` is in `start` or one of its parents, on the server
    /// designated by `database_url` (superuser).
    pub fn open(start: &Path, database_url: &str) -> Result<Self> {
        Self::with_config(Config::discover(start)?, database_url)
    }

    fn with_config(config: Config, database_url: &str) -> Result<Self> {
        let admin: PgConnectOptions = database_url
            .parse()
            .map_err(ScenarioError::InvalidDatabaseUrl)?;
        let namespace =
            hex(&Sha256::digest(config.root.to_string_lossy().as_bytes()))[..8].to_owned();
        Ok(Self {
            graph: ScenarioGraph::scan(&config)?,
            server: Server::new(admin),
            namespace,
            build_gate: Semaphore::new(config.build_concurrency),
            config,
            cache: std::sync::Mutex::new(Cache::default()),
            housekeeping: OnceCell::new(),
            meta_ready: OnceCell::new(),
        })
    }

    /// Like [`Project::open`], with the server of [`database_url`]: `DATABASE_URL` (the database
    /// it names is only used for administration: sptesting creates its own databases alongside
    /// it), or the embedded server when it is not set.
    pub fn from_env(start: &Path) -> Result<Self> {
        let config = Config::discover(start)?;
        let url = database_url_for(config.servers_dir.as_deref())?;
        Self::with_config(config, &url)
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn graph(&self) -> &ScenarioGraph {
        &self.graph
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Build plan for the requested scenarios (and their ancestors), without building anything.
    pub async fn plan(&self, scenarios: &[&str]) -> Result<Plan> {
        let mut admin = self.server.connect_admin().await?;
        let plan = self.plan_with(&mut admin, scenarios).await;
        admin.close().await?;
        plan
    }

    /// A template is up to date as soon as its hash exists on the server, whichever project
    /// built it; "to rebuild" flags a scenario for which this project already built a template
    /// under a different hash.
    async fn plan_with(&self, admin: &mut PgConnection, scenarios: &[&str]) -> Result<Plan> {
        let mut existing = ExistingTemplates::default();
        for database in self.server.databases(admin).await? {
            if database.kind == DatabaseKind::Template {
                existing.hashes.insert(database.suffix);
                if let Some(label) = database
                    .comment
                    .as_deref()
                    .and_then(|comment| comment.strip_prefix(TEMPLATE_COMMENT))
                    .and_then(|rest| rest.split_once(' '))
                    .and_then(|(namespace, label)| (namespace == self.namespace).then_some(label))
                {
                    existing.labels.insert(label.to_owned());
                }
            }
        }
        Plan::compute(&self.graph, scenarios, &existing)
    }

    /// Builds the missing templates of the requested scenarios and their ancestors, each as
    /// soon as its parent is built (at most `build_concurrency` at a time), under the lock of
    /// its hash. Returns the executed plan.
    pub async fn prepare(&self, scenarios: &[&str]) -> Result<Plan> {
        let mut admin = self.server.connect_admin().await?;
        let plan = self.plan_with(&mut admin, scenarios).await?;
        admin.close().await?;
        if plan.is_up_to_date() && self.has_cached_schema().await? {
            return Ok(plan);
        }
        info!("sptesting plan:\n{plan}");
        // A template that was built (or adopted) earlier by this process may be gone since.
        for scenario in scenarios {
            self.forget_built(scenario);
        }
        let closure = self.graph.closure(scenarios)?;
        // A build counts as a use of every template on the path: another process's cleanup
        // will not remove a parent that is being copied.
        self.touch(&self.template_usages(&closure)).await?;
        for built in join_all(
            scenarios
                .iter()
                .map(|scenario| self.ensure_templates(scenario)),
        )
        .await
        {
            built?;
        }
        Ok(plan)
    }

    /// Makes sure the templates of a scenario and of its ancestors exist, building the missing
    /// ones. Tests that need different templates build them at the same time; a template that
    /// several of them need is built by one of them while the others wait for it. A failure is
    /// reported to every caller that depends on the failing template (the next one tries again).
    pub(crate) async fn ensure_templates(&self, scenario: &str) -> Result<()> {
        let lineage = self.graph.lineage(scenario)?;
        self.built_cell(self.graph.root_hash())
            .get_or_try_init(|| self.ensure_root_template())
            .await?;
        self.adopt_existing(&lineage).await?;
        for node in lineage {
            self.built_cell(&node.hash)
                .get_or_try_init(|| async {
                    let schema = self.schema().await?;
                    let _permit = self.build_gate.acquire().await.ok();
                    self.build_node(node, &schema).await
                })
                .await?;
        }
        Ok(())
    }

    fn built_cell(&self, hash: &str) -> Arc<OnceCell<()>> {
        self.cache()
            .built
            .entry(hash.to_owned())
            .or_default()
            .clone()
    }

    /// Forgets that the templates of a scenario and of its ancestors were built: the next use
    /// looks at the server again.
    fn forget_built(&self, scenario: &str) {
        let mut cache = self.cache();
        cache.prepared.remove(scenario);
        cache.readable.remove(scenario);
        cache.built.remove(self.graph.root_hash());
        if let Ok(lineage) = self.graph.lineage(scenario) {
            for node in lineage {
                cache.built.remove(&node.hash);
            }
        }
    }

    /// Marks as built the templates of `lineage` that already exist on the server, with one
    /// query for all of them.
    async fn adopt_existing(&self, lineage: &[&ScenarioNode]) -> Result<()> {
        let unknown: Vec<(&ScenarioNode, Arc<OnceCell<()>>)> = lineage
            .iter()
            .map(|node| (*node, self.built_cell(&node.hash)))
            .filter(|(_, cell)| !cell.initialized())
            .collect();
        if unknown.is_empty() {
            return Ok(());
        }
        let names: Vec<String> = unknown
            .iter()
            .map(|(node, _)| self.server.template_name(&node.hash))
            .collect();
        let mut admin = self.server.connect_admin().await?;
        let existing = self.server.existing(&mut admin, &names).await;
        admin.close().await?;
        let existing = existing?;
        for ((_, cell), name) in unknown.iter().zip(&names) {
            if existing.contains(name) {
                // Already set by a concurrent build of the same template: nothing to do.
                let _ = cell.set(());
            }
        }
        Ok(())
    }

    /// The root template, under the lock of its hash unless it already exists.
    async fn ensure_root_template(&self) -> Result<()> {
        let mut admin = self.server.connect_admin().await?;
        let ensured = self.ensure_root(&mut admin).await;
        admin.close().await?;
        ensured
    }

    /// Templates of a set of scenarios, root template included.
    fn template_usages(&self, closure: &BTreeSet<String>) -> Vec<(String, Usage)> {
        std::iter::once(self.graph.root_hash())
            .chain(
                closure
                    .iter()
                    .filter_map(|id| self.graph.node(id).ok())
                    .map(|node| node.hash.as_str()),
            )
            .map(|hash| (short(hash).to_owned(), Usage::Template))
            .collect()
    }

    /// Records the use of databases in `last_used`, under the shared lock of each hash: a
    /// removal in progress finishes first, and a later removal will see the new date.
    pub(crate) async fn touch(&self, usages: &[(String, Usage)]) -> Result<()> {
        let mut meta = self.connect_meta().await?;
        let hashes: BTreeSet<&str> = usages.iter().map(|(hash, _)| hash.as_str()).collect();
        for hash in &hashes {
            self.server.lock_hash_shared(&mut meta, hash).await?;
        }
        // Sorted and deduplicated pairs: every connection locks the rows of `last_used` in the
        // same global order, so concurrent upserts cannot deadlock on each other.
        let pairs: BTreeSet<(&str, &str)> = usages
            .iter()
            .map(|(hash, usage)| (hash.as_str(), usage.as_str()))
            .collect();
        let (keys, kinds): (Vec<&str>, Vec<&str>) = pairs.into_iter().unzip();
        let mut attempt = 1;
        loop {
            let result = sqlx::query(
                r#"
                -- sptesting:touch
                INSERT INTO last_used (hash, kind, used_at)
                SELECT u.hash, u.kind, now()
                FROM unnest($1::text[], $2::text[]) WITH ORDINALITY AS u(hash, kind, position)
                ORDER BY u.position
                ON CONFLICT (hash, kind) DO UPDATE SET used_at = EXCLUDED.used_at
                "#,
            )
            .bind(&keys)
            .bind(&kinds)
            .execute(&mut meta)
            .await;
            match result {
                Ok(_) => break,
                // The date of last use is only a hint: a transient conflict is retried.
                Err(error) if is_concurrency_conflict(&error) && attempt < TOUCH_ATTEMPTS => {
                    tokio::time::sleep(TOUCH_BACKOFF * attempt).await;
                    attempt += 1;
                }
                Err(error) => return Err(error.into()),
            }
        }
        // Closing the connection releases the shared locks.
        meta.close().await?;
        Ok(())
    }

    /// Ensures the root template exists and its introspected schema is cached, under the root hash lock.
    async fn ensure_root(&self, admin: &mut PgConnection) -> Result<()> {
        let hash = self.graph.root_hash();
        let template = self.server.template_name(hash);
        if self.server.exists(admin, &template).await? && self.has_cached_schema().await? {
            return Ok(());
        }
        let _permit = self.build_gate.acquire().await.ok();
        let mut lock = self.connect_meta().await?;
        self.server.lock_hash(&mut lock, hash).await?;
        let built = if !self.server.exists(admin, &template).await? {
            self.build_root(admin).await
        } else if !self.has_cached_schema().await? {
            self.reintrospect_root(admin).await
        } else {
            Ok(())
        };
        lock.close().await?;
        built
    }

    /// Root template: empty database + schema file; the introspected schema is stored in
    /// `sptesting_meta` (nobody ever connects to a template).
    async fn build_root(&self, admin: &mut PgConnection) -> Result<()> {
        let hash = self.graph.root_hash();
        let building = self.server.building_name(hash);
        // Interrupted build left by a killed process (we hold the hash lock).
        self.server.drop_database(admin, &building).await?;
        self.server
            .create_root_database(
                admin,
                &building,
                &format!("{TEMPLATE_COMMENT}{} {SCHEMA_LABEL}", self.namespace),
                self.config.icu_locale.as_deref(),
            )
            .await?;
        let mut conn = self.server.connect(&building).await?;
        apply_schema(&mut conn, &self.config.schema).await?;
        let schema = introspect(&mut conn).await?;
        conn.close().await?;
        self.store_schema(&schema).await?;
        self.publish(admin, &building, &self.server.template_name(hash))
            .await
    }

    /// The root template exists but its introspected schema is gone: introspect it on a
    /// throwaway copy.
    async fn reintrospect_root(&self, admin: &mut PgConnection) -> Result<()> {
        let hash = self.graph.root_hash();
        let building = self.server.building_name(hash);
        self.server.drop_database(admin, &building).await?;
        self.server
            .create_database(
                admin,
                &building,
                &self.server.template_name(hash),
                "sptesting introspection",
            )
            .await?;
        let mut conn = self.server.connect(&building).await?;
        let schema = introspect(&mut conn).await?;
        conn.close().await?;
        self.server.drop_database(admin, &building).await?;
        self.store_schema(&schema).await
    }

    /// Renames a built database and marks it as a template.
    async fn publish(
        &self,
        admin: &mut PgConnection,
        building: &str,
        template: &str,
    ) -> Result<()> {
        self.server
            .rename_database(admin, building, template)
            .await?;
        self.server.mark_template(admin, template).await
    }

    /// Template of a scenario, under the lock of its hash (another process may have built it
    /// in the meantime).
    async fn build_node(&self, node: &ScenarioNode, schema: &Schema) -> Result<()> {
        let mut lock = self.connect_meta().await?;
        self.server.lock_hash(&mut lock, &node.hash).await?;
        let built = self.build_node_locked(node, schema).await;
        lock.close().await?;
        built
    }

    /// Copy of the parent template + parent → scenario difference.
    async fn build_node_locked(&self, node: &ScenarioNode, schema: &Schema) -> Result<()> {
        let template = self.server.template_name(&node.hash);
        let mut admin = self.server.connect_admin().await?;
        if self.server.exists(&mut admin, &template).await? {
            admin.close().await?;
            return Ok(());
        }
        let child = self.dataset(&node.id).await?;
        let parent = match &node.parent {
            Some(parent) => self.dataset(parent).await?,
            None => Arc::new(Dataset::default()),
        };
        let parent_template = self.server.template_name(self.graph.parent_hash(node));
        let building = self.server.building_name(&node.hash);
        self.server.drop_database(&mut admin, &building).await?;
        self.server
            .create_database(
                &mut admin,
                &building,
                &parent_template,
                &format!("{TEMPLATE_COMMENT}{} {}", self.namespace, node.id),
            )
            .await?;
        let mut conn = self.server.connect(&building).await?;
        apply_diff(&mut conn, schema, &node.id, &diff(&parent, &child)).await?;
        conn.close().await?;
        self.publish(&mut admin, &building, &template).await?;
        admin.close().await?;
        info!(scenario = %node.id, "sptesting: template built");
        Ok(())
    }

    /// Connection to `sptesting_meta`, created if needed (once per process).
    async fn connect_meta(&self) -> Result<PgConnection> {
        let name = self.server.meta_name();
        self.meta_ready
            .get_or_try_init(|| async {
                let mut admin = self.server.connect_admin().await?;
                self.server
                    .create_database_if_missing(&mut admin, &name)
                    .await?;
                admin.close().await?;
                self.server.create_meta_schema(&name).await?;
                Ok::<(), ScenarioError>(())
            })
            .await?;
        self.server.connect(&name).await
    }

    async fn store_schema(&self, schema: &Schema) -> Result<()> {
        let json = serde_json::to_value(schema).map_err(ScenarioError::SchemaCache)?;
        let mut meta = self.connect_meta().await?;
        sqlx::query(
            r#"
            -- sptesting:store_schema
            INSERT INTO schema_cache (hash, schema) VALUES ($1, $2)
            ON CONFLICT (hash) DO UPDATE SET schema = EXCLUDED.schema
            "#,
        )
        .bind(self.graph.root_hash())
        .bind(json)
        .execute(&mut meta)
        .await?;
        meta.close().await?;
        self.cache().schema = Some(Arc::new(schema.clone()));
        Ok(())
    }

    async fn has_cached_schema(&self) -> Result<bool> {
        if self.cache().schema.is_some() {
            return Ok(true);
        }
        let mut meta = self.connect_meta().await?;
        let row = sqlx::query(
            r#"
            -- sptesting:load_schema
            SELECT schema FROM schema_cache WHERE hash = $1
            "#,
        )
        .bind(self.graph.root_hash())
        .fetch_optional(&mut meta)
        .await?;
        meta.close().await?;
        // Legitimate absence: the root template has not been built yet.
        let Some(row) = row else {
            return Ok(false);
        };
        let json: serde_json::Value = row.try_get("schema")?;
        let schema: Schema = serde_json::from_value(json).map_err(ScenarioError::SchemaCache)?;
        self.cache().schema = Some(Arc::new(schema));
        Ok(true)
    }

    /// Introspected schema of the root template (built by [`Project::prepare`]).
    pub async fn schema(&self) -> Result<Arc<Schema>> {
        if let Some(schema) = self.cache().schema.clone() {
            return Ok(schema);
        }
        self.has_cached_schema().await?;
        let schema = self.cache().schema.clone();
        schema.ok_or(ScenarioError::MissingSchemaCache)
    }

    async fn relations(&self, schema: &Schema) -> Result<Arc<Relations>> {
        if let Some(relations) = self.cache().relations.clone() {
            return Ok(relations);
        }
        let relations = match &self.config.relations {
            Some(path) => {
                let json = evaluate_file(path)?;
                Relations::from_json(&json, schema).map_err(|source| ScenarioError::Relations {
                    path: path.clone(),
                    source: Box::new(source),
                })?
            }
            None => Relations::default(),
        };
        let relations = Arc::new(relations);
        self.cache().relations = Some(relations.clone());
        Ok(relations)
    }

    /// Rows of a scenario (evaluated once per process).
    ///
    /// Tests that need the same rows at the same time share one evaluation; an error is not
    /// kept, the next call evaluates the scenario again.
    pub async fn dataset(&self, scenario: &str) -> Result<Arc<Dataset>> {
        let node = self.graph.node(scenario)?;
        let cell = self
            .cache()
            .datasets
            .entry(scenario.to_owned())
            .or_default()
            .clone();
        let dataset = cell
            .get_or_try_init(|| async {
                let schema = self.schema().await?;
                let relations = self.relations(&schema).await?;
                let json = evaluate_scenario(&node.path)?.pg;
                let dataset = Dataset::build(&schema, &relations, &json).map_err(|source| {
                    ScenarioError::Mapping {
                        scenario: scenario.to_owned(),
                        source: Box::new(source),
                    }
                })?;
                Ok::<_, ScenarioError>(Arc::new(dataset))
            })
            .await?;
        Ok(dataset.clone())
    }

    /// Content of the `s3`, `redis`, `sftp` and `pennylane` namespaces of a scenario (evaluated
    /// once per process).
    pub(crate) fn stores(&self, scenario: &str) -> Result<Arc<Stores>> {
        if let Some(stores) = self.cache().stores.get(scenario).cloned() {
            return Ok(stores);
        }
        let node = self.graph.node(scenario)?;
        let evaluated = evaluate_scenario(&node.path)?;
        let stores = Stores::parse(&evaluated.stores).map_err(|source| ScenarioError::Store {
            scenario: scenario.to_owned(),
            source: Box::new(source),
        })?;
        let stores = Arc::new(stores);
        self.cache()
            .stores
            .insert(scenario.to_owned(), stores.clone());
        Ok(stores)
    }

    /// Opens a scenario for a test: a shared read-only copy, or a dedicated `mut` copy (to be
    /// removed with [`Project::drop_copy`]), fresh in-memory stores and mocks and, when the scenario
    /// has Redis databases, logical databases of the Valkey server of the process (emptied by
    /// [`Project::run`]). Outside `run`, [`Project::close_scenario`] does that cleanup. The first call in the process runs the cleanup
    /// ([`Project::remove_unused`]).
    ///
    /// A template or a read copy removed by another process's cleanup since this process
    /// prepared it is rebuilt under its hash lock, then the opening is retried once.
    pub async fn open_scenario(
        &self,
        scenario: &str,
        access: Access,
        today: Option<NaiveDate>,
    ) -> Result<ScenarioContext> {
        match self.open_scenario_once(scenario, access, today).await {
            Err(ScenarioError::Database(error)) if is_missing_database(&error) => {
                self.forget_built(scenario);
                self.open_scenario_once(scenario, access, today).await
            }
            opened => opened,
        }
    }

    async fn open_scenario_once(
        &self,
        scenario: &str,
        access: Access,
        today: Option<NaiveDate>,
    ) -> Result<ScenarioContext> {
        let node = self.graph.node(scenario)?;
        let already_prepared = self.cache().prepared.contains(scenario);
        if !already_prepared {
            // Record the use of the scenario and all its ancestors, before the cleanup and
            // before checking that they exist.
            let closure = self.graph.closure(&[scenario])?;
            self.touch(&self.template_usages(&closure)).await?;
            self.ensure_templates(scenario).await?;
            self.cache().prepared.insert(scenario.to_owned());
        }
        // After the preparation: what was just built has just been used and is spared.
        self.housekeeping
            .get_or_try_init(|| async { self.remove_unused().await.map(|_| ()) })
            .await?;
        let dataset = self.dataset(scenario).await?;
        let stores = self.stores(scenario)?;
        let redis = if stores.redis.is_empty() {
            None
        } else {
            Some(valkey::lease(self.config.servers_dir.as_deref(), &stores.redis).await?)
        };
        let opened = self.open_database(scenario, &node.hash, access).await;
        let (database, pool) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                if let Some(redis) = &redis {
                    // The error of the opening is the one reported.
                    let _ = valkey::release(redis).await;
                }
                return Err(error);
            }
        };
        Ok(ScenarioContext::new(OpenedScenario {
            pool,
            dataset,
            stores,
            redis,
            scenario: scenario.to_owned(),
            today,
            database,
            access,
        }))
    }

    /// Database of a test and its pool.
    async fn open_database(
        &self,
        scenario: &str,
        hash: &str,
        access: Access,
    ) -> Result<(String, sqlx::PgPool)> {
        let template = self.server.template_name(hash);
        let (database, options) = match access {
            Access::ReadOnly => {
                let name = self.ensure_read_copy(scenario, hash, &template).await?;
                let options = self.server.admin_options(&name);
                (name, options)
            }
            Access::Mutable => {
                let name = self.server.mutable_name();
                let mut admin = self.server.connect_admin().await?;
                self.server
                    .create_database(
                        &mut admin,
                        &name,
                        &template,
                        &format!("{MUT_COPY_COMMENT}{} {scenario}", self.namespace),
                    )
                    .await?;
                admin.close().await?;
                let options = self.server.admin_options(&name);
                (name, options)
            }
        };
        let mut pool = PgPoolOptions::new().max_connections(TEST_POOL_SIZE);
        if access == Access::ReadOnly {
            // Each connection takes on the privileges of the reader role.
            pool = pool.after_connect(|conn, _| {
                Box::pin(async move {
                    conn.execute(SET_READER_ROLE).await?;
                    Ok(())
                })
            });
        }
        match pool.connect_with(options).await {
            Ok(pool) => Ok((database, pool)),
            Err(error) => {
                if access == Access::Mutable
                    && let Err(dropped) = self.drop_copy(&database).await
                {
                    warn!(%database, error = %dropped, "sptesting: cannot drop the test database");
                }
                Err(error.into())
            }
        }
    }

    /// Shared read copy of a scenario (created once under the lock of its hash, reused by all
    /// processes and all projects) with the privileges of the read-only role.
    async fn ensure_read_copy(&self, scenario: &str, hash: &str, template: &str) -> Result<String> {
        let name = self.server.read_name(hash);
        if self.cache().readable.contains(scenario) {
            return Ok(name);
        }
        self.touch(&[(short(hash).to_owned(), Usage::Read)]).await?;
        let mut admin = self.server.connect_admin().await?;
        if !self.server.exists(&mut admin, &name).await? {
            let mut lock = self.connect_meta().await?;
            self.server.lock_hash(&mut lock, hash).await?;
            let created = self
                .create_read_copy(&mut admin, scenario, hash, template, &name)
                .await;
            lock.close().await?;
            created?;
        }
        admin.close().await?;
        self.cache().readable.insert(scenario.to_owned());
        Ok(name)
    }

    /// Creates the read copy unless another process already did (hash lock held).
    async fn create_read_copy(
        &self,
        admin: &mut PgConnection,
        scenario: &str,
        hash: &str,
        template: &str,
        name: &str,
    ) -> Result<()> {
        if self.server.exists(admin, name).await? {
            return Ok(());
        }
        self.server.ensure_reader_role(admin).await?;
        let pending = self.server.pending_read_name(hash);
        self.server.drop_database(admin, &pending).await?;
        self.server
            .create_database(
                admin,
                &pending,
                template,
                &format!("{READ_COPY_COMMENT}{} {scenario}", self.namespace),
            )
            .await?;
        self.server.grant_read_only(&pending).await?;
        self.server.rename_database(admin, &pending, name).await
    }

    /// Removes a `mut` copy.
    pub async fn drop_copy(&self, database: &str) -> Result<()> {
        let mut admin = self.server.connect_admin().await?;
        self.server.drop_database(&mut admin, database).await?;
        admin.close().await?;
        Ok(())
    }

    /// Server cleanup, once per process (at the first [`Project::open_scenario`]) and one
    /// process at a time (global lock). Removes:
    /// - templates and read copies whose last use (`sptesting_meta.last_used`) is more than
    ///   `retention` old, or that have none and whose database is older than that delay;
    /// - interrupted builds (`b_`/`p_`) whose lock nobody holds;
    /// - abandoned `mut` copies (older than one hour).
    ///
    /// Only databases whose name follows the naming scheme of `server.rs` are considered: any
    /// other database is never touched. A database is never removed merely because it is absent from this project's graph (it
    /// may serve another project), nor while connections are open on it; a template or a read
    /// copy is removed only under the lock of its hash, after re-reading its last-use date.
    /// Returns the removed databases.
    pub async fn remove_unused(&self) -> Result<Vec<String>> {
        let mut meta = self.connect_meta().await?;
        self.server.lock_housekeeping(&mut meta).await?;
        let mut admin = self.server.connect_admin().await?;
        let removed = self.remove_unused_locked(&mut admin, &mut meta).await;
        self.server.unlock_housekeeping(&mut meta).await?;
        meta.close().await?;
        admin.close().await?;
        removed
    }

    async fn remove_unused_locked(
        &self,
        admin: &mut PgConnection,
        meta: &mut PgConnection,
    ) -> Result<Vec<String>> {
        let retention = seconds(self.config.retention);
        let rows = sqlx::query(
            r#"
            -- sptesting:last_used_ages
            SELECT hash, kind, EXTRACT(EPOCH FROM now() - used_at)::bigint AS age
            FROM last_used
            "#,
        )
        .fetch_all(&mut *meta)
        .await?;
        let mut ages: HashMap<(String, String), i64> = HashMap::with_capacity(rows.len());
        for row in rows {
            ages.insert(
                (row.try_get("hash")?, row.try_get("kind")?),
                row.try_get("age")?,
            );
        }
        let older = |age: Option<i64>| age.is_some_and(|age| age > retention);

        // Hashes of the current graph: its templates and read copies are what the tests of this
        // binary are about to ask for, whether or not one of them has been opened yet.
        let current: HashSet<String> = self
            .graph
            .hashes()
            .iter()
            .map(|hash| short(hash).to_owned())
            .collect();
        let mut removed = Vec::new();
        for database in self.server.databases(admin).await? {
            let remove = match database.kind {
                DatabaseKind::Meta => false,
                DatabaseKind::Mutable => {
                    is_abandoned(&database.suffix) && database.connections == 0
                }
                DatabaseKind::Building | DatabaseKind::PendingRead => {
                    // Lock is free: no process is building this hash.
                    if self.server.try_lock_hash(meta, &database.suffix).await? {
                        self.server.drop_database(admin, &database.name).await?;
                        self.server.unlock_hash(meta, &database.suffix).await?;
                        info!(database = %database.name, "sptesting: dropped an interrupted build");
                        removed.push(database.name);
                    }
                    continue;
                }
                DatabaseKind::Template | DatabaseKind::Read => {
                    let Some(usage) = Usage::of(database.kind) else {
                        continue;
                    };
                    let key = (database.suffix.clone(), usage.as_str().to_owned());
                    let expired = !current.contains(&database.suffix)
                        && match ages.get(&key) {
                            Some(age) => *age > retention,
                            None => older(database.age_seconds),
                        };
                    if expired
                        && database.connections == 0
                        && self.server.try_lock_hash(meta, &database.suffix).await?
                    {
                        let dropped = self
                            .drop_unused(admin, meta, &database, usage, retention)
                            .await;
                        self.server.unlock_hash(meta, &database.suffix).await?;
                        if dropped? {
                            removed.push(database.name);
                        }
                    }
                    continue;
                }
            };
            if remove {
                self.server.drop_database(admin, &database.name).await?;
                info!(database = %database.name, "sptesting: dropped an unused database");
                removed.push(database.name);
            }
        }

        self.evict_over_cap(admin, meta, &ages).await?;

        // Expired usage dates whose database no longer exists.
        let remaining: HashSet<(String, String)> = self
            .server
            .databases(admin)
            .await?
            .into_iter()
            .filter_map(|database| {
                Usage::of(database.kind).map(|usage| (database.suffix, usage.as_str().to_owned()))
            })
            .collect();
        let (hashes, kinds): (Vec<String>, Vec<String>) = ages
            .into_iter()
            .filter(|(key, age)| *age > retention && !remaining.contains(key))
            .map(|(key, _)| key)
            .unzip();
        forget_usages(meta, &hashes, &kinds).await?;
        Ok(removed)
    }

    /// While the managed databases take more than `max_cache_size`, removes the least recently
    /// used templates and read copies, skipping those that are connected or used less than
    /// `min_age` ago.
    async fn evict_over_cap(
        &self,
        admin: &mut PgConnection,
        meta: &mut PgConnection,
        ages: &HashMap<(String, String), i64>,
    ) -> Result<()> {
        let databases = self.server.databases(admin).await?;
        let mut sizes = HashMap::with_capacity(databases.len());
        let mut total = 0;
        for database in &databases {
            let size = self.server.size(admin, &database.name).await?;
            total += size;
            sizes.insert(database.name.clone(), size);
        }
        let max = i64::try_from(self.config.max_cache_size).unwrap_or(i64::MAX);
        if total <= max {
            return Ok(());
        }
        let min_age = seconds(self.config.min_age);
        let mut candidates = Vec::new();
        let mut by_name = HashMap::new();
        for database in databases {
            let Some(usage) = Usage::of(database.kind) else {
                continue;
            };
            let key = (database.suffix.clone(), usage.as_str().to_owned());
            // Without a usage date, the database is as old as its creation; with neither, it is
            // considered in use.
            let Some(idle_seconds) = ages.get(&key).copied().or(database.age_seconds) else {
                continue;
            };
            candidates.push(Candidate {
                name: database.name.clone(),
                size_bytes: sizes.get(&database.name).copied().unwrap_or(0),
                idle_seconds,
                connections: database.connections,
            });
            by_name.insert(database.name.clone(), (database, usage));
        }
        for candidate in eviction_order(candidates, min_age) {
            if total <= max {
                break;
            }
            let Some((database, usage)) = by_name.remove(&candidate.name) else {
                continue;
            };
            if !self.server.try_lock_hash(meta, &database.suffix).await? {
                continue;
            }
            let dropped = self
                .drop_unused(admin, meta, &database, usage, min_age)
                .await;
            self.server.unlock_hash(meta, &database.suffix).await?;
            if dropped? {
                total -= sizes.get(&database.name).copied().unwrap_or(0);
            }
        }
        Ok(())
    }

    /// Removes an expired template or read copy, hash lock held: re-reads its last-use date (a
    /// use may have been recorded since the listing) and its connections. Returns `true` if
    /// the database was removed.
    async fn drop_unused(
        &self,
        admin: &mut PgConnection,
        meta: &mut PgConnection,
        database: &DatabaseInfo,
        usage: Usage,
        retention: i64,
    ) -> Result<bool> {
        let recent: Option<bool> = sqlx::query_scalar(
            r#"
            -- sptesting:recently_used
            SELECT EXTRACT(EPOCH FROM now() - used_at)::bigint <= $3
            FROM last_used
            WHERE hash = $1 AND kind = $2
            "#,
        )
        .bind(&database.suffix)
        .bind(usage.as_str())
        .bind(retention)
        .fetch_optional(&mut *meta)
        .await?;
        if recent == Some(true) || self.server.connections(admin, &database.name).await? > 0 {
            return Ok(false);
        }
        self.server.drop_database(admin, &database.name).await?;
        forget_usages(
            meta,
            std::slice::from_ref(&database.suffix),
            &[usage.as_str().to_owned()],
        )
        .await?;
        if usage == Usage::Template {
            forget_schema(meta, std::slice::from_ref(&database.suffix)).await?;
        }
        info!(database = %database.name, "sptesting: dropped an unused database");
        Ok(true)
    }

    /// Project databases present on the server: templates and read copies of the hashes in its
    /// graph (possibly shared with other projects), and every database this project created
    /// (templates of older scenario versions, `mut` copies).
    pub async fn databases(&self) -> Result<Vec<String>> {
        let mut admin = self.server.connect_admin().await?;
        let names = self
            .own_databases(&mut admin)
            .await?
            .into_iter()
            .map(|database| database.name)
            .collect();
        admin.close().await?;
        Ok(names)
    }

    async fn own_databases(&self, admin: &mut PgConnection) -> Result<Vec<DatabaseInfo>> {
        let hashes: HashSet<String> = self
            .graph
            .hashes()
            .iter()
            .map(|hash| short(hash).to_owned())
            .collect();
        Ok(self
            .server
            .databases(admin)
            .await?
            .into_iter()
            .filter(|database| {
                let in_graph = matches!(
                    database.kind,
                    DatabaseKind::Template
                        | DatabaseKind::Read
                        | DatabaseKind::Building
                        | DatabaseKind::PendingRead
                ) && hashes.contains(&database.suffix);
                in_graph
                    || database
                        .comment
                        .as_deref()
                        .and_then(comment_namespace)
                        .is_some_and(|namespace| namespace == self.namespace)
            })
            .collect())
    }

    /// Name of the template of a scenario.
    pub fn template_database(&self, scenario: &str) -> Result<String> {
        Ok(self.server.template_name(&self.graph.node(scenario)?.hash))
    }

    /// Removes all databases of the project (see [`Project::databases`]) and their usage
    /// dates, including those shared with other projects.
    pub async fn purge(&self) -> Result<()> {
        let mut admin = self.server.connect_admin().await?;
        let mut hashes = Vec::new();
        let mut kinds = Vec::new();
        let mut templates = Vec::new();
        for database in self.own_databases(&mut admin).await? {
            self.server
                .drop_database(&mut admin, &database.name)
                .await?;
            if let Some(usage) = Usage::of(database.kind) {
                if usage == Usage::Template {
                    templates.push(database.suffix.clone());
                }
                hashes.push(database.suffix);
                kinds.push(usage.as_str().to_owned());
            }
        }
        admin.close().await?;
        let mut meta = self.connect_meta().await?;
        forget_usages(&mut meta, &hashes, &kinds).await?;
        forget_schema(&mut meta, &templates).await?;
        meta.close().await?;
        *self.cache() = Cache::default();
        Ok(())
    }
}

/// Removes usage dates (`hashes[i]`, `kinds[i]`).
async fn forget_usages(meta: &mut PgConnection, hashes: &[String], kinds: &[String]) -> Result<()> {
    if hashes.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"
        -- sptesting:forget_usages
        DELETE FROM last_used l
        USING unnest($1::text[], $2::text[]) AS f(hash, kind)
        WHERE l.hash = f.hash AND l.kind = f.kind
        "#,
    )
    .bind(hashes)
    .bind(kinds)
    .execute(meta)
    .await?;
    Ok(())
}

/// Removes the introspected schema of deleted root templates (truncated hashes from the names).
async fn forget_schema(meta: &mut PgConnection, hashes: &[String]) -> Result<()> {
    if hashes.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"
        -- sptesting:forget_schema
        DELETE FROM schema_cache s
        USING unnest($1::text[]) AS f(prefix)
        WHERE starts_with(s.hash, f.prefix)
        "#,
    )
    .bind(hashes)
    .execute(meta)
    .await?;
    Ok(())
}

/// Project fingerprint carried by a comment of the form `sptesting <kind>: <fingerprint> <label>`.
fn comment_namespace(comment: &str) -> Option<&str> {
    comment
        .strip_prefix("sptesting ")?
        .split_once(": ")?
        .1
        .split(' ')
        .next()
}

/// Whole seconds of a duration, saturating.
fn seconds(duration: std::time::Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}
