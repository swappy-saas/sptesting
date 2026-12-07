//! In-process evaluation of Jsonnet files (jrsonnet).

use std::path::Path;

use jrsonnet_evaluator::trace::PathResolver;
use jrsonnet_evaluator::{FileImportResolver, State};
use serde_json::Value;

use crate::dataset::json_kind;
use crate::error::{Result, ScenarioError};

/// Namespace of a scenario that describes Postgres rows.
const POSTGRES: &str = "postgres";
/// Namespaces reserved for later versions.
const RESERVED: [&str; 2] = ["s3", "redis"];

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

/// Evaluates the scenario file `path` and returns the content of its `postgres` namespace (an
/// empty object when the scenario has none).
///
/// The root of a scenario is an object whose only keys are `postgres`, `s3` and `redis`.
pub fn evaluate_scenario(path: &Path) -> Result<Value> {
    let value = evaluate_file(path)?;
    let Value::Object(mut root) = value else {
        return Err(ScenarioError::ScenarioRootNotObject {
            path: path.to_path_buf(),
            kind: json_kind(&value),
        });
    };
    if let Some(key) = root
        .keys()
        .find(|key| *key != POSTGRES && !RESERVED.contains(&key.as_str()))
    {
        return Err(ScenarioError::UnknownNamespace {
            path: path.to_path_buf(),
            key: key.clone(),
        });
    }
    if let Some(namespace) = RESERVED.iter().find(|name| root.contains_key(**name)) {
        return Err(ScenarioError::UnsupportedNamespace {
            path: path.to_path_buf(),
            namespace: (*namespace).to_owned(),
        });
    }
    match root.remove(POSTGRES) {
        None => Ok(Value::Object(serde_json::Map::new())),
        Some(postgres @ Value::Object(_)) => Ok(postgres),
        Some(other) => Err(ScenarioError::PostgresNotObject {
            path: path.to_path_buf(),
            kind: json_kind(&other),
        }),
    }
}
