//! Administration operations on the Postgres server: databases named by hash, locks,
//! read-only role.
//!
//! Databases are shared by all projects (e.g. git worktrees) using the server and addressed by
//! their content: a node's hash already covers schema, relations, scenario and ancestors, so
//! two checkouts with identical content share the same database and different contents get
//! different names. They all carry the `sptesting_` prefix:
//! - `sptesting_t_<hash>` template of a graph node (`IS_TEMPLATE true`);
//! - `sptesting_r_<hash>` shared read copy of a scenario;
//! - `sptesting_b_<hash>` / `sptesting_p_<hash>` template / read copy under construction;
//! - `sptesting_m_<seconds>_<pid>_<n>` copy dedicated to a `mut` test;
//! - `sptesting_meta` introspected schema of each root template and last-use date of each
//!   template and read copy (table `last_used`).
//!
//! Only databases whose name follows this scheme are listed, and therefore managed: any other
//! database, even one starting with `sptesting_`, is never touched.
//!
//! Advisory locks are taken on `sptesting_meta` (an advisory lock is scoped to one database, and
//! `sptesting_meta` is the only one common to all projects, whatever the administration database of
//! their `DATABASE_URL`): one per hash, exclusive to build or remove the `t_`/`r_`/`b_`/`p_`
//! databases of that hash, shared to record their use; plus a global lock so that only one
//! cleanup runs at a time.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, PgConnection, Row};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::error::{Result, ScenarioError};
use crate::schema::quote_ident;

/// Role used by read tests (shared by all projects on the server), without login privilege:
/// connections use the identity from `DATABASE_URL` and then `SET ROLE`.
pub const READER_ROLE: &str = "sptesting_reader";

/// Statement run on each connection of a read test (switches to `READER_ROLE`).
pub const SET_READER_ROLE: &str = "SET ROLE sptesting_reader";

/// Prefix of all databases created by the framework.
pub const PREFIX: &str = "sptesting_";

/// Length of the hash in database names (Postgres names are limited to 63 characters: the
/// longest name, a `mut` copy, stays below 55).
const HASH_LENGTH: usize = 20;

/// Age beyond which a `mut` copy is considered abandoned (process killed).
pub const ABANDONED_COPY_SECONDS: u64 = 3600;

/// Key of the advisory lock that serializes the creation of the metadata tables.
const META_SCHEMA_LOCK: i64 = 0x5350_5445_5354_4d53;

/// How long a rename waits for the sessions of a database to exit, and the pauses between two
/// checks (doubling from the first to the last).
const SESSION_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const SESSION_EXIT_FIRST_POLL: Duration = Duration::from_millis(1);
const SESSION_EXIT_LAST_POLL: Duration = Duration::from_millis(8);

/// `CREATE DATABASE` copies the files of its template and forces checkpoints: the throughput of
/// the file system falls when many copies run together, so a process runs at most this many at a
/// time (templates, read copies and `mut` copies alike).
const MAX_CONCURRENT_COPIES: usize = 4;

static COPY_SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_COPIES);

/// Waits for one of the copy slots; it is given back when the permit is dropped.
async fn copy_slot() -> Option<SemaphorePermit<'static>> {
    // The semaphore is never closed.
    COPY_SLOTS.acquire().await.ok()
}

static COPY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseKind {
    Template,
    Read,
    Building,
    PendingRead,
    Mutable,
    Meta,
}

#[derive(Debug, Clone)]
pub struct DatabaseInfo {
    pub name: String,
    pub kind: DatabaseKind,
    /// Truncated hash (templates, read copies and builds) or timestamp (`mut`) carried by the
    /// name; empty for `meta`.
    pub suffix: String,
    pub comment: Option<String>,
    /// Connections open on the database.
    pub connections: i64,
    /// Age of the database in seconds (modification time of its `PG_VERSION` file, written at
    /// creation); `None` outside the default tablespace.
    pub age_seconds: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Server {
    admin: PgConnectOptions,
}

impl Server {
    pub fn new(admin: PgConnectOptions) -> Self {
        Self {
            admin: admin.disable_statement_logging(),
        }
    }

    pub fn template_name(&self, hash: &str) -> String {
        format!("{PREFIX}t_{}", short(hash))
    }

    pub fn read_name(&self, hash: &str) -> String {
        format!("{PREFIX}r_{}", short(hash))
    }

    pub fn building_name(&self, hash: &str) -> String {
        format!("{PREFIX}b_{}", short(hash))
    }

    pub fn pending_read_name(&self, hash: &str) -> String {
        format!("{PREFIX}p_{}", short(hash))
    }

    pub fn meta_name(&self) -> String {
        format!("{PREFIX}meta")
    }

    /// Timestamped name of a `mut` copy: the cleanup recognizes those of a killed process.
    pub fn mutable_name(&self) -> String {
        let sequence = COPY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        format!(
            "{PREFIX}m_{}_{}_{sequence}",
            now_seconds(),
            std::process::id()
        )
    }

    /// Connection options (superuser) for a database.
    pub fn admin_options(&self, database: &str) -> PgConnectOptions {
        self.admin.clone().database(database)
    }

    /// Connection to the administration database (the one from `DATABASE_URL`).
    pub async fn connect_admin(&self) -> Result<PgConnection> {
        Ok(self.admin.connect().await?)
    }

    pub async fn connect(&self, database: &str) -> Result<PgConnection> {
        Ok(self.admin_options(database).connect().await?)
    }

    /// Databases of the framework present on the server: those whose name follows the naming
    /// scheme (any other name is ignored).
    pub async fn databases(&self, conn: &mut PgConnection) -> Result<Vec<DatabaseInfo>> {
        let rows = sqlx::query(
            r#"
            -- sptesting:list_databases
            SELECT
                d.datname::text AS name,
                shobj_description(d.oid, 'pg_database') AS comment,
                (SELECT count(*) FROM pg_stat_activity a WHERE a.datid = d.oid) AS connections,
                EXTRACT(EPOCH FROM now() - (pg_stat_file(
                    'base/' || d.oid || '/PG_VERSION', true
                )).modification)::bigint AS age_seconds
            FROM pg_database d
            WHERE starts_with(d.datname, $1)
            ORDER BY d.datname
            "#,
        )
        .bind(PREFIX)
        .fetch_all(conn)
        .await?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.try_get("name")?;
            let Some((kind, suffix)) = parse_name(&name[PREFIX.len()..]) else {
                continue;
            };
            result.push(DatabaseInfo {
                comment: row.try_get("comment")?,
                connections: row.try_get("connections")?,
                age_seconds: row.try_get("age_seconds")?,
                suffix: suffix.to_owned(),
                name,
                kind,
            });
        }
        Ok(result)
    }

    /// Size on disk of a database, in bytes (0 if it was dropped in the meantime).
    pub async fn size(&self, conn: &mut PgConnection, name: &str) -> Result<i64> {
        let size: std::result::Result<Option<Option<i64>>, sqlx::Error> = sqlx::query_scalar(
            r#"
            -- sptesting:database_size
            SELECT pg_database_size(oid)::bigint FROM pg_database WHERE datname = $1
            "#,
        )
        .bind(name)
        .fetch_optional(conn)
        .await;
        match size {
            Ok(size) => Ok(size.flatten().unwrap_or(0)),
            // The database disappeared between the lookup of its oid and the measure.
            Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42704") => Ok(0),
            Err(error) => Err(error.into()),
        }
    }

    /// Does a database with this name exist?
    pub async fn exists(&self, conn: &mut PgConnection, name: &str) -> Result<bool> {
        Ok(sqlx::query_scalar(
            r#"
            -- sptesting:database_exists
            SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)
            "#,
        )
        .bind(name)
        .fetch_one(conn)
        .await?)
    }

    /// Names, among `names`, of the databases that exist.
    pub async fn existing(
        &self,
        conn: &mut PgConnection,
        names: &[String],
    ) -> Result<HashSet<String>> {
        let found: Vec<String> = sqlx::query_scalar(
            r#"
            -- sptesting:databases_exist
            SELECT datname::text FROM pg_database WHERE datname = ANY($1)
            "#,
        )
        .bind(names)
        .fetch_all(conn)
        .await?;
        Ok(found.into_iter().collect())
    }

    /// Connections open on a database (0 if it does not exist).
    pub async fn connections(&self, conn: &mut PgConnection, name: &str) -> Result<i64> {
        Ok(sqlx::query_scalar(
            r#"
            -- sptesting:database_connections
            SELECT count(*) FROM pg_stat_activity WHERE datname = $1
            "#,
        )
        .bind(name)
        .fetch_one(conn)
        .await?)
    }

    /// `CREATE DATABASE name TEMPLATE template` + comment.
    pub async fn create_database(
        &self,
        conn: &mut PgConnection,
        name: &str,
        template: &str,
        comment: &str,
    ) -> Result<()> {
        let slot = copy_slot().await;
        let created = sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE DATABASE {} TEMPLATE {} STRATEGY {COPY_STRATEGY}",
            quote_ident(name),
            quote_ident(template)
        )))
        .execute(&mut *conn)
        .await;
        drop(slot);
        created?;
        sqlx::raw_sql(AssertSqlSafe(format!(
            "COMMENT ON DATABASE {} IS {}",
            quote_ident(name),
            quote_literal(comment)
        )))
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Creates the empty database of a root template (a copy of `template0`). With an ICU locale
    /// it is created in UTF-8 with the ICU provider and that locale, independently of the
    /// locale of the cluster (`LC_COLLATE` and `LC_CTYPE` are pinned to `C`: with the ICU
    /// provider, the default collation, case mapping and `ILIKE` come from ICU).
    pub async fn create_root_database(
        &self,
        conn: &mut PgConnection,
        name: &str,
        comment: &str,
        icu_locale: Option<&str>,
    ) -> Result<()> {
        let Some(locale) = icu_locale else {
            return self.create_database(conn, name, "template0", comment).await;
        };
        let (version, number): (String, i32) = sqlx::query_as(
            r#"
            -- sptesting:server_version
            SELECT current_setting('server_version'), current_setting('server_version_num')::int
            "#,
        )
        .fetch_one(&mut *conn)
        .await?;
        let unavailable = |reason| ScenarioError::IcuUnavailable {
            locale: locale.to_owned(),
            server_version: version.clone(),
            reason,
        };
        if number < MIN_ICU_DATABASE_VERSION {
            return Err(unavailable("predates `icu_validation_level`"));
        }
        let with_icu: bool = sqlx::query_scalar(
            r#"
            -- sptesting:server_has_icu
            SELECT EXISTS (SELECT 1 FROM pg_collation WHERE collprovider = 'i')
            "#,
        )
        .fetch_one(&mut *conn)
        .await?;
        if !with_icu {
            return Err(unavailable("was built without ICU"));
        }
        // By default the server only warns about a locale it does not know.
        sqlx::raw_sql("SET icu_validation_level = 'error'")
            .execute(&mut *conn)
            .await?;
        let slot = copy_slot().await;
        let created = sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE DATABASE {} TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER icu \
             ICU_LOCALE {} LC_COLLATE 'C' LC_CTYPE 'C' STRATEGY {COPY_STRATEGY}",
            quote_ident(name),
            quote_literal(locale)
        )))
        .execute(&mut *conn)
        .await;
        drop(slot);
        sqlx::raw_sql("RESET icu_validation_level")
            .execute(&mut *conn)
            .await?;
        if let Err(source) = created {
            return Err(if has_code(&source, ICU_LOCALE_REJECTED_CODES) {
                ScenarioError::IcuLocaleRejected {
                    locale: locale.to_owned(),
                    source,
                }
            } else {
                source.into()
            });
        }
        sqlx::raw_sql(AssertSqlSafe(format!(
            "COMMENT ON DATABASE {} IS {}",
            quote_ident(name),
            quote_literal(comment)
        )))
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Creates an empty database if it does not exist (concurrent creation by another process
    /// is tolerated).
    pub async fn create_database_if_missing(
        &self,
        conn: &mut PgConnection,
        name: &str,
    ) -> Result<()> {
        if self.exists(conn, name).await? {
            return Ok(());
        }
        match sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE DATABASE {}",
            quote_ident(name)
        )))
        .execute(&mut *conn)
        .await
        {
            Ok(_) => Ok(()),
            Err(error) if is_duplicate(&error) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Creates the tables of the metadata database `name` (which exists) if they are missing.
    /// Processes that do it at the same time take turns under a session advisory lock: creating
    /// a table at the same time as another session can fail on the catalogs even with
    /// `IF NOT EXISTS`.
    pub async fn create_meta_schema(&self, name: &str) -> Result<()> {
        let mut meta = self.connect(name).await?;
        sqlx::query(
            r#"
            -- sptesting:lock_meta_schema
            SELECT pg_advisory_lock($1)
            "#,
        )
        .bind(META_SCHEMA_LOCK)
        .execute(&mut meta)
        .await?;
        let created = Self::create_meta_tables(&mut meta).await;
        let unlocked = sqlx::query(
            r#"
            -- sptesting:unlock_meta_schema
            SELECT pg_advisory_unlock($1)
            "#,
        )
        .bind(META_SCHEMA_LOCK)
        .execute(&mut meta)
        .await;
        meta.close().await?;
        created?;
        unlocked?;
        Ok(())
    }

    async fn create_meta_tables(meta: &mut PgConnection) -> Result<()> {
        for statement in [
            r#"
            -- sptesting:meta_schema_cache
            CREATE TABLE IF NOT EXISTS schema_cache (
                hash text PRIMARY KEY,
                schema jsonb NOT NULL
            )
            "#,
            r#"
            -- sptesting:meta_last_used
            CREATE TABLE IF NOT EXISTS last_used (
                hash text NOT NULL,
                kind text NOT NULL,
                used_at timestamptz NOT NULL,
                PRIMARY KEY (hash, kind)
            )
            "#,
        ] {
            sqlx::raw_sql(statement).execute(&mut *meta).await?;
        }
        Ok(())
    }

    /// Drops a database (template included), terminating remaining connections. A database
    /// that is already gone (removed by another process's cleanup) is not an error.
    pub async fn drop_database(&self, conn: &mut PgConnection, name: &str) -> Result<()> {
        // Only a template must lose its status before DROP: a copy (which the cleanup of several
        // processes may remove at the same time) is never altered, since an ALTER on a database
        // being dropped elsewhere would cut the connection.
        let is_template: Option<bool> = sqlx::query_scalar(
            r#"
            -- sptesting:is_template
            SELECT datistemplate FROM pg_database WHERE datname = $1
            "#,
        )
        .bind(name)
        .fetch_optional(&mut *conn)
        .await?;
        match is_template {
            // Database already dropped.
            None => return Ok(()),
            Some(true) => {
                // Two separate statements: DROP DATABASE refuses the implicit transaction block
                // of a multi-statement query.
                let unmarked = sqlx::raw_sql(AssertSqlSafe(format!(
                    "ALTER DATABASE {} IS_TEMPLATE false",
                    quote_ident(name)
                )))
                .execute(&mut *conn)
                .await;
                match unmarked {
                    Ok(_) => {}
                    Err(error) if is_missing_database(&error) => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
            }
            Some(false) => {}
        }
        let dropped = sqlx::raw_sql(AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_ident(name)
        )))
        .execute(&mut *conn)
        .await;
        match dropped {
            Ok(_) => Ok(()),
            Err(error) if is_missing_database(&error) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Renames a database whose connections the caller has closed. The server refuses to rename
    /// a database while a session is attached to it and rechecks every 100 ms: the backend of a
    /// connection that was just closed may not have exited yet, so the rename starts once no
    /// client session is left.
    pub async fn rename_database(
        &self,
        conn: &mut PgConnection,
        from: &str,
        to: &str,
    ) -> Result<()> {
        self.wait_until_unused(conn, from).await?;
        sqlx::raw_sql(AssertSqlSafe(format!(
            "ALTER DATABASE {} RENAME TO {}",
            quote_ident(from),
            quote_ident(to)
        )))
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Waits, at most [`SESSION_EXIT_TIMEOUT`], until no client session is attached to a
    /// database (the server cancels its own workers, autovacuum included, by itself). It is
    /// still the server that decides whether the database is in use: a session that outlives the
    /// delay is left to the statement that follows.
    async fn wait_until_unused(&self, conn: &mut PgConnection, name: &str) -> Result<()> {
        let started = Instant::now();
        let mut pause = SESSION_EXIT_FIRST_POLL;
        while started.elapsed() < SESSION_EXIT_TIMEOUT
            && self.client_sessions(conn, name).await? > 0
        {
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(SESSION_EXIT_LAST_POLL);
        }
        Ok(())
    }

    async fn client_sessions(&self, conn: &mut PgConnection, name: &str) -> Result<i64> {
        Ok(sqlx::query_scalar(
            r#"
            -- sptesting:client_sessions
            SELECT count(*) FROM pg_stat_activity
            WHERE datname = $1 AND backend_type = 'client backend'
            "#,
        )
        .bind(name)
        .fetch_one(conn)
        .await?)
    }

    pub async fn mark_template(&self, conn: &mut PgConnection, name: &str) -> Result<()> {
        sqlx::raw_sql(AssertSqlSafe(format!(
            "ALTER DATABASE {} IS_TEMPLATE true",
            quote_ident(name)
        )))
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Takes the exclusive lock of a hash (building or removing its databases) on `conn`, a
    /// connection to `sptesting_meta`; it is released when the connection is closed.
    pub async fn lock_hash(&self, conn: &mut PgConnection, hash: &str) -> Result<()> {
        sqlx::query(
            r#"
            -- sptesting:lock_hash
            SELECT pg_advisory_lock($1)
            "#,
        )
        .bind(hash_lock_key(hash))
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Tries to take the exclusive lock of a hash on `conn` without waiting (release it with
    /// [`Server::unlock_hash`]).
    pub async fn try_lock_hash(&self, conn: &mut PgConnection, hash: &str) -> Result<bool> {
        Ok(sqlx::query_scalar(
            r#"
            -- sptesting:try_lock_hash
            SELECT pg_try_advisory_lock($1)
            "#,
        )
        .bind(hash_lock_key(hash))
        .fetch_one(conn)
        .await?)
    }

    pub async fn unlock_hash(&self, conn: &mut PgConnection, hash: &str) -> Result<()> {
        sqlx::query(
            r#"
            -- sptesting:unlock_hash
            SELECT pg_advisory_unlock($1)
            "#,
        )
        .bind(hash_lock_key(hash))
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Shared lock of a hash: waits for a build or removal in progress to finish without
    /// blocking other users of the same hash; released when the connection is closed.
    pub async fn lock_hash_shared(&self, conn: &mut PgConnection, hash: &str) -> Result<()> {
        sqlx::query(
            r#"
            -- sptesting:lock_hash_shared
            SELECT pg_advisory_lock_shared($1)
            "#,
        )
        .bind(hash_lock_key(hash))
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Takes the cleanup lock (one at a time on the server) on `conn`; it is released by
    /// [`Server::unlock_housekeeping`] or when the connection is closed.
    pub async fn lock_housekeeping(&self, conn: &mut PgConnection) -> Result<()> {
        sqlx::query(
            r#"
            -- sptesting:lock_housekeeping
            SELECT pg_advisory_lock($1)
            "#,
        )
        .bind(lock_key("sptesting housekeeping"))
        .execute(conn)
        .await?;
        Ok(())
    }

    pub async fn unlock_housekeeping(&self, conn: &mut PgConnection) -> Result<()> {
        sqlx::query(
            r#"
            -- sptesting:unlock_housekeeping
            SELECT pg_advisory_unlock($1)
            "#,
        )
        .bind(lock_key("sptesting housekeeping"))
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Creates the reader role (NOLOGIN, no password) if it does not exist, and removes the
    /// login privilege from a role created by an earlier version (concurrent creation is
    /// tolerated).
    pub async fn ensure_reader_role(&self, conn: &mut PgConnection) -> Result<()> {
        sqlx::raw_sql(AssertSqlSafe(format!(
            r#"
            -- sptesting:ensure_reader_role
            DO $$
            BEGIN
                IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = {role}) THEN
                    CREATE ROLE {ident} NOLOGIN
                        NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION;
                ELSIF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = {role} AND rolcanlogin) THEN
                    ALTER ROLE {ident} NOLOGIN PASSWORD NULL;
                END IF;
            EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL;
            END
            $$
            "#,
            role = quote_literal(READER_ROLE),
            ident = quote_ident(READER_ROLE),
        )))
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Privileges of a read copy: the reader role can read and nothing else (no writes, no
    /// sequences, no temporary tables).
    pub async fn grant_read_only(&self, database: &str) -> Result<()> {
        let mut conn = self.connect(database).await?;
        let reader = quote_ident(READER_ROLE);
        sqlx::raw_sql(AssertSqlSafe(format!(
            r#"
            -- sptesting:grant_read_only
            REVOKE ALL ON DATABASE {db} FROM PUBLIC;
            REVOKE CREATE ON SCHEMA public FROM PUBLIC;
            GRANT USAGE ON SCHEMA public TO {reader};
            GRANT SELECT ON ALL TABLES IN SCHEMA public TO {reader};
            "#,
            db = quote_ident(database),
        )))
        .execute(&mut conn)
        .await?;
        conn.close().await?;
        Ok(())
    }
}

/// First server version (`server_version_num`) that can refuse an unknown ICU locale
/// (`icu_validation_level`, PostgreSQL 16).
const MIN_ICU_DATABASE_VERSION: i32 = 160_000;

/// SQLSTATEs of `CREATE DATABASE` when the ICU locale is not acceptable: `invalid_parameter_value`,
/// `undefined_object`, `feature_not_supported`, `syntax_error`.
const ICU_LOCALE_REJECTED_CODES: &[&str] = &["22023", "42704", "0A000", "42601"];

/// Copy strategy of `CREATE DATABASE … TEMPLATE`. FILE_COPY is faster than WAL_LOG for the
/// small template databases that tests build.
const COPY_STRATEGY: &str = "FILE_COPY";

/// Kind and suffix of a database from its name (without the `sptesting_` prefix); `None` when
/// the name does not follow the naming scheme.
fn parse_name(rest: &str) -> Option<(DatabaseKind, &str)> {
    if rest == "meta" {
        return Some((DatabaseKind::Meta, ""));
    }
    let (kind, suffix) = rest.split_once('_')?;
    let is_hash =
        suffix.len() == HASH_LENGTH && suffix.bytes().all(|byte| byte.is_ascii_hexdigit());
    let kind = match kind {
        "t" if is_hash => DatabaseKind::Template,
        "r" if is_hash => DatabaseKind::Read,
        "b" if is_hash => DatabaseKind::Building,
        "p" if is_hash => DatabaseKind::PendingRead,
        "m" if suffix.split('_').count() == 3
            && suffix.split('_').all(|part| part.parse::<u64>().is_ok()) =>
        {
            DatabaseKind::Mutable
        }
        _ => return None,
    };
    Some((kind, suffix))
}

/// A `mut` copy is abandoned when its timestamp (`<seconds>_<pid>_<n>`) is old.
pub fn is_abandoned(suffix: &str) -> bool {
    let Some(created) = suffix
        .split('_')
        .next()
        .and_then(|seconds| seconds.parse::<u64>().ok())
    else {
        return true;
    };
    now_seconds().saturating_sub(created) > ABANDONED_COPY_SECONDS
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn hash_lock_key(hash: &str) -> i64 {
    lock_key(&format!("sptesting hash {}", short(hash)))
}

fn lock_key(label: &str) -> i64 {
    let digest = Sha256::digest(label.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(bytes)
}

/// SQLSTATE `3D000` (`invalid_catalog_name`): the database does not exist.
pub(crate) fn is_missing_database(error: &sqlx::Error) -> bool {
    has_code(error, &["3D000"])
}

/// Object created at the same time by another process: `42P04` (`duplicate_database`),
/// `42P07` (`duplicate_table`) or `23505` (`unique_violation` on a catalog).
pub fn is_duplicate(error: &sqlx::Error) -> bool {
    has_code(error, &["42P04", "42P07", "23505"])
}

/// Transient concurrency failure of a statement: SQLSTATE `40P01` (`deadlock_detected`) or
/// `40001` (`serialization_failure`). Retrying the statement is safe.
pub fn is_concurrency_conflict(error: &sqlx::Error) -> bool {
    has_code(error, &["40P01", "40001"])
}

fn has_code(error: &sqlx::Error, codes: &[&str]) -> bool {
    error
        .as_database_error()
        .and_then(|database| database.code())
        .is_some_and(|code| codes.contains(&code.as_ref()))
}

/// Hash as carried by database names.
pub fn short(hash: &str) -> &str {
    &hash[..HASH_LENGTH.min(hash.len())]
}

/// SQL literal (`'…'`).
pub fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Several processes initialize the metadata tables of a new database at the same time:
    /// none fails, and the tables exist afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_metadata_initializations_do_not_fail() -> Result<()> {
        const INITIALIZATIONS: usize = 8;
        let url = crate::database_url()?;
        let admin: PgConnectOptions = url
            .parse()
            .map_err(crate::error::ScenarioError::InvalidDatabaseUrl)?;
        let server = std::sync::Arc::new(Server::new(admin));
        let name = format!("{PREFIX}meta_test_{}", std::process::id());
        let mut conn = server.connect_admin().await?;
        server.drop_database(&mut conn, &name).await?;
        server.create_database_if_missing(&mut conn, &name).await?;
        let mut tasks = Vec::new();
        for _ in 0..INITIALIZATIONS {
            let (server, name) = (server.clone(), name.clone());
            tasks.push(tokio::spawn(async move {
                server.create_meta_schema(&name).await
            }));
        }
        let mut failures = Vec::new();
        for task in tasks {
            if let Ok(Err(error)) = task.await {
                failures.push(error.to_string());
            }
        }
        let mut meta = server.connect(&name).await?;
        let tables: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_tables WHERE tablename IN ('schema_cache', 'last_used')",
        )
        .fetch_one(&mut meta)
        .await?;
        meta.close().await?;
        server.drop_database(&mut conn, &name).await?;
        conn.close().await?;
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(tables, 2);
        Ok(())
    }

    /// `wait_until_unused` returns once the client sessions of the database are gone, and the
    /// database can then be renamed.
    #[tokio::test]
    async fn waiting_for_a_database_ends_when_its_client_sessions_are_gone() -> Result<()> {
        let url = crate::database_url()?;
        let admin: PgConnectOptions = url
            .parse()
            .map_err(crate::error::ScenarioError::InvalidDatabaseUrl)?;
        let server = Server::new(admin);
        let from = format!("{PREFIX}rename_test_{}_from", std::process::id());
        let to = format!("{PREFIX}rename_test_{}_to", std::process::id());
        let mut conn = server.connect_admin().await?;
        server.drop_database(&mut conn, &from).await?;
        server.drop_database(&mut conn, &to).await?;
        server
            .create_database(&mut conn, &from, "template0", "rename test")
            .await?;

        let first = server.connect(&from).await?;
        let second = server.connect(&from).await?;
        assert_eq!(server.client_sessions(&mut conn, &from).await?, 2);
        let leaving = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            first.close().await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
            second.close().await
        });
        server.wait_until_unused(&mut conn, &from).await?;
        assert_eq!(server.client_sessions(&mut conn, &from).await?, 0);
        if let Ok(closed) = leaving.await {
            closed?;
        }

        server.rename_database(&mut conn, &from, &to).await?;
        assert!(server.exists(&mut conn, &to).await?);
        server.drop_database(&mut conn, &to).await?;
        conn.close().await?;
        Ok(())
    }

    /// With every copy slot taken, a copy waits; it goes through as soon as a slot is free.
    #[tokio::test]
    async fn copies_wait_for_a_free_slot() -> Result<()> {
        let url = crate::database_url()?;
        let admin: PgConnectOptions = url
            .parse()
            .map_err(crate::error::ScenarioError::InvalidDatabaseUrl)?;
        let server = Server::new(admin);
        let name = format!("{PREFIX}copy_slot_test_{}", std::process::id());
        let mut conn = server.connect_admin().await?;
        server.drop_database(&mut conn, &name).await?;

        let mut slots = Vec::new();
        for _ in 0..MAX_CONCURRENT_COPIES {
            slots.push(copy_slot().await);
        }
        let copy = {
            let (server, name) = (server.clone(), name.clone());
            tokio::spawn(async move {
                let mut conn = server.connect_admin().await?;
                let created = server
                    .create_database(&mut conn, &name, "template0", "copy slot test")
                    .await;
                conn.close().await?;
                created
            })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !copy.is_finished(),
            "the copy waits while every slot is taken"
        );
        assert!(!server.exists(&mut conn, &name).await?);

        slots.pop();
        if let Ok(created) = copy.await {
            created?;
        }
        assert!(server.exists(&mut conn, &name).await?);
        drop(slots);
        server.drop_database(&mut conn, &name).await?;
        conn.close().await?;
        Ok(())
    }

    #[test]
    fn names_are_parsed_by_kind() {
        let hash = "0123456789abcdef0123";
        assert_eq!(
            parse_name(&format!("t_{hash}")),
            Some((DatabaseKind::Template, hash))
        );
        assert_eq!(
            parse_name(&format!("r_{hash}")),
            Some((DatabaseKind::Read, hash))
        );
        assert_eq!(
            parse_name(&format!("b_{hash}")),
            Some((DatabaseKind::Building, hash))
        );
        assert_eq!(
            parse_name(&format!("p_{hash}")),
            Some((DatabaseKind::PendingRead, hash))
        );
        assert_eq!(
            parse_name("m_1000_42_3"),
            Some((DatabaseKind::Mutable, "1000_42_3"))
        );
        assert_eq!(parse_name("meta"), Some((DatabaseKind::Meta, "")));
    }

    #[test]
    fn unrecognized_names_are_not_managed() {
        let hash = "0123456789abcdef0123";
        for rest in [
            format!("5e4a6974_t_{hash}"),
            "5e4a6974_meta".to_owned(),
            format!("t_{hash}_bench_0"),
            "t_0123".to_owned(),
            "m_x_1_2".to_owned(),
            "reader".to_owned(),
            "other".to_owned(),
        ] {
            assert_eq!(parse_name(&rest), None, "{rest}");
        }
    }

    #[test]
    fn names_fit_in_a_postgres_identifier() {
        let hash = "f".repeat(64);
        let longest_mut = format!("{PREFIX}m_9999999999_{}_{}", u32::MAX, u64::MAX);
        for name in [
            format!("{PREFIX}t_{}", short(&hash)),
            format!("{PREFIX}meta"),
            longest_mut,
        ] {
            assert!(name.len() <= 63, "{name} is {} characters long", name.len());
        }
    }
}
