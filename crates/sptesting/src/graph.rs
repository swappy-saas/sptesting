//! Scenario graph (a tree of templates) and build plan.
//!
//! `scenarios/library.jsonnet` is a root (its parent is the T0 template = schema only);
//! `scenarios/library/arrival.jsonnet` has `scenarios/library.jsonnet` as its parent. A node's hash
//! is `sha256(hash(parent) + evaluated `pg` namespace JSON, keys sorted)`: the id (the path of the file) is
//! not part of it, so renaming or moving a scenario whose content does not change rebuilds
//! nothing, and two scenarios with the same content under the same parent share their template.
//! Any change that alters
//! the rows of a scenario, whether in its own file or in a file it imports (`.libsonnet`, parent
//! scenario…), changes its hash and that of all its descendants, and only theirs. The `s3` and
//! `redis` namespaces do not live in Postgres: they are not part of the hash, and changing them
//! rebuilds nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::config::{Config, read_file};
use crate::error::{Result, ScenarioError, Suggestion};
use crate::jsonnet::evaluate_scenario;

/// Label of the root template (schema only) in plans and database comments.
pub const SCHEMA_LABEL: &str = "<schema>";

/// Template format version: changing it invalidates every existing template. Since templates
/// are shared between checkouts/projects (e.g. git worktrees), it must change whenever the
/// content built for a given schema and scenario changes (loading, introspection…).
const FORMAT_VERSION: &str = "sptesting/2";

/// File of a scenario.
#[derive(Debug, Clone)]
pub struct ScenarioFile {
    pub id: String,
    pub path: PathBuf,
    /// Evaluated `pg` namespace of the scenario, keys sorted (see [`canonical_json`]).
    pub content: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ScenarioNode {
    pub id: String,
    pub path: PathBuf,
    pub parent: Option<String>,
    pub hash: String,
    pub depth: usize,
}

#[derive(Debug, Clone)]
pub struct ScenarioGraph {
    root_hash: String,
    nodes: BTreeMap<String, ScenarioNode>,
}

/// Hash of the root template: schema + relation aliases (both affect every row) + ICU locale of
/// the databases (absent: the hash is the one of a project without the `icu_locale` key).
pub fn root_hash(schema: &[u8], relations: Option<&[u8]>, icu_locale: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(FORMAT_VERSION.as_bytes());
    hasher.update([0]);
    hasher.update(schema);
    hasher.update([0]);
    if let Some(relations) = relations {
        hasher.update(relations);
    }
    if let Some(locale) = icu_locale {
        hasher.update([0]);
        hasher.update(b"icu_locale=");
        hasher.update(locale.as_bytes());
    }
    hex(&hasher.finalize())
}

fn node_hash(parent_hash: &str, content: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(parent_hash.as_bytes());
    hasher.update([0]);
    hasher.update(content);
    hex(&hasher.finalize())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl ScenarioGraph {
    /// Reads the schema, the relations and every `*.jsonnet` file of the scenarios directory.
    pub fn scan(config: &Config) -> Result<Self> {
        let schema = read_file(&config.schema)?;
        let relations = config.relations.as_deref().map(read_file).transpose()?;
        let mut files = Vec::new();
        collect_scenario_files(&config.scenarios, &config.scenarios, &mut files)?;
        Self::from_files(
            root_hash(&schema, relations.as_deref(), config.icu_locale.as_deref()),
            files,
        )
    }

    pub fn from_files(root_hash: String, files: Vec<ScenarioFile>) -> Result<Self> {
        let by_id: BTreeMap<String, ScenarioFile> = files
            .into_iter()
            .map(|file| (file.id.clone(), file))
            .collect();
        let mut nodes: BTreeMap<String, ScenarioNode> = BTreeMap::new();
        // Parents have a shorter id (fewer segments): process by depth.
        let mut ordered: Vec<&ScenarioFile> = by_id.values().collect();
        ordered.sort_by_key(|file| (file.id.matches('/').count(), file.id.clone()));
        for file in ordered {
            let (parent, parent_hash, depth) = match file.id.rsplit_once('/') {
                None => (None, root_hash.clone(), 1),
                Some((parent_id, _)) => {
                    let Some(parent) = nodes.get(parent_id) else {
                        // `scenarios/a/b.jsonnet` has `scenarios/a.jsonnet` as its parent.
                        let mut expected = match file.path.parent() {
                            Some(directory) => directory.as_os_str().to_owned(),
                            None => file.path.as_os_str().to_owned(),
                        };
                        expected.push(".jsonnet");
                        return Err(ScenarioError::MissingParentScenario {
                            id: file.id.clone(),
                            path: file.path.clone(),
                            expected: PathBuf::from(expected),
                        });
                    };
                    (
                        Some(parent_id.to_owned()),
                        parent.hash.clone(),
                        parent.depth + 1,
                    )
                }
            };
            nodes.insert(
                file.id.clone(),
                ScenarioNode {
                    id: file.id.clone(),
                    path: file.path.clone(),
                    hash: node_hash(&parent_hash, &file.content),
                    parent,
                    depth,
                },
            );
        }
        Ok(Self { root_hash, nodes })
    }

    pub fn root_hash(&self) -> &str {
        &self.root_hash
    }

    pub fn node(&self, id: &str) -> Result<&ScenarioNode> {
        self.nodes
            .get(id)
            .ok_or_else(|| ScenarioError::UnknownScenario {
                id: id.to_owned(),
                suggestion: Suggestion::closest(id, self.nodes.keys().map(String::as_str)),
            })
    }

    pub fn nodes(&self) -> impl Iterator<Item = &ScenarioNode> {
        self.nodes.values()
    }

    /// Hash of a node's parent (the root hash for a root scenario).
    pub fn parent_hash(&self, node: &ScenarioNode) -> &str {
        node.parent
            .as_deref()
            .and_then(|parent| self.nodes.get(parent))
            .map_or(self.root_hash.as_str(), |parent| parent.hash.as_str())
    }

    /// Requested scenarios and all their ancestors.
    pub fn closure(&self, requested: &[&str]) -> Result<BTreeSet<String>> {
        let mut result = BTreeSet::new();
        for id in requested {
            let mut current = Some(self.node(id)?);
            while let Some(node) = current {
                if !result.insert(node.id.clone()) {
                    break;
                }
                current = node
                    .parent
                    .as_deref()
                    .and_then(|parent| self.nodes.get(parent));
            }
        }
        Ok(result)
    }

    /// A scenario and its ancestors, the farthest ancestor first.
    pub fn lineage(&self, id: &str) -> Result<Vec<&ScenarioNode>> {
        let mut lineage = vec![self.node(id)?];
        while let Some(parent) = lineage
            .last()
            .and_then(|node| node.parent.as_deref())
            .and_then(|parent| self.nodes.get(parent))
        {
            lineage.push(parent);
        }
        lineage.reverse();
        Ok(lineage)
    }

    /// Descendants (children, grandchildren…) of a scenario.
    pub fn descendants(&self, id: &str) -> BTreeSet<String> {
        let mut result = BTreeSet::new();
        let mut frontier = vec![id.to_owned()];
        while let Some(current) = frontier.pop() {
            for node in self.nodes.values() {
                if node.parent.as_deref() == Some(current.as_str())
                    && result.insert(node.id.clone())
                {
                    frontier.push(node.id.clone());
                }
            }
        }
        result
    }

    /// All hashes of the graph, root included.
    pub fn hashes(&self) -> BTreeSet<String> {
        std::iter::once(self.root_hash.clone())
            .chain(self.nodes.values().map(|node| node.hash.clone()))
            .collect()
    }

    /// Build levels of a set of scenarios: each level depends only on the previous ones, and its
    /// nodes are independent of each other.
    pub fn levels(&self, ids: &BTreeSet<String>) -> Vec<Vec<&ScenarioNode>> {
        let mut levels: BTreeMap<usize, Vec<&ScenarioNode>> = BTreeMap::new();
        for id in ids {
            if let Some(node) = self.nodes.get(id) {
                levels.entry(node.depth).or_default().push(node);
            }
        }
        levels.into_values().collect()
    }
}

/// JSON text of `value` with object keys sorted: independent of the order they were written in.
pub fn canonical_json(value: &serde_json::Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by_key(|(left, _)| *left);
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(item, out);
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

fn collect_scenario_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<ScenarioFile>,
) -> Result<()> {
    let entries = fs::read_dir(directory).map_err(|source| ScenarioError::Io {
        path: directory.to_path_buf(),
        source,
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| ScenarioError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_scenario_files(root, &path, files)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "jsonnet")
        {
            let relative = path.strip_prefix(root).unwrap_or(&path).with_extension("");
            let id = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            files.push(ScenarioFile {
                content: canonical_json(&evaluate_scenario(&path)?.pg).into_bytes(),
                id,
                path,
            });
        }
    }
    Ok(())
}

/// State of a node before building.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeStatus {
    /// The template for this hash exists.
    UpToDate,
    /// No template ever existed for this scenario.
    ToBuild,
    /// A template exists for this scenario but with a different hash (the scenario or an ancestor
    /// changed).
    ToRebuild,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    /// Scenario (`None` = root template, schema only).
    pub scenario: Option<String>,
    pub hash: String,
    pub status: NodeStatus,
}

impl PlanEntry {
    pub fn label(&self) -> &str {
        self.scenario.as_deref().unwrap_or(SCHEMA_LABEL)
    }
}

/// Templates already present in the database server.
#[derive(Debug, Clone, Default)]
pub struct ExistingTemplates {
    /// Hashes of the existing templates, possibly truncated (as carried by the database name).
    pub hashes: BTreeSet<String>,
    /// Labels (scenario id or [`SCHEMA_LABEL`]) that have at least one template, whatever its
    /// hash.
    pub labels: BTreeSet<String>,
}

impl ExistingTemplates {
    fn contains_hash(&self, hash: &str) -> bool {
        self.hashes
            .iter()
            .any(|known| hash.starts_with(known.as_str()))
    }
}

/// Build plan for the requested scenarios and their ancestors, in graph order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub entries: Vec<PlanEntry>,
}

impl Plan {
    pub fn compute(
        graph: &ScenarioGraph,
        requested: &[&str],
        existing: &ExistingTemplates,
    ) -> Result<Self> {
        let status = |label: &str, hash: &str| {
            if existing.contains_hash(hash) {
                NodeStatus::UpToDate
            } else if existing.labels.contains(label) {
                NodeStatus::ToRebuild
            } else {
                NodeStatus::ToBuild
            }
        };
        let mut entries = vec![PlanEntry {
            scenario: None,
            hash: graph.root_hash().to_owned(),
            status: status(SCHEMA_LABEL, graph.root_hash()),
        }];
        let closure = graph.closure(requested)?;
        for level in graph.levels(&closure) {
            for node in level {
                entries.push(PlanEntry {
                    scenario: Some(node.id.clone()),
                    hash: node.hash.clone(),
                    status: status(&node.id, &node.hash),
                });
            }
        }
        Ok(Self { entries })
    }

    /// True when everything is already built.
    pub fn is_up_to_date(&self) -> bool {
        self.entries
            .iter()
            .all(|entry| entry.status == NodeStatus::UpToDate)
    }

    pub fn status_of(&self, label: &str) -> Option<NodeStatus> {
        self.entries
            .iter()
            .find(|entry| entry.label() == label)
            .map(|entry| entry.status)
    }
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for entry in &self.entries {
            let status = match entry.status {
                NodeStatus::UpToDate => "up to date",
                NodeStatus::ToBuild => "to build",
                NodeStatus::ToRebuild => "to rebuild",
            };
            writeln!(f, "{:<40} {} {}", entry.label(), &entry.hash[..12], status)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn the_icu_locale_is_part_of_the_root_hash_and_its_absence_changes_nothing() {
        let (schema, relations) = (b"CREATE TABLE t ();".as_slice(), Some(b"{}".as_slice()));
        let plain = root_hash(schema, relations, None);
        let en_us = root_hash(schema, relations, Some("en-US"));
        let fr_fr = root_hash(schema, relations, Some("fr-FR"));
        assert_ne!(plain, en_us);
        assert_ne!(en_us, fr_fr);
        assert_eq!(en_us, root_hash(schema, relations, Some("en-US")));
        let mut hasher = Sha256::new();
        hasher.update(FORMAT_VERSION.as_bytes());
        hasher.update([0]);
        hasher.update(schema);
        hasher.update([0]);
        hasher.update(b"{}");
        assert_eq!(plain, hex(&hasher.finalize()));
    }

    fn file(id: &str, content: &str) -> ScenarioFile {
        ScenarioFile {
            id: id.to_owned(),
            path: PathBuf::from(format!("/scenarios/{id}.jsonnet")),
            content: content.as_bytes().to_vec(),
        }
    }

    /// T1 → T2, T3; T2 → T4; plus an independent root R.
    fn tree(t2_content: &str) -> Result<ScenarioGraph> {
        ScenarioGraph::from_files(
            "root".to_owned(),
            vec![
                file("t1", "{}"),
                file("t1/t2", t2_content),
                file("t1/t3", "{}"),
                file("t1/t2/t4", "{}"),
                file("r", "{}"),
            ],
        )
    }

    #[test]
    fn a_lineage_lists_the_ancestors_first() -> TestResult {
        let graph = tree("{}")?;
        let ids = |id: &str| -> Result<Vec<String>> {
            Ok(graph
                .lineage(id)?
                .into_iter()
                .map(|node| node.id.clone())
                .collect())
        };
        assert_eq!(ids("t1/t2/t4")?, ["t1", "t1/t2", "t1/t2/t4"]);
        assert_eq!(ids("r")?, ["r"]);
        assert!(graph.lineage("ghost").is_err());
        Ok(())
    }

    #[test]
    fn canonical_json_sorts_keys_at_every_level() {
        let value = serde_json::json!({"b": [{"z": 1, "a": "x"}], "a": {"d": null, "c": true}});
        assert_eq!(
            canonical_json(&value),
            r#"{"a":{"c":true,"d":null},"b":[{"a":"x","z":1}]}"#
        );
    }

    #[test]
    fn parents_come_from_paths() -> TestResult {
        let graph = tree("{}")?;
        assert_eq!(graph.node("t1")?.parent, None);
        assert_eq!(graph.node("t1/t2/t4")?.parent.as_deref(), Some("t1/t2"));
        assert_eq!(
            graph.descendants("t1"),
            ["t1/t2", "t1/t2/t4", "t1/t3"]
                .into_iter()
                .map(String::from)
                .collect()
        );
        Ok(())
    }

    #[test]
    fn missing_parent_is_an_error() {
        let Err(error) = ScenarioGraph::from_files("root".to_owned(), vec![file("a/b", "{}")])
        else {
            panic!("a scenario without its parent must be rejected");
        };
        assert!(matches!(error, ScenarioError::MissingParentScenario { .. }));
        assert!(error.to_string().contains("/scenarios/a.jsonnet"));
    }

    #[test]
    fn unknown_scenario_suggests_the_closest() -> TestResult {
        let graph = tree("{}")?;
        let Err(error) = graph.node("t1/t5") else {
            panic!("an unknown scenario must be rejected");
        };
        assert!(error.to_string().contains("did you mean"), "{error}");
        Ok(())
    }

    #[test]
    fn changing_a_node_changes_only_its_subtree_hashes() -> TestResult {
        let before = tree("{}")?;
        let after = tree("{ changed: true }")?;
        let hash = |graph: &ScenarioGraph, id: &str| -> Result<String> {
            Ok(graph.node(id)?.hash.clone())
        };
        for id in ["t1", "t1/t3", "r"] {
            assert_eq!(
                hash(&before, id)?,
                hash(&after, id)?,
                "{id} must not change"
            );
        }
        for id in ["t1/t2", "t1/t2/t4"] {
            assert_ne!(hash(&before, id)?, hash(&after, id)?, "{id} must change");
        }
        Ok(())
    }

    #[test]
    fn closure_and_levels_follow_the_tree() -> TestResult {
        let graph = tree("{}")?;
        let closure = graph.closure(&["t1/t2/t4", "t1/t3"])?;
        assert_eq!(
            closure,
            ["t1", "t1/t2", "t1/t2/t4", "t1/t3"]
                .into_iter()
                .map(String::from)
                .collect()
        );
        let levels: Vec<Vec<&str>> = graph
            .levels(&closure)
            .into_iter()
            .map(|level| level.into_iter().map(|node| node.id.as_str()).collect())
            .collect();
        assert_eq!(
            levels,
            vec![vec!["t1"], vec!["t1/t2", "t1/t3"], vec!["t1/t2/t4"]]
        );
        Ok(())
    }

    #[test]
    fn plan_marks_changed_subtree_for_rebuild() -> TestResult {
        let before = tree("{}")?;
        let existing = ExistingTemplates {
            hashes: before.hashes(),
            labels: before
                .nodes()
                .map(|node| node.id.clone())
                .chain([SCHEMA_LABEL.to_owned()])
                .collect(),
        };
        let all = ["t1/t2/t4", "t1/t3", "r"];
        assert!(Plan::compute(&before, &all, &existing)?.is_up_to_date());

        let after = tree("{ changed: true }")?;
        let plan = Plan::compute(&after, &all, &existing)?;
        assert_eq!(plan.status_of(SCHEMA_LABEL), Some(NodeStatus::UpToDate));
        assert_eq!(plan.status_of("t1"), Some(NodeStatus::UpToDate));
        assert_eq!(plan.status_of("t1/t3"), Some(NodeStatus::UpToDate));
        assert_eq!(plan.status_of("r"), Some(NodeStatus::UpToDate));
        assert_eq!(plan.status_of("t1/t2"), Some(NodeStatus::ToRebuild));
        assert_eq!(plan.status_of("t1/t2/t4"), Some(NodeStatus::ToRebuild));

        let fresh = Plan::compute(&after, &["t1/t3"], &ExistingTemplates::default())?;
        assert_eq!(
            fresh
                .entries
                .iter()
                .map(PlanEntry::label)
                .collect::<Vec<_>>(),
            [SCHEMA_LABEL, "t1", "t1/t3"]
        );
        assert!(
            fresh
                .entries
                .iter()
                .all(|entry| entry.status == NodeStatus::ToBuild)
        );
        Ok(())
    }
}
