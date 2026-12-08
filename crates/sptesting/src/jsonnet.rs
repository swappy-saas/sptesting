//! In-process evaluation of Jsonnet files (jrsonnet).

use std::any::Any;
use std::path::Path;

use jrsonnet_evaluator::parser::{SourceFifo, SourcePath};
use jrsonnet_evaluator::trace::PathResolver;
use jrsonnet_evaluator::{FileImportResolver, IBytes, ImportResolver, State};
use serde_json::Value;

use crate::dataset::json_kind;
use crate::error::{Result, ScenarioError};
use crate::stores::StoreNamespaces;

/// Namespace of a scenario that describes Postgres rows.
pub(crate) const PG: &str = "pg";
/// Namespace of a scenario that describes the objects of in-memory S3 buckets.
pub(crate) const S3: &str = "s3";
/// Namespace of a scenario that describes the entries of Redis databases.
pub(crate) const REDIS: &str = "redis";
/// Namespace of a scenario that describes the files of in-memory SFTP servers.
pub(crate) const SFTP: &str = "sftp";
/// Namespace of a scenario that describes the resources of the in-memory Pennylane API.
pub(crate) const PENNYLANE: &str = "pennylane";

/// Name under which scenarios import the helpers shipped with sptesting.
pub(crate) const HELPERS_IMPORT: &str = "sptesting.libsonnet";

/// Helpers that build the namespaces of a scenario (see `README.md`).
const HELPERS: &str = include_str!("sptesting.libsonnet");

/// A scenario file, split by namespace.
#[derive(Debug, Clone)]
pub struct EvaluatedScenario {
    /// Tables of the `pg` namespace (an empty object when the scenario has none).
    pub pg: Value,
    pub stores: StoreNamespaces,
}

/// Resolves `import 'sptesting.libsonnet'` to the helpers of sptesting, and any other import
/// relative to the importing file.
struct ScenarioImports(FileImportResolver);

impl jrsonnet_gcmodule::Trace for ScenarioImports {
    fn is_type_tracked() -> bool {
        false
    }
}

impl ImportResolver for ScenarioImports {
    fn resolve_from(
        &self,
        from: &SourcePath,
        path: &str,
    ) -> jrsonnet_evaluator::Result<SourcePath> {
        if path == HELPERS_IMPORT {
            return Ok(SourcePath::new(SourceFifo(
                HELPERS_IMPORT.to_owned(),
                IBytes::from(HELPERS.as_bytes()),
            )));
        }
        self.0.resolve_from(from, path)
    }

    fn resolve(&self, path: &Path) -> jrsonnet_evaluator::Result<SourcePath> {
        self.0.resolve(path)
    }

    fn load_file_contents(&self, resolved: &SourcePath) -> jrsonnet_evaluator::Result<Vec<u8>> {
        self.0.load_file_contents(resolved)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Evaluates `path` (`import`s are resolved relative to the file, and `sptesting.libsonnet` is
/// the helpers of sptesting) and returns its JSON.
pub fn evaluate_file(path: &Path) -> Result<Value> {
    let absolute = path.canonicalize().map_err(|source| ScenarioError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut builder = State::builder();
    builder.import_resolver(ScenarioImports(FileImportResolver::new(Vec::new())));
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

/// Evaluates the scenario file `path` and splits it by namespace.
///
/// The root of a scenario is an object whose only keys are `pg`, `s3`, `redis`, `sftp` and
/// `pennylane`; `pg` must be an object (the other namespaces are checked by
/// [`crate::stores::Stores::parse`]).
pub fn evaluate_scenario(path: &Path) -> Result<EvaluatedScenario> {
    let value = evaluate_file(path)?;
    let Value::Object(mut root) = value else {
        return Err(ScenarioError::ScenarioRootNotObject {
            path: path.to_path_buf(),
            kind: json_kind(&value),
        });
    };
    if let Some(key) = root
        .keys()
        .find(|key| ![PG, S3, REDIS, SFTP, PENNYLANE].contains(&key.as_str()))
    {
        return Err(ScenarioError::UnknownNamespace {
            path: path.to_path_buf(),
            key: key.clone(),
        });
    }
    let pg = match root.remove(PG) {
        None => Value::Object(serde_json::Map::new()),
        Some(pg @ Value::Object(_)) => pg,
        Some(other) => {
            return Err(ScenarioError::PgNotObject {
                path: path.to_path_buf(),
                kind: json_kind(&other),
            });
        }
    };
    Ok(EvaluatedScenario {
        pg,
        stores: StoreNamespaces {
            s3: root.remove(S3),
            redis: root.remove(REDIS),
            sftp: root.remove(SFTP),
            pennylane: root.remove(PENNYLANE),
        },
    })
}
