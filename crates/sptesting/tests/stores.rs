//! S3 and Redis namespaces of scenarios, and the helpers of `sptesting.libsonnet`, on the
//! `library/assets` scenario of the fixture.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use sptesting::{
    Access, Project, S3Object, ScenarioContext, ScenarioError, ScenarioRefs, scenario,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn connect(
    ctx: &ScenarioContext,
    database: &str,
) -> redis::RedisResult<redis::aio::MultiplexedConnection> {
    redis::Client::open(ctx.redis_url(database))?
        .get_multiplexed_async_connection()
        .await
}

#[scenario("library/assets")]
async fn s3_objects_are_prefilled_from_the_scenario(ctx: ScenarioContext) -> TestResult {
    assert_eq!(
        ctx.s3().get("covers", "covers/earthsea.txt"),
        Some(S3Object {
            body: b"A Wizard of Earthsea".to_vec(),
            content_type: Some("text/plain".to_owned()),
        })
    );
    assert_eq!(
        ctx.s3()
            .get("covers", "covers/tombs.bin")
            .map(|object| object.body),
        Some(vec![0, 1, 2, 255])
    );
    assert_eq!(
        ctx.s3().list("covers", "covers/"),
        ["covers/earthsea.txt", "covers/tombs.bin"]
    );
    assert_eq!(ctx.s3().list("assets.example", ""), ["logo.svg"]);
    Ok(())
}

/// What the code under test writes through a clone of the store is visible to the assertions.
#[scenario("library/assets")]
async fn s3_writes_are_read_back_by_the_test(ctx: ScenarioContext) -> TestResult {
    let store = ctx.s3().clone();
    store.put("covers", "covers/new.txt", "New", Some("text/plain"));
    store.put("exports", "2026/03/report.csv", "a,b", None);
    assert!(store.delete("covers", "covers/tombs.bin"));
    assert_eq!(
        ctx.s3().list("covers", "covers/"),
        ["covers/earthsea.txt", "covers/new.txt"]
    );
    assert_eq!(ctx.s3().list("exports", "2026/"), ["2026/03/report.csv"]);
    assert_eq!(
        ctx.s3()
            .get("covers", "covers/new.txt")
            .map(|object| object.body),
        Some(b"New".to_vec())
    );
    Ok(())
}

/// Each test has its own store: the writes of the test above are not visible here, whatever
/// the order of the tests.
#[scenario("library/assets")]
async fn s3_stores_are_not_shared_between_tests(ctx: ScenarioContext) -> TestResult {
    assert_eq!(ctx.s3().get("covers", "covers/new.txt"), None);
    assert!(ctx.s3().get("covers", "covers/tombs.bin").is_some());
    assert!(ctx.s3().list("exports", "").is_empty());
    Ok(())
}

#[scenario("library/assets")]
async fn redis_entries_are_prefilled_with_their_types(ctx: ScenarioContext) -> TestResult {
    let mut cache = connect(&ctx, "cache").await?;
    let greeting: String = redis::cmd("GET")
        .arg("greeting")
        .query_async(&mut cache)
        .await?;
    assert_eq!(greeting, "hello");
    let ttl: i64 = redis::cmd("TTL")
        .arg("greeting")
        .query_async(&mut cache)
        .await?;
    assert!((3590..=3600).contains(&ttl), "ttl {ttl}");
    let no_ttl: i64 = redis::cmd("TTL")
        .arg("jobs")
        .query_async(&mut cache)
        .await?;
    assert_eq!(no_ttl, -1);
    let alice: BTreeMap<String, String> = redis::cmd("HGETALL")
        .arg("member:alice")
        .query_async(&mut cache)
        .await?;
    assert_eq!(
        alice,
        BTreeMap::from([
            ("name".to_owned(), "Alice".to_owned()),
            ("visits".to_owned(), "3".to_owned()),
        ])
    );
    let jobs: Vec<String> = redis::cmd("LRANGE")
        .arg("jobs")
        .arg(0)
        .arg(-1)
        .query_async(&mut cache)
        .await?;
    assert_eq!(jobs, ["first", "second"]);
    let tags: BTreeSet<String> = redis::cmd("SMEMBERS")
        .arg("tags")
        .query_async(&mut cache)
        .await?;
    assert_eq!(
        tags,
        BTreeSet::from(["fiction".to_owned(), "poetry".to_owned()])
    );

    // Each database of the scenario is a distinct logical database.
    assert_ne!(ctx.redis_url("cache"), ctx.redis_url("sessions"));
    let mut sessions = connect(&ctx, "sessions").await?;
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg("*")
        .query_async(&mut sessions)
        .await?;
    assert_eq!(keys, ["session:alice"]);
    let mut scratch = connect(&ctx, "scratch").await?;
    let size: i64 = redis::cmd("DBSIZE").query_async(&mut scratch).await?;
    assert_eq!(size, 0);
    Ok(())
}

#[scenario("library")]
async fn a_scenario_without_redis_has_no_redis_url(ctx: ScenarioContext) -> TestResult {
    let message = ctx
        .try_redis_url("cache")
        .err()
        .ok_or("expected an error")?
        .to_string();
    assert_eq!(
        message,
        "scenario `library` has no Redis database `cache`: declare it in the scenario, e.g. redis: { cache: {} }"
    );
    Ok(())
}

#[derive(ScenarioRefs)]
struct AssetKeys {
    #[scenario_ref("@s3.covers.earthsea")]
    earthsea: String,
    #[scenario_ref("@s3.assets.example.logo")]
    logo: String,
    #[scenario_ref("@redis.cache.alice")]
    alice: String,
    #[scenario_ref("@pg.members.dora")]
    dora: i32,
}

#[scenario("library/assets")]
async fn s3_and_redis_references_name_keys(ctx: ScenarioContext, keys: AssetKeys) -> TestResult {
    assert_eq!(keys.earthsea, "covers/earthsea.txt");
    assert_eq!(keys.logo, "logo.svg");
    assert_eq!(keys.alice, "member:alice");
    assert_eq!(ctx.id::<String>("@redis.sessions.alice"), "session:alice");
    assert!(ctx.s3().get("covers", &keys.earthsea).is_some());

    let unknown = ctx
        .try_id::<String>("@s3.covers.missing")
        .err()
        .ok_or("expected an error")?;
    assert!(
        matches!(&unknown, ScenarioError::UnknownReference { reference } if reference == "@s3.covers.missing"),
        "{unknown}"
    );
    let unconvertible = ctx
        .try_id::<i32>("@redis.cache.alice")
        .err()
        .ok_or("expected an error")?
        .to_string();
    assert_eq!(
        unconvertible,
        "`@redis.cache.alice` has id member:alice which does not convert to i32"
    );

    // Rows built by `m.pg`: a new row, and a row of the parent merged with new values.
    let first_name: String = sqlx::query_scalar("SELECT first_name FROM members WHERE id = $1")
        .bind(keys.dora)
        .fetch_one(ctx.db())
        .await?;
    assert_eq!(first_name, "Dora");
    let (first_name, email): (String, Option<String>) =
        sqlx::query_as("SELECT first_name, email FROM members WHERE id = $1")
            .bind(ctx.id::<i32>("@pg.members.alice"))
            .fetch_one(ctx.db())
            .await?;
    assert_eq!(first_name, "Alice");
    assert_eq!(email.as_deref(), Some("alice@assets.test"));
    Ok(())
}

/// Two tests running at the same time get distinct databases, and a database is empty again
/// once its test is over.
#[tokio::test]
async fn redis_databases_are_isolated_and_emptied() -> TestResult {
    let project = Project::from_env(Path::new(env!("CARGO_MANIFEST_DIR")))?;
    let urls = std::sync::Mutex::new(Vec::new());
    let write_and_read = |value: &'static str| {
        let urls = &urls;
        project.run(
            "library/assets",
            Access::ReadOnly,
            None,
            async move |ctx: ScenarioContext| -> TestResult {
                let url = ctx.redis_url("scratch");
                if let Ok(mut urls) = urls.lock() {
                    urls.push(url.clone());
                }
                let mut connection = redis::Client::open(url)?
                    .get_multiplexed_async_connection()
                    .await?;
                let () = redis::cmd("SET")
                    .arg("shared")
                    .arg(value)
                    .query_async(&mut connection)
                    .await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let read: String = redis::cmd("GET")
                    .arg("shared")
                    .query_async(&mut connection)
                    .await?;
                assert_eq!(read, value);
                Ok(())
            },
        )
    };
    futures::join!(write_and_read("first"), write_and_read("second"));

    let urls = urls.into_inner().map_err(|_| "poisoned")?;
    assert_eq!(urls.len(), 2);
    assert_ne!(urls[0], urls[1]);
    for url in urls {
        let mut connection = redis::Client::open(url)?
            .get_multiplexed_async_connection()
            .await?;
        let size: i64 = redis::cmd("DBSIZE").query_async(&mut connection).await?;
        assert_eq!(size, 0, "emptied after its test");
    }
    Ok(())
}

/// A `pg` value that references an S3 object is rejected with the form to write instead.
#[tokio::test]
async fn a_row_referencing_an_s3_object_is_rejected() -> TestResult {
    let temp = common::TempProject::new(&[(
        "bad",
        r#"{
  pg: { libraries: { a: { name: '@s3.covers.a' } } },
  s3: { covers: { a: { key: 'a.txt', body: '' } } },
}"#,
    )])?;
    let project = temp.open()?;
    let Err(error) = project.prepare(&["bad"]).await else {
        panic!("a reference to an S3 object in a row must be rejected");
    };
    let message = error.to_string();
    assert!(
        message.contains("\"@s3.covers.a\" names an S3 object, not a row"),
        "{message}"
    );
    assert!(message.contains("$.s3.<…>.key"), "{message}");
    project.purge().await?;
    Ok(())
}

/// An invalid `s3` or `redis` namespace fails the tests of its scenario, with the scenario.
#[tokio::test]
async fn an_invalid_store_namespace_fails_its_scenario() -> TestResult {
    let temp = common::TempProject::new(&[(
        "bad",
        "{ redis: { cache: { greeting: { key: 'greeting', value: 'a', list: ['b'] } } } }",
    )])?;
    let project = temp.open()?;
    let Err(error) = project.open_scenario("bad", Access::ReadOnly, None).await else {
        panic!("an entry with two values must be rejected");
    };
    assert_eq!(
        error.to_string(),
        "scenario `bad`: `@redis.cache.greeting` must have exactly one of `value`, `hash`, `list` and `set`"
    );
    project.purge().await?;
    Ok(())
}
