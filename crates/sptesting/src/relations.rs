//! Relation aliases (`relations.jsonnet`):
//! `'members.roles': { via: ['library_cards', 'library_card_roles'], target: 'roles' }`
//! allows writing `roles: ['@pg.roles.borrower']` in a `members` row; the link rows are created
//! automatically.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::error::MappingError;
use crate::schema::Schema;

/// An intermediate table of the chain and its link column to the previous step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationStep {
    pub table: String,
    pub link_column: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationAlias {
    pub source: String,
    pub field: String,
    /// Link tables, from the source to the target.
    pub steps: Vec<RelationStep>,
    pub target: String,
    /// Column of the last link table that points to the target.
    pub target_column: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Relations {
    aliases: BTreeMap<(String, String), RelationAlias>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAlias {
    via: Vec<String>,
    target: String,
}

impl Relations {
    pub fn get(&self, table: &str, field: &str) -> Option<&RelationAlias> {
        self.aliases.get(&(table.to_owned(), field.to_owned()))
    }

    /// Names of the aliases declared on `table` (for suggestions).
    pub fn fields_of<'a>(&'a self, table: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.aliases
            .values()
            .filter(move |alias| alias.source == table)
            .map(|alias| alias.field.as_str())
    }

    /// Validates the aliases against the schema and resolves the link columns.
    pub fn from_json(value: &Value, schema: &Schema) -> Result<Self, MappingError> {
        let object = value
            .as_object()
            .ok_or_else(|| MappingError::InvalidRelation {
                alias: String::new(),
                reason: "the relations file must evaluate to an object".to_owned(),
            })?;
        let mut aliases = BTreeMap::new();
        for (name, definition) in object {
            let invalid = |reason: String| MappingError::InvalidRelation {
                alias: name.clone(),
                reason,
            };
            let (source, field) = name
                .split_once('.')
                .ok_or_else(|| invalid("the alias name must be `table.field`".to_owned()))?;
            let raw: RawAlias = serde_json::from_value(definition.clone()).map_err(|error| {
                invalid(format!(
                    "expected {{ via: [tables], target: table }}: {error}"
                ))
            })?;
            if raw.via.is_empty() {
                return Err(invalid("`via` must list at least one table".to_owned()));
            }
            for table in std::iter::once(source)
                .chain(raw.via.iter().map(String::as_str))
                .chain(std::iter::once(raw.target.as_str()))
            {
                if schema.table(table).is_none() {
                    return Err(invalid(format!("unknown table `{table}`")));
                }
            }
            if schema
                .table(source)
                .is_some_and(|table| table.column(field).is_some())
            {
                return Err(invalid(format!(
                    "`{field}` is already a column of `{source}`"
                )));
            }

            let mut steps = Vec::with_capacity(raw.via.len());
            let mut previous = source.to_owned();
            for table_name in &raw.via {
                let link_column = unique_link(schema, table_name, &previous).map_err(invalid)?;
                steps.push(RelationStep {
                    table: table_name.clone(),
                    link_column,
                });
                previous = table_name.clone();
            }
            let last_link = steps.last().map(|step| step.link_column.as_str());
            let target_column = unique_link_excluding(schema, &previous, &raw.target, last_link)
                .map_err(invalid)?;
            aliases.insert(
                (source.to_owned(), field.to_owned()),
                RelationAlias {
                    source: source.to_owned(),
                    field: field.to_owned(),
                    steps,
                    target: raw.target,
                    target_column,
                },
            );
        }
        Ok(Self { aliases })
    }
}

/// The single column of `table` holding a foreign key to `referenced`.
fn unique_link(schema: &Schema, table: &str, referenced: &str) -> Result<String, String> {
    unique_link_excluding(schema, table, referenced, None)
}

/// Same, ignoring the column already used for the previous link (`source == target` case).
fn unique_link_excluding(
    schema: &Schema,
    table: &str,
    referenced: &str,
    excluded: Option<&str>,
) -> Result<String, String> {
    let definition = schema
        .table(table)
        .ok_or_else(|| format!("unknown table `{table}`"))?;
    let columns: Vec<&str> = definition
        .link_columns_to(referenced)
        .into_iter()
        .filter(|column| Some(*column) != excluded)
        .collect();
    match columns.as_slice() {
        [column] => Ok((*column).to_owned()),
        [] => Err(format!("`{table}` has no foreign key to `{referenced}`")),
        several => Err(format!(
            "`{table}` has several foreign keys to `{referenced}` ({})",
            several.join(", ")
        )),
    }
}
