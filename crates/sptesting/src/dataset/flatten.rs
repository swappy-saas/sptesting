//! Flattens a scenario's JSON into rows `(table, key) → fields`.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{RowKey, json_kind, parse_row_reference};
use crate::error::{MappingError, Suggestion};
use crate::relations::{RelationAlias, Relations};
use crate::schema::{Schema, Table};

/// Fields written for a row: only columns of its own table.
pub(super) type Fields = BTreeMap<String, Value>;

/// Key of the minimal parent created for a required foreign key left unset.
pub const AUTO_PARENT_KEY: &str = "_auto";

struct Flattener<'a> {
    schema: &'a Schema,
    relations: &'a Relations,
    rows: BTreeMap<RowKey, Fields>,
    /// Relation aliases found: (source row, alias, target references).
    aliases: Vec<(RowKey, &'a RelationAlias, Value)>,
}

pub(super) fn flatten(
    schema: &Schema,
    relations: &Relations,
    scenario: &Value,
) -> Result<BTreeMap<RowKey, Fields>, MappingError> {
    let tables = scenario
        .as_object()
        .ok_or_else(|| MappingError::ScenarioNotAnObject {
            found: json_kind(scenario),
        })?;
    let mut flattener = Flattener {
        schema,
        relations,
        rows: BTreeMap::new(),
        aliases: Vec::new(),
    };
    for (table_name, rows) in tables {
        let table = schema
            .table(table_name)
            .ok_or_else(|| MappingError::UnknownTable {
                table: table_name.clone(),
                suggestion: Suggestion::closest(table_name, schema.table_names()),
            })?;
        let rows = rows
            .as_object()
            .ok_or_else(|| MappingError::TableNotAnObject {
                table: table_name.clone(),
                found: json_kind(rows),
            })?;
        for (key, row) in rows {
            flattener.add_row(table, key, row, None)?;
        }
    }
    let aliases = std::mem::take(&mut flattener.aliases);
    for (source, alias, targets) in aliases {
        flattener.expand_alias(&source, alias, &targets)?;
    }
    flattener.add_auto_parents();
    Ok(flattener.rows)
}

impl<'a> Flattener<'a> {
    /// Adds a row (and its child rows). `link` = link column pointing to the parent.
    fn add_row(
        &mut self,
        table: &'a Table,
        key: &str,
        row: &Value,
        link: Option<(&str, &RowKey)>,
    ) -> Result<(), MappingError> {
        if key.is_empty() {
            return Err(MappingError::InvalidKey {
                table: table.name.clone(),
                key: key.to_owned(),
            });
        }
        let object = row
            .as_object()
            .ok_or_else(|| MappingError::RowNotAnObject {
                table: table.name.clone(),
                key: key.to_owned(),
                found: json_kind(row),
            })?;
        let row_key = RowKey::new(&table.name, key);
        let mut fields = Fields::new();
        if let Some((column, parent)) = link {
            if object.contains_key(column) {
                return Err(MappingError::LinkColumnSetTwice {
                    table: table.name.clone(),
                    key: key.to_owned(),
                    column: column.to_owned(),
                });
            }
            fields.insert(column.to_owned(), Value::String(parent.to_string()));
        }

        let mut children = Vec::new();
        for (field, value) in object {
            if table.column(field).is_some() {
                fields.insert(field.clone(), value.clone());
            } else if let Some(alias) = self.relations.get(&table.name, field) {
                self.aliases.push((row_key.clone(), alias, value.clone()));
            } else if let Some((child_table, column)) = self.child_link(table, key, field)? {
                children.push((child_table, column, value));
            } else {
                let candidates = table
                    .columns
                    .iter()
                    .map(|column| column.name.as_str())
                    .chain(self.relations.fields_of(&table.name))
                    .chain(self.schema.table_names());
                return Err(MappingError::UnknownField {
                    table: table.name.clone(),
                    key: key.to_owned(),
                    field: field.clone(),
                    suggestion: Suggestion::closest(field, candidates),
                });
            }
        }
        self.insert(row_key.clone(), fields)?;

        for (child_table, column, value) in children {
            self.add_children(table, key, &row_key, child_table, column, value)?;
        }
        Ok(())
    }

    /// Child table and link column designated by `field` (`table` or `table.column`),
    /// `None` if `field` does not designate a table.
    fn child_link(
        &self,
        parent: &Table,
        key: &str,
        field: &str,
    ) -> Result<Option<(&'a Table, String)>, MappingError> {
        let schema = self.schema;
        if let Some((child_name, column)) = field.split_once('.') {
            let Some(child) = schema.table(child_name) else {
                return Ok(None);
            };
            let is_link = child
                .single_column_foreign_key(column)
                .is_some_and(|fk| fk.referenced_table == parent.name);
            if !is_link {
                return Err(MappingError::NotALinkForeignKey {
                    parent_table: parent.name.clone(),
                    key: key.to_owned(),
                    child_table: child_name.to_owned(),
                    column: column.to_owned(),
                });
            }
            return Ok(Some((child, column.to_owned())));
        }
        let Some(child) = schema.table(field) else {
            return Ok(None);
        };
        match child.link_columns_to(&parent.name).as_slice() {
            [column] => Ok(Some((child, (*column).to_owned()))),
            [] => Err(MappingError::NoLinkForeignKey {
                parent_table: parent.name.clone(),
                key: key.to_owned(),
                child_table: child.name.clone(),
            }),
            several => Err(MappingError::AmbiguousLinkForeignKey {
                parent_table: parent.name.clone(),
                key: key.to_owned(),
                child_table: child.name.clone(),
                columns: several.join(", "),
            }),
        }
    }

    /// Child rows: either a list (keys `parent_table.parent_key.i`) or an object of named
    /// rows (user-given keys, which can be referenced).
    fn add_children(
        &mut self,
        parent: &Table,
        parent_key: &str,
        parent_row: &RowKey,
        child: &'a Table,
        column: String,
        value: &Value,
    ) -> Result<(), MappingError> {
        let is_default_link = child.link_columns_to(&parent.name).len() == 1;
        let prefix = if is_default_link {
            format!("{}.{}", parent.name, parent_key)
        } else {
            format!("{}.{}.{}", parent.name, parent_key, column)
        };
        match value {
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    let key = format!("{prefix}.{index}");
                    self.add_row(child, &key, item, Some((&column, parent_row)))?;
                }
            }
            Value::Object(items) => {
                for (key, item) in items {
                    self.add_row(child, key, item, Some((&column, parent_row)))?;
                }
            }
            other => {
                return Err(MappingError::InvalidChildren {
                    parent_table: parent.name.clone(),
                    key: parent_key.to_owned(),
                    child_table: child.name.clone(),
                    found: json_kind(other),
                });
            }
        }
        Ok(())
    }

    /// Creates the link rows of an alias: intermediate tables are shared per source row,
    /// the last table receives one row per target.
    fn expand_alias(
        &mut self,
        source: &RowKey,
        alias: &RelationAlias,
        targets: &Value,
    ) -> Result<(), MappingError> {
        let invalid = || MappingError::InvalidAliasValue {
            table: source.table.clone(),
            key: source.key.clone(),
            alias: alias.field.clone(),
            target: alias.target.clone(),
        };
        let targets = targets.as_array().ok_or_else(invalid)?;
        let mut target_rows = Vec::with_capacity(targets.len());
        for target in targets {
            let reference = target.as_str().ok_or_else(invalid)?;
            let (table, key) = parse_row_reference(reference)
                .map_err(|error| MappingError::from_reference(error, invalid))?;
            if table != alias.target {
                return Err(MappingError::AliasTargetMismatch {
                    table: source.table.clone(),
                    key: source.key.clone(),
                    alias: alias.field.clone(),
                    reference: reference.to_owned(),
                    target: alias.target.clone(),
                });
            }
            target_rows.push(RowKey::new(table, key));
        }

        let shared_key = format!("{}.{}.{}", source.table, source.key, alias.field);
        let mut previous = source.clone();
        let Some((last, intermediates)) = alias.steps.split_last() else {
            return Ok(());
        };
        for step in intermediates {
            let row_key = RowKey::new(&step.table, &shared_key);
            let mut fields = Fields::new();
            fields.insert(
                step.link_column.clone(),
                Value::String(previous.to_string()),
            );
            self.insert(row_key.clone(), fields)?;
            previous = row_key;
        }
        for target in target_rows {
            let mut fields = Fields::new();
            fields.insert(
                last.link_column.clone(),
                Value::String(previous.to_string()),
            );
            fields.insert(
                alias.target_column.clone(),
                Value::String(target.to_string()),
            );
            let key = format!("{shared_key}.{}", target.key);
            self.insert(RowKey::new(&last.table, key), fields)?;
        }
        Ok(())
    }

    /// For each required foreign key (NOT NULL, no default) left unset, points to the
    /// minimal parent `@pg.<table>._auto` of the referenced table, creating it if needed.
    fn add_auto_parents(&mut self) {
        let mut pending: Vec<RowKey> = self.rows.keys().cloned().collect();
        while let Some(row_key) = pending.pop() {
            let Some(table) = self.schema.table(&row_key.table) else {
                continue;
            };
            let mut additions = Vec::new();
            for column in &table.columns {
                let required = !column.nullable
                    && column.default.is_none()
                    && !column.identity
                    && !column.generated;
                let already_set = self
                    .rows
                    .get(&row_key)
                    .is_some_and(|fields| fields.contains_key(&column.name));
                if !required || already_set {
                    continue;
                }
                if let Some(fk) = table.single_column_foreign_key(&column.name) {
                    additions.push((
                        column.name.clone(),
                        RowKey::new(&fk.referenced_table, AUTO_PARENT_KEY),
                    ));
                }
            }
            for (column, parent) in additions {
                if let Some(fields) = self.rows.get_mut(&row_key) {
                    fields.insert(column, Value::String(parent.to_string()));
                }
                if !self.rows.contains_key(&parent) {
                    self.rows.insert(parent.clone(), Fields::new());
                    pending.push(parent);
                }
            }
        }
    }

    fn insert(&mut self, row_key: RowKey, fields: Fields) -> Result<(), MappingError> {
        if self.rows.contains_key(&row_key) {
            return Err(MappingError::DuplicateRow {
                table: row_key.table,
                key: row_key.key,
            });
        }
        self.rows.insert(row_key, fields);
        Ok(())
    }
}
