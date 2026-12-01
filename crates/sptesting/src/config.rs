use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{Result, ScenarioError};

pub const CONFIG_FILE: &str = "sptesting.toml";

/// Default retention (in days) of unused templates and read-only copies.
pub const DEFAULT_RETENTION_DAYS: u32 = 3;

/// Contents of `sptesting.toml` (paths relative to the file).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    schema: PathBuf,
    scenarios: PathBuf,
    relations: Option<PathBuf>,
    retention_days: Option<u32>,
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
    /// Days without use after which cleanup removes a template or a read-only copy
    /// (at least 1).
    pub retention_days: u32,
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
        let retention_days = raw.retention_days.unwrap_or(DEFAULT_RETENTION_DAYS);
        if retention_days == 0 {
            return Err(ScenarioError::InvalidRetention { path });
        }
        let root = root.canonicalize().map_err(|source| ScenarioError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        Ok(Self {
            schema: root.join(raw.schema),
            scenarios: root.join(raw.scenarios),
            relations: raw.relations.map(|relations| root.join(relations)),
            retention_days,
            root,
        })
    }
}

/// Reads a file, reporting its path on error.
pub fn read_file(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|source| ScenarioError::Io {
        path: path.to_path_buf(),
        source,
    })
}
