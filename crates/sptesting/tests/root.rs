//! `SPTESTING_ROOT`: the directory from which `sptesting.toml` is searched for is replaced at run
//! time. The test relaunches its own binary with the variable set, from another current
//! directory, so that the environment of this process stays untouched.

mod common;

use std::path::Path;
use std::process::Command;

use sptesting::{Access, Project};

use common::{BoxResult, TempProject};

const CHILD: &str = "SPTESTING_ROOT_TEST_CHILD";

const SCENARIO: &str = r#"{
  pg: {
    libraries: { a: { name: 'A' } },
    members: { u1: { library_id: '@pg.libraries.a', first_name: 'U1' } },
  },
}"#;

/// Body of the relaunched test: opens a project from a start directory that holds no
/// `sptesting.toml`, so only `SPTESTING_ROOT` can lead to it.
#[tokio::test]
async fn child_opens_the_project_named_by_the_variable() -> BoxResult<()> {
    if std::env::var_os(CHILD).is_none() {
        return Ok(());
    }
    let project = Project::from_env(Path::new("/sptesting-start-without-config/crate"))?;
    let scenario = project
        .open_scenario("only", Access::ReadOnly, None)
        .await?;
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM members")
        .fetch_one(scenario.db())
        .await?;
    assert_eq!(members, 1);
    Ok(())
}

fn run_child(root: &str, cwd: &Path) -> BoxResult<std::process::Output> {
    Ok(Command::new(std::env::current_exe()?)
        .args(["--exact", "child_opens_the_project_named_by_the_variable"])
        .args(["--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("SPTESTING_ROOT", root)
        .current_dir(cwd)
        .output()?)
}

#[test]
fn a_scenario_runs_from_another_directory_with_an_absolute_or_relative_root() -> BoxResult<()> {
    let temp = TempProject::new(&[("only", SCENARIO)])?;
    let parent = temp
        .root
        .parent()
        .ok_or("the temporary project has a parent directory")?;
    let name = temp
        .root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("the temporary project has a name")?;

    let other = std::env::temp_dir();
    let absolute = run_child(&temp.root.to_string_lossy(), &other)?;
    assert!(
        absolute.status.success(),
        "absolute root: {}{}",
        String::from_utf8_lossy(&absolute.stdout),
        String::from_utf8_lossy(&absolute.stderr)
    );

    let relative = run_child(name, parent)?;
    assert!(
        relative.status.success(),
        "relative root: {}{}",
        String::from_utf8_lossy(&relative.stdout),
        String::from_utf8_lossy(&relative.stderr)
    );
    Ok(())
}

#[test]
fn a_root_without_configuration_names_the_variable_in_the_error() -> BoxResult<()> {
    let temp = TempProject::new(&[("only", SCENARIO)])?;
    let empty = temp.root.join("scenarios");
    std::fs::remove_file(temp.root.join("sptesting.toml"))?;
    let output = run_child(&empty.to_string_lossy(), &std::env::temp_dir())?;
    assert!(!output.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("SPTESTING_ROOT"), "{text}");
    Ok(())
}
