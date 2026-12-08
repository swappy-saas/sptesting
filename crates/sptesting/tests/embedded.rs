//! Embedded Postgres server, used when `DATABASE_URL` is not set.

mod common;

use sptesting::{Access, Project, embedded_postgres_url};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// The tests of this file share one server: they run one after the other, so that none of them
/// meets the first-use setup of another.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The embedded server is started (or found running) without `DATABASE_URL`, keeps its files
/// under the target directory, runs without durability, and serves scenarios.
#[tokio::test]
async fn the_embedded_server_serves_scenarios() -> TestResult {
    let _turn = ONE_AT_A_TIME.lock().await;
    let url = embedded_postgres_url()?;
    assert_eq!(embedded_postgres_url()?, url, "one server per process");

    let temp = common::TempProject::new(&[(
        "library",
        "{ pg: { libraries: { central: { name: 'Central' } } } }",
    )])?;
    let project = Project::open(&temp.root, &url)?;
    let opened = project
        .open_scenario("library", Access::Mutable, None)
        .await?;
    let name: String = sqlx::query_scalar("SELECT name FROM libraries")
        .fetch_one(opened.db())
        .await?;
    assert_eq!(name, "Central");
    for setting in ["fsync", "synchronous_commit", "full_page_writes"] {
        let value: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SHOW {setting}")))
            .fetch_one(opened.db())
            .await?;
        assert_eq!(value, "off", "{setting}");
    }
    let data_directory: String = sqlx::query_scalar("SHOW data_directory")
        .fetch_one(opened.db())
        .await?;
    let expected = std::path::Path::new("sptesting")
        .join("postgres")
        .join("data");
    assert!(
        std::path::Path::new(&data_directory).ends_with(&expected),
        "{data_directory}"
    );
    opened.db().close().await;
    project.drop_copy(opened.database()).await?;
    project.purge().await?;
    Ok(())
}

/// A project whose `sptesting.toml` sets `servers_dir` to a directory that already holds the
/// embedded server (here the default one, spelled differently) uses that server.
#[tokio::test]
async fn a_project_with_a_servers_dir_reuses_the_server_of_that_directory() -> TestResult {
    let _turn = ONE_AT_A_TIME.lock().await;
    if std::env::var(sptesting::DATABASE_URL_VARIABLE).is_ok() {
        return Ok(());
    }
    let url = embedded_postgres_url()?;
    let exe = std::env::current_exe()?;
    let target = exe
        .ancestors()
        .find(|directory| directory.join("CACHEDIR.TAG").is_file())
        .ok_or("no cargo target directory")?;
    let servers_dir = target.join("sptesting").join("postgres").join("..");

    let temp = common::TempProject::new(&[(
        "library",
        "{ pg: { libraries: { central: { name: 'Central' } } } }",
    )])?;
    temp.write_config(&format!(
        "servers_dir = {:?}\n",
        servers_dir.to_string_lossy()
    ))?;
    let project = temp.open()?;
    assert_eq!(
        project.config().servers_dir.as_deref(),
        Some(servers_dir.as_path())
    );
    let opened = project
        .open_scenario("library", Access::Mutable, None)
        .await?;
    let port: String = sqlx::query_scalar("SHOW port")
        .fetch_one(opened.db())
        .await?;
    assert!(url.contains(&format!(":{port}/")), "{url} / {port}");
    opened.db().close().await;
    project.drop_copy(opened.database()).await?;
    project.purge().await?;
    Ok(())
}
