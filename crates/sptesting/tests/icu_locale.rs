//! `icu_locale`: the locale of the test databases, against the Postgres behind `DATABASE_URL`
//! (or the embedded server).

mod common;

use sptesting::{Access, Project, ScenarioError};

use common::{BoxResult, TempProject, unique_tag};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const LIBRARY: &str = "{ pg: { libraries: { central: { name: 'Central' } } } }";
const BRANCH: &str =
    "(import '../library.jsonnet') + { pg+: { libraries+: { annex: { name: 'Annex' } } } }";

fn project(config: &str) -> BoxResult<(TempProject, Project)> {
    let temp = TempProject::new(&[("library", LIBRARY), ("library/branch", BRANCH)])?;
    temp.write_config(config)?;
    let project = temp.open()?;
    Ok((temp, project))
}

async fn text(pool: &sqlx::PgPool, sql: &'static str) -> Result<String, sqlx::Error> {
    sqlx::query_scalar(sql).fetch_one(pool).await
}

const SORTED: &str = "SELECT string_agg(v, ',' ORDER BY v) FROM unnest(ARRAY['b', 'A', 'a', 'B', 'é', 'e', 'z']) AS v";

const C_SORTED: &str = "SELECT string_agg(v, ',' ORDER BY v COLLATE \"C\") FROM unnest(ARRAY['b', 'A', 'a', 'B', 'é', 'e', 'z']) AS v";

/// With `icu_locale = "en-US"` the database behaves like a UTF-8 / en-US one whatever the locale
/// of the cluster: case mapping and `ILIKE` know accents, and the ordering is the dictionary one.
#[tokio::test]
async fn an_icu_locale_gives_accent_aware_case_mapping_matching_and_ordering() -> TestResult {
    let (_temp, project) = project("icu_locale = \"en-US\"\n")?;
    let opened = project
        .open_scenario("library", Access::Mutable, None)
        .await?;
    let pool = opened.db();
    assert_eq!(text(pool, "SELECT lower('ÉCOLE')").await?, "école");
    assert_eq!(text(pool, "SELECT upper('école')").await?, "ÉCOLE");
    let matches: bool = sqlx::query_scalar("SELECT 'Émile' ILIKE 'émile%'")
        .fetch_one(pool)
        .await?;
    assert!(matches);
    let matches: bool = sqlx::query_scalar("SELECT 'Émile' ~* '^émile$'")
        .fetch_one(pool)
        .await?;
    assert!(matches);
    assert_eq!(text(pool, SORTED).await?, "a,A,b,B,e,é,z");
    assert_eq!(
        text(pool, C_SORTED).await?,
        "A,B,a,b,e,z,é",
        "the byte ordering of the `C` collation is not the one of the database"
    );
    assert_eq!(
        text(
            pool,
            "SELECT datlocprovider::text FROM pg_database WHERE datname = current_database()"
        )
        .await?,
        "i"
    );
    assert_eq!(
        text(pool, "SELECT pg_encoding_to_char(encoding) FROM pg_database WHERE datname = current_database()").await?,
        "UTF8"
    );
    pool.close().await;
    project.drop_copy(opened.database()).await?;
    project.purge().await?;
    Ok(())
}

/// The child templates, the read-only copies and the `mut` copies all keep the locale.
#[tokio::test]
async fn every_copy_inherits_the_icu_locale() -> TestResult {
    let (_temp, project) = project("icu_locale = \"en-US\"\n")?;
    for (scenario, access) in [
        ("library", Access::ReadOnly),
        ("library/branch", Access::ReadOnly),
        ("library/branch", Access::Mutable),
    ] {
        let opened = project.open_scenario(scenario, access, None).await?;
        assert_eq!(
            text(opened.db(), "SELECT lower('É')").await?,
            "é",
            "{scenario}"
        );
        assert_eq!(
            text(opened.db(), SORTED).await?,
            "a,A,b,B,e,é,z",
            "{scenario}"
        );
        opened.db().close().await;
        if access == Access::Mutable {
            project.drop_copy(opened.database()).await?;
        }
    }
    project.purge().await?;
    Ok(())
}

/// Without the key the databases keep the locale of `template0`, hence of the cluster: nothing
/// changes for an existing project.
#[tokio::test]
async fn without_the_key_the_databases_keep_the_locale_of_the_cluster() -> TestResult {
    let (_temp, project) = project("")?;
    assert_eq!(project.config().icu_locale, None);
    let opened = project
        .open_scenario("library", Access::Mutable, None)
        .await?;
    let pool = opened.db();
    let same: bool = sqlx::query_scalar(
        r#"
        SELECT (d.datlocprovider, d.datcollate, d.datctype, d.encoding)
             = (t.datlocprovider, t.datcollate, t.datctype, t.encoding)
        FROM pg_database d, pg_database t
        WHERE d.datname = current_database() AND t.datname = 'template0'
        "#,
    )
    .fetch_one(pool)
    .await?;
    assert!(same, "the database differs from template0");
    pool.close().await;
    project.drop_copy(opened.database()).await?;
    project.purge().await?;
    Ok(())
}

/// The locale is part of the hash of the templates: a project with the key never reuses the
/// templates built without it (nor the other way round), and two locales do not share any.
#[test]
fn the_locale_changes_the_hash_of_every_template() -> TestResult {
    let tag = unique_tag();
    let hashes = |extra: &str| -> BoxResult<(String, String)> {
        let temp = TempProject::with_schema_tag(&tag, &[("library", LIBRARY)])?;
        temp.write_config(extra)?;
        let project = temp.open()?;
        let graph = project.graph();
        Ok((
            graph.root_hash().to_owned(),
            graph.node("library")?.hash.clone(),
        ))
    };
    let without = hashes("")?;
    let en_us = hashes("icu_locale = \"en-US\"\n")?;
    let fr_fr = hashes("icu_locale = \"fr-FR\"\n")?;
    assert_eq!(without, hashes("")?);
    assert_eq!(en_us, hashes("icu_locale = \"en-US\"\n")?);
    for (left, right) in [(&without, &en_us), (&without, &fr_fr), (&en_us, &fr_fr)] {
        assert_ne!(left.0, right.0, "root template");
        assert_ne!(left.1, right.1, "scenario template");
    }
    Ok(())
}

/// A malformed value is refused when the configuration is read.
#[test]
fn a_malformed_locale_is_refused_by_the_configuration() -> TestResult {
    let temp = TempProject::new(&[("library", LIBRARY)])?;
    temp.write_config("icu_locale = \"en_US.UTF-8\"\n")?;
    let Err(error) = Project::from_env(&temp.root) else {
        return Err("a malformed locale was accepted".into());
    };
    assert!(matches!(
        error,
        ScenarioError::InvalidSetting {
            key: "icu_locale",
            ..
        }
    ));
    Ok(())
}

/// A well-formed value the server does not know is refused with an error naming the key.
#[tokio::test]
async fn an_unknown_locale_is_refused_by_the_server() -> TestResult {
    let (_temp, project) = project("icu_locale = \"zz-ZZ\"\n")?;
    let Err(error) = project
        .open_scenario("library", Access::Mutable, None)
        .await
    else {
        return Err("an unknown locale was accepted".into());
    };
    assert!(
        matches!(error, ScenarioError::IcuLocaleRejected { .. }),
        "{error}"
    );
    assert!(
        error.to_string().contains("icu_locale = \"zz-ZZ\""),
        "{error}"
    );
    project.purge().await?;
    Ok(())
}
