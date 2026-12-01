//! Table insertion order (topological, following foreign keys) and tables in cycles.

use std::collections::{BTreeMap, BTreeSet};

use crate::schema::Schema;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableOrder {
    /// Referenced tables come before the tables that reference them.
    pub tables: Vec<String>,
    /// Tables belonging to a foreign-key cycle (self-references included).
    pub cyclic: BTreeSet<String>,
    /// Component (cycle) of each table in `cyclic`: a foreign key to a table of the same
    /// component closes the cycle.
    pub components: BTreeMap<String, usize>,
}

impl TableOrder {
    pub fn of(schema: &Schema) -> Self {
        // Edge table → referenced table: Tarjan emits a strongly connected component after all
        // the ones it reaches, so referenced tables come first.
        let edges: BTreeMap<&str, BTreeSet<&str>> = schema
            .tables
            .values()
            .map(|table| {
                let targets = table
                    .foreign_keys
                    .iter()
                    .map(|fk| fk.referenced_table.as_str())
                    .filter(|target| schema.tables.contains_key(*target))
                    .collect();
                (table.name.as_str(), targets)
            })
            .collect();
        let mut tarjan = Tarjan {
            edges: &edges,
            index: 0,
            indices: BTreeMap::new(),
            lowlinks: BTreeMap::new(),
            stack: Vec::new(),
            on_stack: BTreeSet::new(),
            components: Vec::new(),
        };
        for node in edges.keys() {
            if !tarjan.indices.contains_key(node) {
                tarjan.visit(node);
            }
        }
        let mut tables = Vec::new();
        let mut cyclic = BTreeSet::new();
        let mut components = BTreeMap::new();
        for (index, mut component) in tarjan.components.into_iter().enumerate() {
            component.sort_unstable();
            let self_loop = component.len() == 1
                && edges
                    .get(component[0])
                    .is_some_and(|targets| targets.contains(component[0]));
            if component.len() > 1 || self_loop {
                cyclic.extend(component.iter().map(|table| (*table).to_owned()));
                components.extend(component.iter().map(|table| ((*table).to_owned(), index)));
            }
            tables.extend(component.into_iter().map(str::to_owned));
        }
        Self {
            tables,
            cyclic,
            components,
        }
    }
}

struct Tarjan<'a> {
    edges: &'a BTreeMap<&'a str, BTreeSet<&'a str>>,
    index: usize,
    indices: BTreeMap<&'a str, usize>,
    lowlinks: BTreeMap<&'a str, usize>,
    stack: Vec<&'a str>,
    on_stack: BTreeSet<&'a str>,
    components: Vec<Vec<&'a str>>,
}

impl<'a> Tarjan<'a> {
    fn visit(&mut self, node: &'a str) {
        self.indices.insert(node, self.index);
        self.lowlinks.insert(node, self.index);
        self.index += 1;
        self.stack.push(node);
        self.on_stack.insert(node);
        let edges = self.edges;
        for &target in edges.get(node).into_iter().flatten() {
            if !self.indices.contains_key(target) {
                self.visit(target);
                let low = self.lowlinks[node].min(self.lowlinks[target]);
                self.lowlinks.insert(node, low);
            } else if self.on_stack.contains(target) {
                let low = self.lowlinks[node].min(self.indices[target]);
                self.lowlinks.insert(node, low);
            }
        }
        if self.lowlinks[node] == self.indices[node] {
            let mut component = Vec::new();
            while let Some(member) = self.stack.pop() {
                self.on_stack.remove(member);
                component.push(member);
                if member == node {
                    break;
                }
            }
            self.components.push(component);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::test_schema::{fk, int_pk_table};

    #[test]
    fn referenced_tables_come_first_and_cycles_are_flagged()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut schema = Schema::default();
        for name in ["libraries", "members", "teams", "nodes"] {
            schema.tables.insert(name.to_owned(), int_pk_table(name));
        }
        let members = schema.tables.get_mut("members").ok_or("members table")?;
        members
            .foreign_keys
            .push(fk("members", "library_id", "libraries"));
        members.foreign_keys.push(fk("members", "team_id", "teams"));
        let teams = schema.tables.get_mut("teams").ok_or("teams table")?;
        teams.foreign_keys.push(fk("teams", "leader_id", "members"));
        let nodes = schema.tables.get_mut("nodes").ok_or("nodes table")?;
        nodes.foreign_keys.push(fk("nodes", "parent_id", "nodes"));

        let order = TableOrder::of(&schema);
        let position = |table: &str| {
            order
                .tables
                .iter()
                .position(|name| name == table)
                .ok_or("table in order")
        };
        assert!(position("libraries")? < position("members")?);
        assert_eq!(order.tables.len(), 4);
        assert_eq!(
            order.cyclic,
            ["members", "nodes", "teams"]
                .into_iter()
                .map(String::from)
                .collect()
        );
        assert_eq!(order.components["members"], order.components["teams"]);
        assert_ne!(order.components["members"], order.components["nodes"]);
        Ok(())
    }
}
