//! Difference between the parent scenario and the child scenario, row by row by key.

use crate::dataset::{Dataset, Row, RowKey};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Diff<'a> {
    /// Rows present only in the child.
    pub inserts: Vec<(&'a RowKey, &'a Row)>,
    /// Rows present on both sides with different values: (key, before, after).
    pub updates: Vec<(&'a RowKey, &'a Row, &'a Row)>,
    /// Rows present only in the parent.
    pub deletes: Vec<(&'a RowKey, &'a Row)>,
}

impl Diff<'_> {
    pub fn is_empty(&self) -> bool {
        self.inserts.is_empty() && self.updates.is_empty() && self.deletes.is_empty()
    }
}

/// Changes to apply to a database holding `parent` to obtain `child`.
pub fn diff<'a>(parent: &'a Dataset, child: &'a Dataset) -> Diff<'a> {
    let mut result = Diff::default();
    for (row_key, row) in &child.rows {
        match parent.rows.get(row_key) {
            None => result.inserts.push((row_key, row)),
            Some(before) if before != row => result.updates.push((row_key, before, row)),
            Some(_) => {}
        }
    }
    for (row_key, row) in &parent.rows {
        if !child.rows.contains_key(row_key) {
            result.deletes.push((row_key, row));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    type TestRow<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

    fn dataset(rows: &[TestRow<'_>]) -> Dataset {
        let mut result = Dataset::default();
        for (table, key, values) in rows {
            let values: BTreeMap<String, Option<String>> = values
                .iter()
                .map(|(column, value)| ((*column).to_owned(), Some((*value).to_owned())))
                .collect();
            result
                .rows
                .insert(RowKey::new(*table, *key), Row { values });
        }
        result
    }

    #[test]
    fn computes_inserts_updates_and_deletes() {
        let parent = dataset(&[
            ("members", "a", &[("name", "A")]),
            ("members", "b", &[("name", "B")]),
            ("members", "c", &[("name", "C")]),
        ]);
        let child = dataset(&[
            ("members", "a", &[("name", "A")]),
            ("members", "b", &[("name", "B2")]),
            ("members", "d", &[("name", "D")]),
        ]);
        let changes = diff(&parent, &child);
        let keys = |rows: Vec<&RowKey>| rows.iter().map(|key| key.key.clone()).collect::<Vec<_>>();
        assert_eq!(
            keys(changes.inserts.iter().map(|(k, _)| *k).collect()),
            ["d"]
        );
        assert_eq!(
            keys(changes.updates.iter().map(|(k, _, _)| *k).collect()),
            ["b"]
        );
        assert_eq!(
            keys(changes.deletes.iter().map(|(k, _)| *k).collect()),
            ["c"]
        );
        assert!(diff(&child, &child).is_empty());
    }
}
