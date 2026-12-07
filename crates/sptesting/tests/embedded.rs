//! Embedded Postgres server, used when `DATABASE_URL` is not set.

mod common;

use sptesting::{Access, Project, embedded_postgres_url};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// The embedded server is started (or found running) without `DATABASE_URL`, keeps its files
/// under the target directory, runs without durability, and serves scenarios.
#[tokio::test]
async fn the_embedded_server_serves_scenarios() -> TestResult {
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
