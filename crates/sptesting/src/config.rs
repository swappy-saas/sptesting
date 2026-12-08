use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use tracing::warn;

use crate::error::{Result, ScenarioError};

pub const CONFIG_FILE: &str = "sptesting.toml";

/// Default retention of unused templates and read-only copies.
const DEFAULT_RETENTION: Duration = Duration::from_secs(24 * 3600);

/// Default delay after its last use during which a database is never removed by the size cap.
const DEFAULT_MIN_AGE: Duration = Duration::from_secs(3600);

/// Default cap on the total size of the managed databases.
const DEFAULT_MAX_CACHE_SIZE: u64 = 4 << 30;

const SECONDS_PER_DAY: u64 = 86_400;

/// Upper bound of the default number of concurrent template builds: each build holds a few
/// connections, and several test processes may build at once.
const MAX_DEFAULT_BUILD_CONCURRENCY: usize = 8;

/// Contents of `sptesting.toml` (paths relative to the file).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    schema: PathBuf,
    scenarios: PathBuf,
    relations: Option<PathBuf>,
    retention: Option<String>,
    /// Deprecated spelling of `retention`, in days.
    retention_days: Option<u32>,
    min_age: Option<String>,
    max_cache_size: Option<String>,
    build_concurrency: Option<usize>,
    servers_dir: Option<PathBuf>,
}

/// Resolved configuration: all paths are absolute.
#[derive(Debug, Clone)]
pub struct Config {
    /// Directory containing `sptesting.toml`.
    pub root: PathBuf,
    /// SQL schema file.
    pub schema: PathBuf,
    /// Scenarios directory (`*.jsonnet`).
    pub scenarios: PathBuf,
    /// Optional relation aliases file.
    pub relations: Option<PathBuf>,
    /// Time without use after which cleanup removes a template or a read-only copy.
    pub retention: Duration,
    /// Time after its last use during which the size cap never removes a database.
    pub min_age: Duration,
    /// Cap on the total size of the managed databases, in bytes: above it, cleanup removes the
    /// least recently used ones.
    pub max_cache_size: u64,
    /// Maximum number of templates built at the same time (at least 1; by default the number of
    /// CPUs, at most 8).
    pub build_concurrency: usize,
    /// Directory of the servers and binaries that sptesting launches (embedded Postgres,
    /// Valkey), as an absolute path; `None` for the default (`~/.cache/sptesting`).
    pub servers_dir: Option<PathBuf>,
}

impl Config {
    /// Looks for `sptesting.toml` in `start`, then in its parents.
    pub fn discover(start: &Path) -> Result<Self> {
        let mut directory = Some(start);
        while let Some(current) = directory {
            if current.join(CONFIG_FILE).is_file() {
                return Self::load(current);
            }
            directory = current.parent();
        }
        Err(ScenarioError::ConfigNotFound {
            start: start.to_path_buf(),
        })
    }

    /// Reads `root/sptesting.toml`.
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(CONFIG_FILE);
        let content = fs::read_to_string(&path).map_err(|source| ScenarioError::Io {
            path: path.clone(),
            source,
        })?;
        let raw: RawConfig =
            toml::from_str(&content).map_err(|source| ScenarioError::ConfigParse {
                path: path.clone(),
                source: Box::new(source),
            })?;
        let invalid = |key: &'static str, value: &str, expected: &'static str| {
            ScenarioError::InvalidSetting {
                path: path.clone(),
                key,
                value: value.to_owned(),
                expected,
            }
        };
        let retention = match (&raw.retention, raw.retention_days) {
            (Some(_), Some(_)) => return Err(ScenarioError::ConflictingRetention { path }),
            (Some(value), None) => parse_duration(value)
                .filter(|duration| !duration.is_zero())
                .ok_or_else(|| invalid("retention", value, DURATION_EXPECTED))?,
            (None, Some(0)) => {
                return Err(invalid(
                    "retention_days",
                    "0",
                    "a number of days, at least 1",
                ));
            }
            (None, Some(days)) => {
                warn!("sptesting: `retention_days` is deprecated, use `retention = \"{days}d\"`");
                Duration::from_secs(u64::from(days) * SECONDS_PER_DAY)
            }
            (None, None) => DEFAULT_RETENTION,
        };
        let min_age = match &raw.min_age {
            Some(value) => {
                parse_duration(value).ok_or_else(|| invalid("min_age", value, DURATION_EXPECTED))?
            }
            None => DEFAULT_MIN_AGE,
        };
        let max_cache_size = match &raw.max_cache_size {
            Some(value) => {
                parse_size(value).ok_or_else(|| invalid("max_cache_size", value, SIZE_EXPECTED))?
            }
            None => DEFAULT_MAX_CACHE_SIZE,
        };
        let build_concurrency = match raw.build_concurrency {
            Some(0) => return Err(ScenarioError::InvalidBuildConcurrency { path }),
            Some(count) => count,
            None => std::thread::available_parallelism()
                .map_or(1, std::num::NonZeroUsize::get)
                .min(MAX_DEFAULT_BUILD_CONCURRENCY),
        };
        let root = root.canonicalize().map_err(|source| ScenarioError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let servers_dir = raw
            .servers_dir
            .as_deref()
            .map(|value| {
                resolve_path(value, &root, home_dir().as_deref()).map_err(|problem| {
                    invalid("servers_dir", &value.to_string_lossy(), problem.expected())
                })
            })
            .transpose()?;
        Ok(Self {
            schema: root.join(raw.schema),
            scenarios: root.join(raw.scenarios),
            relations: raw.relations.map(|relations| root.join(relations)),
            retention,
            min_age,
            max_cache_size,
            build_concurrency,
            servers_dir,
            root,
        })
    }
}

/// Why a path setting cannot be resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathProblem {
    Empty,
    NoHome,
}

impl PathProblem {
    pub(crate) fn expected(self) -> &'static str {
        match self {
            Self::Empty => PATH_EXPECTED,
            Self::NoHome => "a path that does not start with `~/` (the HOME variable is not set)",
        }
    }
}

const PATH_EXPECTED: &str =
    "an absolute path, a path starting with `~/` or a path relative to the base directory";

/// The user's home directory (`HOME`).
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// Absolute path for a setting: `value` itself when absolute, under `home` when it starts with
/// `~/`, otherwise relative to `base`.
pub(crate) fn resolve_path(
    value: &Path,
    base: &Path,
    home: Option<&Path>,
) -> std::result::Result<PathBuf, PathProblem> {
    if value.as_os_str().is_empty() {
        return Err(PathProblem::Empty);
    }
    if let Ok(rest) = value.strip_prefix("~") {
        return home.map(|home| home.join(rest)).ok_or(PathProblem::NoHome);
    }
    Ok(base.join(value))
}

/// Reads a file, reporting its path on error.
pub fn read_file(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|source| ScenarioError::Io {
        path: path.to_path_buf(),
        source,
    })
}

const DURATION_EXPECTED: &str = "a number followed by s, m, h or d (e.g. \"24h\")";
const SIZE_EXPECTED: &str = "a number followed by B, KB, MB, GB or TB (e.g. \"4GB\")";

/// Splits `"24h"` into its number and its unit.
fn split_unit(value: &str) -> Option<(u64, &str)> {
    let value = value.trim();
    let end = value.find(|character: char| !character.is_ascii_digit())?;
    let (number, unit) = value.split_at(end);
    Some((number.parse().ok()?, unit.trim()))
}

/// Duration written as a number and a unit: `s`, `m`, `h` or `d`.
fn parse_duration(value: &str) -> Option<Duration> {
    let (number, unit) = split_unit(value)?;
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => SECONDS_PER_DAY,
        _ => return None,
    };
    Some(Duration::from_secs(number.checked_mul(seconds)?))
}

/// Size written as a number and a unit (powers of 1024): `B`, `KB`, `MB`, `GB` or `TB`.
fn parse_size(value: &str) -> Option<u64> {
    let (number, unit) = split_unit(value)?;
    let multiplier: u64 = match unit.to_ascii_uppercase().as_str() {
        "B" => 1,
        "KB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        _ => return None,
    };
    number.checked_mul(multiplier)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_absolute_home_relative_or_relative_to_the_base() {
        let base = Path::new("/work/project");
        let home = Path::new("/home/dev");
        let resolve = |value: &str| resolve_path(Path::new(value), base, Some(home));
        assert_eq!(resolve("/srv/servers"), Ok(PathBuf::from("/srv/servers")));
        assert_eq!(
            resolve("~/.cache/sptesting"),
            Ok(PathBuf::from("/home/dev/.cache/sptesting"))
        );
        assert_eq!(
            resolve("servers/dir"),
            Ok(PathBuf::from("/work/project/servers/dir"))
        );
        assert_eq!(resolve("~other"), Ok(PathBuf::from("/work/project/~other")));
        assert_eq!(resolve(""), Err(PathProblem::Empty));
        assert_eq!(
            resolve_path(Path::new("~/servers"), base, None),
            Err(PathProblem::NoHome)
        );
        assert_eq!(
            resolve_path(Path::new("servers"), base, None),
            Ok(PathBuf::from("/work/project/servers"))
        );
    }

    #[test]
    fn durations_are_parsed_with_their_unit() {
        assert_eq!(parse_duration("24h"), Some(Duration::from_secs(86_400)));
        assert_eq!(parse_duration("3d"), Some(Duration::from_secs(259_200)));
        assert_eq!(parse_duration("90 m"), Some(Duration::from_secs(5_400)));
        assert_eq!(parse_duration("45s"), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration("24"), None);
        assert_eq!(parse_duration("h"), None);
        assert_eq!(parse_duration("2w"), None);
    }

    #[test]
    fn sizes_are_parsed_with_their_unit() {
        assert_eq!(parse_size("4GB"), Some(4 << 30));
        assert_eq!(parse_size("512mb"), Some(512 << 20));
        assert_eq!(parse_size("1TB"), Some(1 << 40));
        assert_eq!(parse_size("10"), None);
        assert_eq!(parse_size("1PB"), None);
    }
}
