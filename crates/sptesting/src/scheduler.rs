//! Dependency-driven scheduling of template builds.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;

use crate::graph::{ScenarioGraph, ScenarioNode};

/// Builds the nodes of `closure` (scenario ids) with at most `concurrency` builds in flight: a
/// node starts as soon as the node of its parent is built, without waiting for the rest of its
/// depth. Nodes sharing a hash are built once.
///
/// A failed node is not retried and its descendants are not started, but the other branches
/// carry on; the first error is returned once everything that could run has run.
pub(crate) async fn build_in_dependency_order<'g, E, F, Fut>(
    graph: &'g ScenarioGraph,
    closure: &BTreeSet<String>,
    concurrency: usize,
    mut build: F,
) -> Result<(), E>
where
    F: FnMut(&'g ScenarioNode) -> Fut,
    Fut: Future<Output = Result<(), E>>,
{
    let mut waiting: HashMap<&str, Vec<&ScenarioNode>> = HashMap::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for node in graph.nodes().filter(|node| closure.contains(&node.id)) {
        if seen.insert(node.hash.as_str()) {
            waiting
                .entry(graph.parent_hash(node))
                .or_default()
                .push(node);
        }
    }
    let mut ready: VecDeque<&ScenarioNode> =
        waiting.remove(graph.root_hash()).unwrap_or_default().into();
    let mut running = FuturesUnordered::new();
    let mut first_error = None;
    loop {
        while running.len() < concurrency.max(1) {
            let Some(node) = ready.pop_front() else {
                break;
            };
            let future = build(node);
            running.push(async move { (node, future.await) });
        }
        let Some((node, result)) = running.next().await else {
            break;
        };
        match result {
            Ok(()) => ready.extend(waiting.remove(node.hash.as_str()).unwrap_or_default()),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::graph::ScenarioFile;

    fn file(id: &str, content: &str) -> ScenarioFile {
        ScenarioFile {
            id: id.to_owned(),
            path: PathBuf::from(format!("/scenarios/{id}.jsonnet")),
            content: content.as_bytes().to_vec(),
        }
    }

    fn graph(files: Vec<ScenarioFile>) -> Result<ScenarioGraph, Box<dyn std::error::Error>> {
        Ok(ScenarioGraph::from_files("root".to_owned(), files)?)
    }

    fn all(graph: &ScenarioGraph) -> BTreeSet<String> {
        graph.nodes().map(|node| node.id.clone()).collect()
    }

    /// `a` → `a/b` → `a/b/c`, `a` → `a/d`, and an independent root `r`.
    fn tree() -> Result<ScenarioGraph, Box<dyn std::error::Error>> {
        graph(vec![
            file("a", "{}"),
            file("a/b", "{\"b\":1}"),
            file("a/b/c", "{\"c\":1}"),
            file("a/d", "{\"d\":1}"),
            file("r", "{\"r\":1}"),
        ])
    }

    #[tokio::test]
    async fn a_parent_is_built_before_its_children_and_each_node_once() -> Result<(), String> {
        let graph = tree().map_err(|error| error.to_string())?;
        let order = Mutex::new(Vec::new());
        build_in_dependency_order(&graph, &all(&graph), 4, |node| {
            let order = &order;
            async move {
                // A child that was not held back would overtake its slower parent.
                let delay = if node.id == "a" { 30 } else { 1 };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                order
                    .lock()
                    .map_err(|error| error.to_string())?
                    .push(node.id.clone());
                Ok::<(), String>(())
            }
        })
        .await?;
        let order = order.into_inner().map_err(|error| error.to_string())?;
        let position = |id: &str| order.iter().position(|built| built == id);
        assert_eq!(order.len(), 5, "{order:?}");
        for (parent, child) in [("a", "a/b"), ("a/b", "a/b/c"), ("a", "a/d")] {
            assert!(position(parent) < position(child), "{order:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_node_starts_without_waiting_for_the_rest_of_its_depth() -> Result<(), String> {
        let graph = graph(vec![
            file("slow", "{\"s\":1}"),
            file("fast", "{\"f\":1}"),
            file("slow/child", "{\"sc\":1}"),
            file("fast/child", "{\"fc\":1}"),
        ])
        .map_err(|error| error.to_string())?;
        let order = Mutex::new(Vec::new());
        build_in_dependency_order(&graph, &all(&graph), 4, |node| {
            let order = &order;
            async move {
                let delay = if node.id == "slow" { 80 } else { 1 };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                order
                    .lock()
                    .map_err(|error| error.to_string())?
                    .push(node.id.clone());
                Ok::<(), String>(())
            }
        })
        .await?;
        let order = order.into_inner().map_err(|error| error.to_string())?;
        assert_eq!(order.last().map(String::as_str), Some("slow/child"));
        assert_eq!(order.get(1).map(String::as_str), Some("fast/child"));
        Ok(())
    }

    #[tokio::test]
    async fn concurrency_is_bounded() -> Result<(), String> {
        let files = (0..12)
            .map(|index| file(&format!("s{index}"), &format!("{{\"n\":{index}}}")))
            .collect();
        let graph = graph(files).map_err(|error| error.to_string())?;
        let running = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        build_in_dependency_order(&graph, &all(&graph), 3, |_| {
            let (running, peak) = (&running, &peak);
            async move {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                Ok::<(), String>(())
            }
        })
        .await?;
        assert_eq!(peak.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[tokio::test]
    async fn a_failure_skips_its_descendants_only() -> Result<(), String> {
        let graph = tree().map_err(|error| error.to_string())?;
        let built = Mutex::new(Vec::new());
        let result = build_in_dependency_order(&graph, &all(&graph), 2, |node| {
            let built = &built;
            async move {
                if node.id == "a/b" {
                    return Err(format!("{} failed", node.id));
                }
                built
                    .lock()
                    .map_err(|error| error.to_string())?
                    .push(node.id.clone());
                Ok(())
            }
        })
        .await;
        assert_eq!(result, Err("a/b failed".to_owned()));
        let mut built = built.into_inner().map_err(|error| error.to_string())?;
        built.sort();
        assert_eq!(built, ["a", "a/d", "r"]);
        Ok(())
    }

    #[tokio::test]
    async fn nodes_with_the_same_hash_are_built_once() -> Result<(), String> {
        let graph = graph(vec![
            file("a", "{}"),
            file("a/x", "{\"same\":1}"),
            file("a/y", "{\"same\":1}"),
            file("a/y/z", "{\"z\":1}"),
        ])
        .map_err(|error| error.to_string())?;
        let count = AtomicUsize::new(0);
        build_in_dependency_order(&graph, &all(&graph), 4, |_| {
            let count = &count;
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Ok::<(), String>(())
            }
        })
        .await?;
        // `a`, the shared `a/x` = `a/y`, and `a/y/z`.
        assert_eq!(count.load(Ordering::SeqCst), 3);
        Ok(())
    }
}
