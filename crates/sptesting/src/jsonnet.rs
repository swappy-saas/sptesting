//! In-process evaluation of Jsonnet files (jrsonnet).

use std::path::Path;

use jrsonnet_evaluator::trace::PathResolver;
use jrsonnet_evaluator::{FileImportResolver, State};
use serde_json::Value;

use crate::error::{Result, ScenarioError};

/// Evaluates `path` (`import`s are resolved relative to the file) and returns its JSON.
pub fn evaluate_file(path: &Path) -> Result<Value> {
    let absolute = path.canonicalize().map_err(|source| ScenarioError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut builder = State::builder();
    builder.import_resolver(FileImportResolver::new(Vec::new()));
    builder.context_initializer(jrsonnet_stdlib::ContextInitializer::new(
        PathResolver::Absolute,
    ));
    let state = builder.build();
    let value = state
        .import(absolute.as_path())
        .map_err(|error| ScenarioError::Jsonnet {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    serde_json::to_value(&value).map_err(|source| ScenarioError::JsonnetManifest {
        path: path.to_path_buf(),
        source,
    })
}
