//! Temporary projects for the integration tests, and direct access to the Postgres server of the
//! tests (`DATABASE_URL`, or the embedded server).
//!
//! Each test binary uses a part of these helpers.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sptesting::{Project, database_url};
use sqlx::postgres::PgConnectOptions;
use sqlx::{ConnectOptions, Connection, PgConnection};

pub type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

static NEXT_TAG: AtomicU32 = AtomicU32::new(0);

pub struct TempProject {
    pub root: PathBuf,
}

/// Tag unique to this process and to this call.
pub fn unique_tag() -> String {
    format!(
        "{}_{}",
        std::process::id(),
        NEXT_TAG.fetch_add(1, Ordering::Relaxed)
    )
}

impl TempProject {
    /// Project with the fixture's schema and relations, and the given scenarios
    /// (`id` -> Jsonnet content). Its schema carries a unique tag: its databases are not
    /// shared with any other test.
    pub fn new(scenarios: &[(&str, &str)]) -> BoxResult<Self> {
        Self::with_schema_tag(&unique_tag(), scenarios)
    }

    /// Project in a fresh directory whose schema carries `tag` as a comment: two projects with
    /// the same tag and the same scenarios have the same content, hence the same databases.
    pub fn with_schema_tag(tag: &str, scenarios: &[(&str, &str)]) -> BoxResult<Self> {
        let root = std::env::temp_dir().join(format!("sptesting_it_{}", unique_tag()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("scenarios"))?;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture");
        let schema = fs::read_to_string(fixture.join("schema.sql"))?;
        fs::write(
            root.join("schema.sql"),
            format!("{schema}\n-- sptesting test {tag}\n"),
        )?;
        fs::copy(
            fixture.join("relations.jsonnet"),
            root.join("relations.jsonnet"),
        )?;
        let project = Self { root };
        project.write_config("")?;
        for (id, content) in scenarios {
            project.write_scenario(id, content)?;
        }
        Ok(project)
    }

    /// Writes `sptesting.toml`, with `extra` (additional TOML lines).
    pub fn write_config(&self, extra: &str) -> BoxResult<()> {
        // The size cap applies to every database of the server: tests keep it out of reach
        // unless they set their own.
        let cap = if extra.contains("max_cache_size") {
            ""
        } else {
            "max_cache_size = \"1TB\"\n"
        };
        fs::write(
            self.root.join("sptesting.toml"),
            format!(
                "schema = \"schema.sql\"\nscenarios = \"scenarios\"\nrelations = \"relations.jsonnet\"\n{cap}{extra}"
            ),
        )?;
        Ok(())
    }

    /// Writes a file (importable, e.g. `templates.libsonnet`) in the scenarios directory.
    pub fn write_file(&self, relative: &str, content: &str) -> BoxResult<()> {
        fs::write(self.root.join("scenarios").join(relative), content)?;
        Ok(())
    }

    pub fn write_scenario(&self, id: &str, content: &str) -> BoxResult<()> {
        let path = self.root.join("scenarios").join(format!("{id}.jsonnet"));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    /// (Re)opens the project: re-reads the scenario files.
    pub fn open(&self) -> BoxResult<Project> {
        Ok(Project::from_env(&self.root)?)
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn server_options() -> BoxResult<PgConnectOptions> {
    let url = database_url()?;
    Ok(url.parse::<PgConnectOptions>()?.disable_statement_logging())
}

/// Connection to the administration database of the server.
pub async fn connect_admin() -> BoxResult<PgConnection> {
    Ok(server_options()?.connect().await?)
}

/// Does the database exist on the server?
pub async fn exists(database: &str) -> BoxResult<bool> {
    let mut admin = connect_admin().await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(database)
            .fetch_one(&mut admin)
            .await?;
    admin.close().await?;
    Ok(exists)
}

/// Moves back by `hours` hours the last use of a template (`sptesting_t_...`) or of a read copy
/// (`sptesting_r_...`) in `sptesting_meta.last_used`.
pub async fn age_usage(database: &str, hours: i32) -> BoxResult<()> {
    let (kind, hash) = database
        .strip_prefix("sptesting_")
        .and_then(|rest| rest.split_once('_'))
        .ok_or("expected a database named sptesting_<kind>_<hash>")?;
    let kind = match kind {
        "t" => "template",
        "r" => "read",
        other => return Err(format!("no usage date for kind `{other}`").into()),
    };
    let mut meta = server_options()?
        .database("sptesting_meta")
        .connect()
        .await?;
    let updated = sqlx::query(
        "UPDATE last_used SET used_at = now() - make_interval(hours => $3) WHERE hash = $1 AND kind = $2",
    )
    .bind(hash)
    .bind(kind)
    .bind(hours)
    .execute(&mut meta)
    .await?
    .rows_affected();
    assert_eq!(updated, 1, "{database} has a usage date");
    meta.close().await?;
    Ok(())
}
