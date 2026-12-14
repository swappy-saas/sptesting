//! Templates built on demand: a test builds only its own scenario and its ancestors, tests that
//! need different templates build them at the same time, and a template several tests (or
//! processes) need is built once.
//!
//! The server-side build lock of a hash is taken by the test to hold a build in place: a build
//! that waits for it is observable in `pg_locks` without depending on any timing.

mod common;

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use sptesting::__private::build_templates;
use sptesting::{Access, Project, ScenarioError};
use sqlx::Connection;

use common::{
    BoxResult, TempProject, build_lock_waiters, exists, hold_build_lock,
    wait_for_build_lock_waiters,
};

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
    members+: { u3: { library_id: '@pg.libraries.a', first_name: 'U3' } },
  },
}"#;

/// `t1` → `t1/t2` → `t1/t2/t4`, and `t1` → `t1/t3`.
fn tree(config: &str) -> BoxResult<TempProject> {
    let temp = TempProject::new(&[("t1", T1), ("t1/t2", T2), ("t1/t3", T3), ("t1/t2/t4", T4)])?;
    temp.write_config(config)?;
    Ok(temp)
}

/// Opens a scenario for reading and returns the number of members it holds.
async fn members(project: &Project, scenario: &str) -> Result<i64, Box<dyn std::error::Error>> {
    let opened = project
        .open_scenario(scenario, Access::ReadOnly, None)
        .await?;
    let members = sqlx::query_scalar("SELECT count(*) FROM members")
        .fetch_one(opened.db())
        .await?;
    opened.db().close().await;
    Ok(members)
}

/// Spawns the build of the templates of a scenario in the background.
fn build_in_background(
    project: &Arc<Project>,
    scenario: &'static str,
) -> tokio::task::JoinHandle<Result<(), String>> {
    let project = project.clone();
    tokio::spawn(async move {
        build_templates(&project, scenario)
            .await
            .map_err(|error| error.to_string())
    })
}

#[tokio::test]
async fn opening_a_scenario_builds_only_its_own_templates() -> BoxResult<()> {
    let temp = tree("")?;
    let project = temp.open()?;
    assert_eq!(members(&project, "t1/t3").await?, 1);
    assert!(exists(&project.template_database("t1")?).await?);
    assert!(exists(&project.template_database("t1/t3")?).await?);
    assert!(!exists(&project.template_database("t1/t2")?).await?);
    assert!(!exists(&project.template_database("t1/t2/t4")?).await?);

    assert_eq!(members(&project, "t1/t2/t4").await?, 3);
    assert!(exists(&project.template_database("t1/t2")?).await?);
    assert!(exists(&project.template_database("t1/t2/t4")?).await?);
    project.purge().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sibling_branches_are_built_at_the_same_time() -> BoxResult<()> {
    let temp = tree("build_concurrency = 2\n")?;
    let project = Arc::new(temp.open()?);
    project.prepare(&["t1"]).await?;

    // The build of `t1/t2` is held at its lock: it must not keep `t1/t3` from being built.
    let held = project.graph().node("t1/t2")?.hash.clone();
    let lock = hold_build_lock(&held).await?;
    let slow = build_in_background(&project, "t1/t2");
    wait_for_build_lock_waiters(&held, 1).await?;

    let sibling = tokio::time::timeout(Duration::from_secs(60), members(&project, "t1/t3")).await;
    assert_eq!(sibling??, 1);
    assert!(!slow.is_finished(), "t1/t2 is still waiting for its lock");

    lock.close().await?;
    slow.await??;
    assert_eq!(members(&project, "t1/t2").await?, 2);
    project.purge().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_template_several_tests_need_is_built_by_one_of_them() -> BoxResult<()> {
    let temp = tree("build_concurrency = 4\n")?;
    let project = Arc::new(temp.open()?);
    project.prepare(&["t1"]).await?;

    let held = project.graph().node("t1/t2")?.hash.clone();
    let lock = hold_build_lock(&held).await?;
    let tests = [
        build_in_background(&project, "t1/t2"),
        build_in_background(&project, "t1/t2"),
        build_in_background(&project, "t1/t2/t4"),
        build_in_background(&project, "t1/t2/t4"),
        build_in_background(&project, "t1/t2"),
    ];
    wait_for_build_lock_waiters(&held, 1).await?;
    // Let the other tests reach the point where they would take the lock too.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        build_lock_waiters(&held).await?,
        1,
        "only one test builds the shared template; the others wait for it"
    );

    lock.close().await?;
    for built in join_all(tests).await {
        built??;
    }
    assert_eq!(members(&project, "t1/t2").await?, 2);
    assert_eq!(members(&project, "t1/t2/t4").await?, 3);
    project.purge().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_template_only_fails_the_tests_that_depend_on_it() -> BoxResult<()> {
    let temp = tree("")?;
    temp.write_scenario(
        "t1/bad",
        "(import '../t1.jsonnet') + { pg+: { members+: { u: { library_id: '@pg.libraries.a', frist_name: 'X' } } } }",
    )?;
    temp.write_scenario(
        "t1/bad/child",
        "(import '../bad.jsonnet') + { pg+: { libraries+: { z: { name: 'Z' } } } }",
    )?;
    let project = Arc::new(temp.open()?);

    let opened = join_all(
        [
            "t1/bad",
            "t1/bad/child",
            "t1/t2",
            "t1/bad",
            "t1/bad/child",
            "t1/t3",
        ]
        .map(|scenario| {
            let project = project.clone();
            async move {
                project
                    .open_scenario(scenario, Access::ReadOnly, None)
                    .await
            }
        }),
    )
    .await;
    for (index, result) in opened.into_iter().enumerate() {
        match (index, result) {
            (2 | 5, Ok(scenario)) => scenario.db().close().await,
            (2 | 5, Err(error)) => panic!("an unrelated scenario fails: {error}"),
            (_, Err(ScenarioError::Mapping { scenario, .. })) => assert_eq!(scenario, "t1/bad"),
            (_, Ok(_)) => panic!("a dependent of the failing template opened"),
            (_, Err(error)) => panic!("unexpected error: {error}"),
        }
    }
    assert!(!exists(&project.template_database("t1/bad")?).await?);
    assert!(exists(&project.template_database("t1/t2")?).await?);
    project.purge().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn build_concurrency_caps_the_builds_in_flight() -> BoxResult<()> {
    let temp = tree("build_concurrency = 1\n")?;
    let project = Arc::new(temp.open()?);
    project.prepare(&["t1"]).await?;

    let (left, right) = (
        project.graph().node("t1/t2")?.hash.clone(),
        project.graph().node("t1/t3")?.hash.clone(),
    );
    let (left_lock, right_lock) = (
        hold_build_lock(&left).await?,
        hold_build_lock(&right).await?,
    );
    let tests = [
        build_in_background(&project, "t1/t2"),
        build_in_background(&project, "t1/t3"),
    ];
    for _ in 0..3000 {
        if build_lock_waiters(&left).await? + build_lock_waiters(&right).await? >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        build_lock_waiters(&left).await? + build_lock_waiters(&right).await?,
        1,
        "a single build is in flight, the other one waits for a slot"
    );

    left_lock.close().await?;
    right_lock.close().await?;
    for test in tests {
        test.await??;
    }
    assert_eq!(members(&project, "t1/t3").await?, 1);
    project.purge().await?;
    Ok(())
}

const CHILD: &str = "SPTESTING_ON_DEMAND_CHILD";

/// Body of the processes started by `two_processes_share_the_templates_they_build`: builds the
/// templates of the scenario named by the variable, on the project of the parent.
#[tokio::test]
async fn child_builds_a_scenario() -> BoxResult<()> {
    let Some(arguments) = std::env::var_os(CHILD) else {
        return Ok(());
    };
    let arguments = arguments.to_string_lossy().into_owned();
    let (root, scenario) = arguments
        .split_once('|')
        .ok_or("the variable holds `<project directory>|<scenario>`")?;
    let project = Project::from_env(std::path::Path::new(root))?;
    build_templates(&project, scenario).await?;
    Ok(())
}

/// A started test process, killed if the test fails before it has been waited for.
struct Child(Option<std::process::Child>);

impl Child {
    fn start(root: &str, scenario: &str) -> BoxResult<Self> {
        Ok(Self(Some(
            Command::new(std::env::current_exe()?)
                .args(["--exact", "child_builds_a_scenario", "--nocapture"])
                .args(["--test-threads=1"])
                .env(CHILD, format!("{root}|{scenario}"))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        )))
    }

    fn wait(mut self) -> std::io::Result<std::process::Output> {
        match self.0.take() {
            Some(child) => child.wait_with_output(),
            None => Err(std::io::Error::other("the process was already waited for")),
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_processes_share_the_templates_they_build() -> BoxResult<()> {
    let temp = tree("")?;
    let project = temp.open()?;
    project.prepare(&["t1"]).await?;

    // Both processes need `t1/t2`: they both reach its lock, then one builds it and the other
    // finds it built.
    let held = project.graph().node("t1/t2")?.hash.clone();
    let lock = hold_build_lock(&held).await?;
    let root = temp.root.to_string_lossy().into_owned();
    let children = [
        Child::start(&root, "t1/t2/t4")?,
        Child::start(&root, "t1/t2")?,
    ];
    wait_for_build_lock_waiters(&held, 2).await?;
    lock.close().await?;
    for child in children {
        let output = tokio::task::spawn_blocking(move || child.wait()).await??;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(project.plan(&["t1/t2/t4"]).await?.is_up_to_date());
    project.purge().await?;
    Ok(())
}
