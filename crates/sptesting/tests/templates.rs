//! Template tree, selective rebuild, read-only role, `mut` copies, database sharing between
//! projects and housekeeping by last use, against the Postgres behind `DATABASE_URL`.

mod common;

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Instant;

use futures::FutureExt;
use futures::future::join_all;
use sptesting::__private::touch_templates;
use sptesting::{Access, NodeStatus, SCHEMA_LABEL, ScenarioContext, ScenarioError};
use sqlx::{AssertSqlSafe, Connection};

use common::{AGING, BoxResult, TempProject, age_usage, connect_admin, exists, unique_tag};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const T1: &str = r#"{
  pg: {
    libraries: { a: { name: 'A' } },
    members: { u1: { library_id: '@pg.libraries.a', first_name: 'U1' } },
  },
}"#;
const T2: &str = r#"(import '../t1.jsonnet') + {
  pg+: {
    members+: { u2: { library_id: '@pg.libraries.a', first_name: 'U2' } },
  },
}"#;
const T3: &str = r#"(import '../t1.jsonnet') + {
  pg+: {
    libraries+: { b: { name: 'B' } },
  },
}"#;
const T4: &str = r#"(import '../t2.jsonnet') + {
  pg+: {
    loans: { s: { lender_id: '@pg.members.u1', borrower_id: '@pg.members.u2', day: '2026-01-05' } },
  },
}"#;

fn tree() -> BoxResult<TempProject> {
    TempProject::new(&[("t1", T1), ("t1/t2", T2), ("t1/t3", T3), ("t1/t2/t4", T4)])
}

async fn count(pool: &sqlx::PgPool, table: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
        .fetch_one(pool)
        .await
}

#[tokio::test]
async fn tree_is_built_in_order_and_only_the_changed_subtree_is_rebuilt() -> TestResult {
    let temp = tree()?;
    let project = temp.open()?;
    let plan = project.prepare(&["t1/t2/t4", "t1/t3"]).await?;
    let labels: Vec<&str> = plan.entries.iter().map(|entry| entry.label()).collect();
    assert_eq!(labels, [SCHEMA_LABEL, "t1", "t1/t2", "t1/t3", "t1/t2/t4"]);
    assert!(
        plan.entries
            .iter()
            .all(|entry| entry.status == NodeStatus::ToBuild)
    );
    assert!(project.plan(&["t1/t2/t4", "t1/t3"]).await?.is_up_to_date());

    let scenario = project
        .open_scenario("t1/t2/t4", Access::ReadOnly, None)
        .await?;
    assert_eq!(count(scenario.db(), "members").await?, 2);
    assert_eq!(count(scenario.db(), "loans").await?, 1);
    scenario.db().close().await;

    let t1_template = project.template_database("t1")?;
    let t3_template = project.template_database("t1/t3")?;
    let old_t2 = project.template_database("t1/t2")?;
    let old_t4 = project.template_database("t1/t2/t4")?;

    temp.write_scenario(
        "t1/t2",
        r#"(import '../t1.jsonnet') + {
  pg+: {
    members+: {
      u2: { library_id: '@pg.libraries.a', first_name: 'U2' },
      u3: { library_id: '@pg.libraries.a', first_name: 'U3' },
    },
  },
}"#,
    )?;
    let project = temp.open()?;
    let plan = project.plan(&["t1/t2/t4", "t1/t3"]).await?;
    assert_eq!(plan.status_of(SCHEMA_LABEL), Some(NodeStatus::UpToDate));
    assert_eq!(plan.status_of("t1"), Some(NodeStatus::UpToDate));
    assert_eq!(plan.status_of("t1/t3"), Some(NodeStatus::UpToDate));
    assert_eq!(plan.status_of("t1/t2"), Some(NodeStatus::ToRebuild));
    assert_eq!(plan.status_of("t1/t2/t4"), Some(NodeStatus::ToRebuild));

    project.prepare(&["t1/t2/t4", "t1/t3"]).await?;
    let databases = project.databases().await?;
    assert!(databases.contains(&t1_template), "t1 kept");
    assert!(databases.contains(&t3_template), "t3 kept");
    // The old templates may belong to another worktree: only the housekeeping by last use
    // removes them.
    assert!(databases.contains(&old_t2), "previous t2 kept");
    assert!(databases.contains(&old_t4), "previous t4 kept");
    assert_ne!(project.template_database("t1/t2")?, old_t2);
    assert_eq!(project.template_database("t1")?, t1_template);

    let scenario = project
        .open_scenario("t1/t2/t4", Access::ReadOnly, None)
        .await?;
    assert_eq!(count(scenario.db(), "members").await?, 3);
    scenario.db().close().await;
    project.purge().await?;
    Ok(())
}

/// Changing a `.libsonnet` imported by a scenario rebuilds that scenario and its descendants,
/// without touching the scenarios that do not import it; a change that leaves the rows
/// untouched (formatting, unused helper) rebuilds nothing.
#[tokio::test]
async fn changing_an_imported_file_rebuilds_the_scenario_and_its_descendants() -> TestResult {
    let temp = TempProject::new(&[
        ("t1", T1),
        (
            "t1/t2",
            r#"local m = import '../templates.libsonnet';
(import '../t1.jsonnet') + { pg+: { members+: { u2: m.member('U2') } } }"#,
        ),
        ("t1/t2/t4", T4),
        ("t1/t3", T3),
    ])?;
    temp.write_file(
        "templates.libsonnet",
        "{ member(name):: { library_id: '@pg.libraries.a', first_name: name } }",
    )?;
    let project = temp.open()?;
    project.prepare(&["t1/t2/t4", "t1/t3"]).await?;

    temp.write_file(
        "templates.libsonnet",
        "{
  member(name):: { library_id: '@pg.libraries.a', first_name: name },
  unused(x):: x,
}",
    )?;
    assert!(
        temp.open()?
            .plan(&["t1/t2/t4", "t1/t3"])
            .await?
            .is_up_to_date(),
        "same rows, nothing to rebuild"
    );

    temp.write_file(
        "templates.libsonnet",
        "{ member(name):: { library_id: '@pg.libraries.a', first_name: name + ' (template)' } }",
    )?;
    let project = temp.open()?;
    let plan = project.plan(&["t1/t2/t4", "t1/t3"]).await?;
    assert_eq!(plan.status_of("t1"), Some(NodeStatus::UpToDate));
    assert_eq!(plan.status_of("t1/t3"), Some(NodeStatus::UpToDate));
    assert_eq!(plan.status_of("t1/t2"), Some(NodeStatus::ToRebuild));
    assert_eq!(plan.status_of("t1/t2/t4"), Some(NodeStatus::ToRebuild));

    let scenario = project
        .open_scenario("t1/t2/t4", Access::ReadOnly, None)
        .await?;
    let name: String =
        sqlx::query_scalar("SELECT first_name FROM members WHERE first_name <> 'U1'")
            .fetch_one(scenario.db())
            .await?;
    assert_eq!(name, "U2 (template)");
    scenario.db().close().await;
    project.purge().await?;
    Ok(())
}

/// Triggers fire at load time, including in a self-referencing table (the column that closes
/// the cycle is written afterwards).
#[tokio::test]
async fn triggers_run_when_a_self_referencing_table_is_loaded() -> TestResult {
    let temp = TempProject::new(&[(
        "categories",
        r#"{
  pg: {
    categories: {
      arts: { name: 'Arts' },
      music: { name: 'Music', parent_id: '@pg.categories.arts' },
    },
  },
}"#,
    )])?;
    let project = temp.open()?;
    let scenario = project
        .open_scenario("categories", Access::ReadOnly, None)
        .await?;
    let rows: Vec<(String, Option<String>, Option<i32>)> =
        sqlx::query_as("SELECT name, label, parent_id FROM categories ORDER BY name")
            .fetch_all(scenario.db())
            .await?;
    assert_eq!(
        rows,
        vec![
            ("Arts".to_owned(), Some("category Arts".to_owned()), None),
            (
                "Music".to_owned(),
                Some("category Music".to_owned()),
                Some(scenario.id::<i32>("@pg.categories.arts"))
            ),
        ]
    );
    scenario.db().close().await;
    project.purge().await?;
    Ok(())
}

/// Cycle closed by a NOT NULL foreign key (`books.author_id`): the table is loaded in
/// `replica` mode then its foreign keys are checked; a scenario that violates them is rejected.
#[tokio::test]
async fn a_cycle_closed_by_a_not_null_key_is_loaded_then_checked() -> TestResult {
    let temp = TempProject::new(&[
        (
            "shelf",
            r#"{
  pg: {
    authors: { alice: { name: 'Alice', favorite_book_id: '@pg.books.window' } },
    books: { window: { title: 'Window', author_id: '@pg.authors.alice' } },
  },
}"#,
        ),
        (
            "orphan",
            r#"{
  pg: {
    authors: { bob: { name: 'Bob' } },
    books: { hallway: { title: 'Hallway', author_id: 999999 } },
  },
}"#,
        ),
    ])?;
    let project = temp.open()?;
    let scenario = project
        .open_scenario("shelf", Access::ReadOnly, None)
        .await?;
    let (author, favorite): (i32, Option<i32>) = sqlx::query_as(
        "SELECT b.author_id, a.favorite_book_id FROM books b JOIN authors a ON a.id = b.author_id",
    )
    .fetch_one(scenario.db())
    .await?;
    assert_eq!(author, scenario.id::<i32>("@pg.authors.alice"));
    assert_eq!(favorite, Some(scenario.id::<i32>("@pg.books.window")));
    scenario.db().close().await;

    let Err(error) = project.prepare(&["orphan"]).await else {
        panic!("a dangling author must be rejected");
    };
    assert!(
        matches!(&error, ScenarioError::ForeignKeyViolation { table, .. } if table == "books"),
        "{error}"
    );
    project.purge().await?;
    Ok(())
}

/// Two housekeeping runs started at the same time on the same abandoned `mut` copy both
/// succeed, like dropping a copy that is already gone.
#[tokio::test]
async fn concurrent_housekeeping_tolerates_an_already_dropped_copy() -> TestResult {
    let temp = TempProject::new(&[("t1", T1)])?;
    let first = temp.open()?;
    let second = temp.open()?;
    first.prepare(&["t1"]).await?;
    let mut admin = connect_admin().await?;
    for attempt in 0..5 {
        let abandoned = format!("sptesting_m_1000_{}_{attempt}", std::process::id());
        sqlx::raw_sql(AssertSqlSafe(format!("CREATE DATABASE \"{abandoned}\"")))
            .execute(&mut admin)
            .await?;
        let (left, right) = tokio::join!(first.remove_unused(), second.remove_unused());
        left?;
        right?;
        assert!(!exists(&abandoned).await?, "{abandoned} dropped");
        first.drop_copy(&abandoned).await?;
    }
    admin.close().await?;
    first.purge().await?;
    Ok(())
}

/// Two projects (worktrees) with the same schema and scenarios share their templates and their
/// read copies: the second one builds nothing.
#[tokio::test]
async fn projects_with_the_same_content_share_their_databases() -> TestResult {
    let tag = unique_tag();
    let first = TempProject::with_schema_tag(&tag, &[("t1", T1), ("t1/t2", T2)])?;
    let second = TempProject::with_schema_tag(&tag, &[("t1", T1), ("t1/t2", T2)])?;
    assert_ne!(first.root, second.root);
    let (first, second) = (first.open()?, second.open()?);

    let built = first.prepare(&["t1/t2"]).await?;
    assert!(
        built
            .entries
            .iter()
            .all(|entry| entry.status == NodeStatus::ToBuild)
    );
    assert!(
        second.plan(&["t1/t2"]).await?.is_up_to_date(),
        "the second project reuses the templates of the first"
    );
    assert_eq!(
        first.template_database("t1/t2")?,
        second.template_database("t1/t2")?
    );

    let left = first.open_scenario("t1/t2", Access::ReadOnly, None).await?;
    let right = second
        .open_scenario("t1/t2", Access::ReadOnly, None)
        .await?;
    assert_eq!(left.database(), right.database(), "one shared read copy");
    assert_eq!(count(right.db(), "members").await?, 2);
    left.db().close().await;
    right.db().close().await;
    first.purge().await?;
    second.purge().await?;
    Ok(())
}

/// The housekeeping of one project does not remove the current databases of another project,
/// even when they are absent from its own graph.
#[tokio::test]
async fn housekeeping_keeps_the_current_databases_of_another_project() -> TestResult {
    let tag = unique_tag();
    let first = TempProject::with_schema_tag(&tag, &[("t1", T1), ("t1/t2", T2)])?;
    let second = TempProject::with_schema_tag(&tag, &[("t1", T1), ("t1/t2", T3)])?;
    let (first, second) = (first.open()?, second.open()?);

    let scenario = first.open_scenario("t1/t2", Access::ReadOnly, None).await?;
    let first_template = first.template_database("t1/t2")?;
    let first_copy = scenario.database().to_owned();
    scenario.db().close().await;
    second.prepare(&["t1/t2"]).await?;
    let second_template = second.template_database("t1/t2")?;
    assert_ne!(
        first_template, second_template,
        "different content, different names"
    );

    second.remove_unused().await?;
    for database in [&first_template, &first_copy, &second_template] {
        assert!(exists(database).await?, "{database} kept");
    }
    first.purge().await?;
    second.purge().await?;
    Ok(())
}

/// The scenario `t1/t3` as it is after a change: the templates built for the former content are
/// stale.
const T3_CHANGED: &str = r#"(import '../t1.jsonnet') + {
  pg+: {
    libraries+: { c: { name: 'C' } },
  },
}"#;

/// Housekeeping removes the stale templates and read copies unused for more than `retention`,
/// but not the ancestor of a recently opened scenario, nor the templates the project has today,
/// opened or not. The tests that age databases take turns (`AGING`) and use a retention of 2 hours
/// with ages of 3 hours: the housekeeping of the other tests, running at the same time on the same
/// server with the default retention of 24 hours, does not touch these databases.
#[tokio::test]
async fn unused_databases_are_dropped_after_the_retention_but_not_the_ancestors_of_a_used_one()
-> TestResult {
    let _turn = AGING.lock().await;
    let temp = tree()?;
    temp.write_config("retention = \"2h\"\n")?;
    let project = temp.open()?;
    assert_eq!(
        project.config().retention,
        std::time::Duration::from_secs(7_200)
    );
    project.prepare(&["t1/t2/t4", "t1/t3"]).await?;
    let t3 = project
        .open_scenario("t1/t3", Access::ReadOnly, None)
        .await?;
    let t3_copy = t3.database().to_owned();
    t3.db().close().await;
    let (t1, t2, t3, t4) = (
        project.template_database("t1")?,
        project.template_database("t1/t2")?,
        project.template_database("t1/t3")?,
        project.template_database("t1/t2/t4")?,
    );
    for database in [&t1, &t2, &t3, &t3_copy] {
        age_usage(database, 3).await?;
    }
    age_usage(&t4, 3).await?;

    // New process (new project) on the scenarios as they are now: `t1/t3` changed, so its
    // templates are stale. Opening t2 dates t1 and t2 before the housekeeping.
    temp.write_scenario("t1/t3", T3_CHANGED)?;
    let user = temp.open()?;
    let scenario = user.open_scenario("t1/t2", Access::Mutable, None).await?;
    scenario.db().close().await;
    user.drop_copy(scenario.database()).await?;
    assert!(exists(&t1).await?, "ancestor of a used scenario kept");
    assert!(exists(&t2).await?, "used scenario kept");
    assert!(
        exists(&t4).await?,
        "current template of a scenario not opened yet, kept past the retention"
    );
    assert!(!exists(&t3).await?, "unused stale template dropped");
    assert!(!exists(&t3_copy).await?, "unused stale read copy dropped");
    user.purge().await?;
    Ok(())
}

/// The retention spares the current templates and read copies; the size cap does not.
#[tokio::test]
async fn the_size_cap_applies_to_current_databases_but_the_retention_does_not() -> TestResult {
    let _turn = AGING.lock().await;
    let temp = tree()?;
    temp.write_config("retention = \"2h\"\n")?;
    let project = temp.open()?;
    let scenario = project
        .open_scenario("t1/t3", Access::ReadOnly, None)
        .await?;
    scenario.db().close().await;
    let (template, copy) = (
        project.template_database("t1/t3")?,
        scenario.database().to_owned(),
    );
    age_usage(&template, 3).await?;
    age_usage(&copy, 3).await?;
    project.remove_unused().await?;
    assert!(
        exists(&template).await?,
        "current template kept by the retention"
    );
    assert!(
        exists(&copy).await?,
        "current read copy kept by the retention"
    );

    // Only databases idle for more than `min_age` can be dropped by the cap: the other tests'
    // databases, younger than that, are out of its reach.
    temp.write_config("retention = \"2h\"\nmax_cache_size = \"1KB\"\nmin_age = \"2h\"\n")?;
    let capped = temp.open()?;
    capped.remove_unused().await?;
    assert!(!exists(&copy).await?, "the size cap drops the read copy");
    assert!(!exists(&template).await?, "the size cap drops the template");
    capped.purge().await?;
    Ok(())
}

/// Invalid or contradictory retention settings are rejected, and the deprecated `retention_days`
/// still works.
#[test]
fn retention_settings_are_validated() -> TestResult {
    let temp = TempProject::new(&[("t1", T1)])?;
    let open = |extra: &str| -> BoxResult<Result<std::time::Duration, ScenarioError>> {
        temp.write_config(extra)?;
        Ok(
            sptesting::Project::open(&temp.root, "postgres://localhost/postgres")
                .map(|project| project.config().retention),
        )
    };
    for invalid in [
        "retention = \"0h\"\n",
        "retention = \"24\"\n",
        "retention_days = 0\n",
    ] {
        assert!(
            matches!(open(invalid)?, Err(ScenarioError::InvalidSetting { .. })),
            "{invalid}"
        );
    }
    assert!(matches!(
        open("retention = \"2d\"\nretention_days = 2\n")?,
        Err(ScenarioError::ConflictingRetention { .. })
    ));
    assert_eq!(
        open("retention_days = 2\n")??,
        std::time::Duration::from_secs(172_800)
    );
    assert_eq!(
        open("retention = \"36h\"\n")??,
        std::time::Duration::from_secs(129_600)
    );
    assert_eq!(open("")??, std::time::Duration::from_secs(86_400));
    for invalid in ["min_age = \"soon\"\n", "max_cache_size = \"4\"\n"] {
        assert!(
            matches!(open(invalid)?, Err(ScenarioError::InvalidSetting { .. })),
            "{invalid}"
        );
    }
    Ok(())
}

/// An expired database with an open connection is not removed, its idle sibling is.
#[tokio::test]
async fn an_expired_database_with_a_connection_is_kept() -> TestResult {
    let _turn = AGING.lock().await;
    let temp = tree()?;
    temp.write_config("retention = \"2h\"\n")?;
    let project = temp.open()?;
    let scenario = project
        .open_scenario("t1/t3", Access::ReadOnly, None)
        .await?;
    let copy = scenario.database().to_owned();
    let template = project.template_database("t1/t3")?;
    age_usage(&copy, 3).await?;
    age_usage(&template, 3).await?;
    // Stale databases: the scenario changed since they were built.
    temp.write_scenario("t1/t3", T3_CHANGED)?;
    let project = temp.open()?;
    project.remove_unused().await?;
    assert!(exists(&copy).await?, "connected read copy kept");
    assert!(!exists(&template).await?, "idle expired template dropped");
    scenario.db().close().await;
    project.purge().await?;
    Ok(())
}

#[tokio::test]
async fn ids_are_stable_when_a_row_is_added_to_the_parent() -> TestResult {
    let temp = tree()?;
    let project = temp.open()?;
    let scenario = project
        .open_scenario("t1/t2", Access::ReadOnly, None)
        .await?;
    let u1: i32 = scenario.id("@pg.members.u1");
    let stored: i32 = sqlx::query_scalar("SELECT id FROM members WHERE first_name = 'U1'")
        .fetch_one(scenario.db())
        .await?;
    assert_eq!(stored, u1);
    scenario.db().close().await;

    temp.write_scenario(
        "t1",
        r#"{
  pg: {
    libraries: { a: { name: 'A' }, aa: { name: 'AA' } },
    members: {
      a0: { library_id: '@pg.libraries.aa', first_name: 'A0' },
      u1: { library_id: '@pg.libraries.a', first_name: 'U1' },
    },
  },
}"#,
    )?;
    let project = temp.open()?;
    let scenario = project
        .open_scenario("t1/t2", Access::ReadOnly, None)
        .await?;
    let stored_after: i32 = sqlx::query_scalar("SELECT id FROM members WHERE first_name = 'U1'")
        .fetch_one(scenario.db())
        .await?;
    assert_eq!(
        stored_after, u1,
        "adding rows to the parent must not move existing ids"
    );
    assert_eq!(scenario.id::<i32>("@pg.members.u1"), u1);
    assert_eq!(count(scenario.db(), "members").await?, 3);
    scenario.db().close().await;
    project.purge().await?;
    Ok(())
}

#[tokio::test]
async fn read_only_role_can_only_select() -> TestResult {
    let temp = tree()?;
    let project = temp.open()?;
    let scenario = project.open_scenario("t1", Access::ReadOnly, None).await?;
    let user: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(scenario.db())
        .await?;
    assert_eq!(user, sptesting::READER_ROLE);
    assert_eq!(count(scenario.db(), "members").await?, 1);

    let library_id: i32 = scenario.id("@pg.libraries.a");
    let forbidden = [
        format!("INSERT INTO members (library_id, first_name) VALUES ({library_id}, 'X')"),
        "UPDATE members SET first_name = 'X'".to_owned(),
        "DELETE FROM loans".to_owned(),
        "SELECT nextval('members_id_seq')".to_owned(),
        "CREATE TEMP TABLE scratch (id integer)".to_owned(),
        "CREATE TABLE scratch (id integer)".to_owned(),
    ];
    for statement in forbidden {
        let Err(error) = sqlx::query(AssertSqlSafe(statement.clone()))
            .execute(scenario.db())
            .await
        else {
            panic!("`{statement}` must be rejected for the read-only role");
        };
        assert!(
            error.to_string().contains("permission denied"),
            "{statement}: {error}"
        );
    }
    scenario.db().close().await;
    project.purge().await?;
    Ok(())
}

#[tokio::test]
async fn read_only_write_failure_suggests_mut() -> TestResult {
    let temp = tree()?;
    let project = temp.open()?;
    let outcome = AssertUnwindSafe(project.run("t1", Access::ReadOnly, None, |ctx| async move {
        sqlx::query("DELETE FROM loans").execute(ctx.db()).await?;
        Ok::<(), sqlx::Error>(())
    }))
    .catch_unwind()
    .await;
    let Err(payload) = outcome else {
        panic!("the write must fail");
    };
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .ok_or("the panic payload should be a string")?;
    assert!(message.contains("permission denied"), "{message}");
    assert!(message.contains("add `mut`"), "{message}");
    project.purge().await?;
    Ok(())
}

/// Writes to a `mut` copy, then panics.
async fn write_then_panic(ctx: ScenarioContext) -> TestResult {
    let library_id: i32 = ctx.id("@pg.libraries.a");
    // Sequence realigned: an insertion without an id does not collide with generated ids.
    sqlx::query("INSERT INTO members (library_id, first_name) VALUES ($1, 'New')")
        .bind(library_id)
        .execute(ctx.db())
        .await?;
    assert_eq!(count(ctx.db(), "members").await?, 3);
    panic!("boom");
}

#[tokio::test]
async fn mut_copy_is_writable_and_dropped_even_after_a_panic() -> TestResult {
    let temp = tree()?;
    let project = temp.open()?;
    let outcome = AssertUnwindSafe(project.run("t1/t2", Access::Mutable, None, write_then_panic))
        .catch_unwind()
        .await;
    assert!(outcome.is_err());
    let leftovers: Vec<String> = project
        .databases()
        .await?
        .into_iter()
        .filter(|name| name.contains("_m_"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Concurrent copies from the same template.
    let scenarios =
        join_all((0..6).map(|_| project.open_scenario("t1/t2", Access::Mutable, None))).await;
    let mut names = Vec::new();
    for scenario in scenarios {
        let scenario = scenario?;
        assert_eq!(count(scenario.db(), "members").await?, 2);
        scenario.db().close().await;
        names.push(scenario.database().to_owned());
    }
    for name in names {
        project.drop_copy(&name).await?;
    }
    project.purge().await?;
    Ok(())
}

#[tokio::test]
async fn mapping_errors_name_the_scenario() -> TestResult {
    let temp = TempProject::new(&[("bad", "{ pg: { members: { u: { frist_name: 'X' } } } }")])?;
    let project = temp.open()?;
    let Err(error) = project.prepare(&["bad"]).await else {
        panic!("an invalid scenario must be rejected");
    };
    let message = error.to_string();
    assert!(message.contains("scenario `bad`"), "{message}");
    assert!(message.contains("did you mean `first_name`"), "{message}");
    project.purge().await?;
    Ok(())
}

/// A key at the root that is not a namespace (the former flat format) is rejected when the
/// project is opened, with the key and the path of the scenario.
#[test]
fn a_table_at_the_root_of_a_scenario_is_rejected() -> TestResult {
    let temp = TempProject::new(&[("flat", "{ members: { u: { first_name: 'X' } } }")])?;
    let Err(error) = sptesting::Project::from_env(&temp.root) else {
        panic!("a scenario in the flat format must be rejected");
    };
    assert!(
        matches!(&error, ScenarioError::UnknownNamespace { key, .. } if key == "members"),
        "{error}"
    );
    let message = error.to_string();
    assert!(message.contains("flat.jsonnet"), "{message}");
    assert!(message.contains("`members`"), "{message}");
    Ok(())
}

/// The `s3` and `redis` namespaces do not live in Postgres: changing them rebuilds no template,
/// and a test sees the new objects and entries.
#[tokio::test]
async fn changing_s3_or_redis_data_rebuilds_nothing() -> TestResult {
    let scenario = |body: &str, value: &str| {
        format!(
            r#"{{
  pg: {{ libraries: {{ a: {{ name: 'A' }} }} }},
  s3: {{ covers: {{ a: {{ key: 'covers/a.txt', body: '{body}' }} }} }},
  redis: {{ cache: {{ greeting: {{ key: 'greeting', value: '{value}' }} }} }},
}}"#
        )
    };
    let temp = TempProject::new(&[("stores", &scenario("first", "hello"))])?;
    let project = temp.open()?;
    project.prepare(&["stores"]).await?;
    let template = project.template_database("stores")?;

    temp.write_scenario("stores", &scenario("second", "bonjour"))?;
    let project = temp.open()?;
    assert!(project.plan(&["stores"]).await?.is_up_to_date());
    assert_eq!(project.template_database("stores")?, template);
    let opened = project
        .open_scenario("stores", Access::ReadOnly, None)
        .await?;
    let cover = opened.s3().get("covers", "covers/a.txt").ok_or("object")?;
    assert_eq!(cover.body, b"second");
    let client = redis::Client::open(opened.redis_url("cache"))?;
    let mut connection = client.get_multiplexed_async_connection().await?;
    let greeting: String = redis::cmd("GET")
        .arg("greeting")
        .query_async(&mut connection)
        .await?;
    assert_eq!(greeting, "bonjour");
    opened.db().close().await;
    project.purge().await?;
    Ok(())
}

/// A scenario without `pg` is an empty scenario; a `pg` that is not an object is
/// rejected.
#[tokio::test]
async fn the_pg_namespace_is_optional_but_must_be_an_object() -> TestResult {
    let temp = TempProject::new(&[("empty", "{}")])?;
    let project = temp.open()?;
    project.prepare(&["empty"]).await?;
    project.purge().await?;

    let temp = TempProject::new(&[("list", "{ pg: [] }")])?;
    let Err(error) = sptesting::Project::from_env(&temp.root) else {
        panic!("a `pg` list must be rejected");
    };
    assert!(
        matches!(error, ScenarioError::PgNotObject { .. }),
        "{error}"
    );
    Ok(())
}

/// Benchmark of `CREATE DATABASE ... TEMPLATE` for each copy strategy. Run with
/// `cargo test -p sptesting --test templates -- --ignored --nocapture copy_time`.
#[tokio::test]
#[ignore = "benchmark"]
async fn copy_time() -> TestResult {
    let temp = TempProject::new(&[("t1", T1)])?;
    let project = temp.open()?;
    project.prepare(&["t1"]).await?;
    let template = project.template_database("t1")?;
    let mut admin = connect_admin().await?;
    for strategy in ["WAL_LOG", "FILE_COPY"] {
        let runs = 10u32;
        let mut total = 0.0;
        for run in 0..runs {
            let name = format!("{template}_bench_{run}");
            let started = Instant::now();
            sqlx::raw_sql(AssertSqlSafe(format!(
                "CREATE DATABASE \"{name}\" TEMPLATE \"{template}\" STRATEGY {strategy}"
            )))
            .execute(&mut admin)
            .await?;
            total += started.elapsed().as_secs_f64();
            sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE \"{name}\"")))
                .execute(&mut admin)
                .await?;
        }
        println!(
            "{strategy}: {:.1} ms per CREATE DATABASE ... TEMPLATE ({runs} runs)",
            total * 1000.0 / f64::from(runs)
        );
    }
    admin.close().await?;
    project.purge().await?;
    Ok(())
}

const TASKS: usize = 24;
const HASHES: usize = 60;
const ROUNDS: usize = 10;

/// Overlapping sets of hashes, listed in opposite orders by the tasks: without a global
/// order of the row locks, two concurrent upserts deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_touches_of_overlapping_sets_do_not_deadlock() -> TestResult {
    let temp = TempProject::new(&[])?;
    let project = Arc::new(temp.open()?);
    let tag = unique_tag();
    for round in 0..ROUNDS {
        // Fresh hashes each round: the concurrent upserts insert the same new rows.
        let hashes: Vec<String> = (0..HASHES)
            .map(|i| format!("touch{tag}_{round}_{i:04}"))
            .collect();
        let tasks = (0..TASKS).map(|task| {
            let project = project.clone();
            let mut set = hashes.clone();
            if task % 2 == 0 {
                set.reverse();
            }
            // Rotates the start so that the sets overlap without being equal.
            set.rotate_left((task + round) % HASHES);
            async move { touch_templates(&project, &set).await }
        });
        for result in join_all(tasks).await {
            result?;
        }
    }
    Ok(())
}

/// Drops the templates of scenarios as another process's cleanup would.
async fn drop_databases(databases: &[String]) -> BoxResult<()> {
    let mut admin = connect_admin().await?;
    for database in databases {
        sqlx::raw_sql(AssertSqlSafe(format!(
            "ALTER DATABASE \"{database}\" IS_TEMPLATE false"
        )))
        .execute(&mut admin)
        .await
        .ok();
        sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE \"{database}\"")))
            .execute(&mut admin)
            .await?;
    }
    admin.close().await?;
    Ok(())
}

/// A template dropped since the previous `prepare` of the process is built again by the next
/// one, whichever template it is.
#[tokio::test]
async fn prepare_rebuilds_the_templates_dropped_since_the_previous_call() -> TestResult {
    let temp = tree()?;
    let project = temp.open()?;
    project.prepare(&["t1/t2"]).await?;
    let (parent, child) = (
        project.template_database("t1")?,
        project.template_database("t1/t2")?,
    );

    drop_databases(std::slice::from_ref(&child)).await?;
    assert!(!exists(&child).await?);
    project.prepare(&["t1/t2"]).await?;
    assert!(exists(&child).await?, "the dropped template is built again");

    drop_databases(std::slice::from_ref(&parent)).await?;
    let plan = project.prepare(&["t1/t2"]).await?;
    assert!(!plan.is_up_to_date());
    assert!(exists(&parent).await?, "the dropped parent is built again");
    assert!(project.plan(&["t1/t2"]).await?.is_up_to_date());
    let scenario = project
        .open_scenario("t1/t2", Access::ReadOnly, None)
        .await?;
    assert_eq!(count(scenario.db(), "members").await?, 2);
    scenario.db().close().await;
    project.purge().await?;
    Ok(())
}

/// Moving a scenario without changing its content rebuilds nothing.
#[tokio::test]
async fn renaming_a_scenario_does_not_rebuild_it() -> TestResult {
    let temp = TempProject::new(&[("t1", T1), ("t1/t2", T2)])?;
    let project = temp.open()?;
    project.prepare(&["t1/t2"]).await?;
    let template = project.template_database("t1/t2")?;

    std::fs::rename(
        temp.root.join("scenarios/t1/t2.jsonnet"),
        temp.root.join("scenarios/t1/renamed.jsonnet"),
    )?;
    let renamed = temp.open()?;
    assert!(renamed.plan(&["t1/renamed"]).await?.is_up_to_date());
    assert_eq!(renamed.template_database("t1/renamed")?, template);
    project.purge().await?;
    Ok(())
}

/// Two scenarios with the same content under the same parent share their template and their
/// read copy, and each still opens on its own.
#[tokio::test]
async fn identical_scenarios_share_their_template() -> TestResult {
    let temp = TempProject::new(&[("t1", T1), ("t1/a", T2), ("t1/b", T2)])?;
    let project = temp.open()?;
    assert_eq!(
        project.template_database("t1/a")?,
        project.template_database("t1/b")?
    );
    project.prepare(&["t1/a", "t1/b"]).await?;
    assert!(project.plan(&["t1/a", "t1/b"]).await?.is_up_to_date());

    let left = project
        .open_scenario("t1/a", Access::ReadOnly, None)
        .await?;
    let right = project
        .open_scenario("t1/b", Access::ReadOnly, None)
        .await?;
    assert_eq!(left.database(), right.database());
    assert_eq!(count(right.db(), "members").await?, 2);
    left.db().close().await;
    right.db().close().await;
    let writable = project.open_scenario("t1/b", Access::Mutable, None).await?;
    assert_eq!(count(writable.db(), "members").await?, 2);
    let database = writable.database().to_owned();
    writable.db().close().await;
    project.drop_copy(&database).await?;
    project.purge().await?;
    Ok(())
}

/// `build_concurrency = 0` is rejected.
#[test]
fn a_zero_build_concurrency_is_rejected() -> TestResult {
    let temp = TempProject::new(&[("t1", T1)])?;
    temp.write_config("build_concurrency = 0\n")?;
    let Err(error) = sptesting::Project::open(&temp.root, "postgres://localhost/postgres") else {
        panic!("a zero build concurrency must be rejected");
    };
    assert!(
        matches!(error, ScenarioError::InvalidBuildConcurrency { .. }),
        "{error}"
    );
    Ok(())
}

/// A template removed by another process's cleanup after this process prepared it is rebuilt
/// when a test opens the scenario, for a `mut` copy as for a read copy.
#[tokio::test]
async fn a_template_dropped_after_the_preparation_is_rebuilt_on_open() -> TestResult {
    let temp = tree()?;
    let project = temp.open()?;
    project.prepare(&["t1/t2"]).await?;
    let first = project
        .open_scenario("t1/t2", Access::ReadOnly, None)
        .await?;
    first.db().close().await;
    let read_copy = first.database().to_owned();

    // Another process's cleanup: the template of the scenario and its parent, and the read copy.
    let mut admin = connect_admin().await?;
    for database in [
        project.template_database("t1/t2")?,
        project.template_database("t1")?,
        read_copy.clone(),
    ] {
        sqlx::raw_sql(AssertSqlSafe(format!(
            "ALTER DATABASE \"{database}\" IS_TEMPLATE false"
        )))
        .execute(&mut admin)
        .await
        .ok();
        sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE \"{database}\"")))
            .execute(&mut admin)
            .await?;
    }
    admin.close().await?;

    let writable = project
        .open_scenario("t1/t2", Access::Mutable, None)
        .await?;
    assert_eq!(count(writable.db(), "members").await?, 2);
    let database = writable.database().to_owned();
    writable.db().close().await;
    project.drop_copy(&database).await?;

    let read = project
        .open_scenario("t1/t2", Access::ReadOnly, None)
        .await?;
    assert_eq!(count(read.db(), "members").await?, 2);
    read.db().close().await;
    project.purge().await?;
    Ok(())
}
