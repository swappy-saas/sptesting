//! Maps a JSON scenario to rows ready for insertion (pure, no database).
//!
//! Steps: [`flatten`] (tables, child rows, relation aliases, minimal parents),
//! [`ids`] (deterministic ids derived from row keys), [`values`] (references and typing).

mod flatten;
mod ids;
mod values;

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value;
use uuid::Uuid;

use crate::error::{MappingError, ReferenceError};
use crate::jsonnet::{PG, RESERVED};
use crate::relations::Relations;
use crate::schema::Schema;

/// Identity of a row in a scenario: its table and its key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowKey {
    pub table: String,
    pub key: String,
}

impl RowKey {
    pub fn new(table: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            key: key.into(),
        }
    }
}

impl fmt::Display for RowKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@pg.{}.{}", self.table, self.key)
    }
}

/// Id (single-column primary key) of a row.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IdValue {
    Int(i64),
    Uuid(Uuid),
    Text(String),
}

impl IdValue {
    /// Text representation sent to Postgres.
    pub fn to_sql_text(&self) -> String {
        match self {
            Self::Int(value) => value.to_string(),
            Self::Uuid(value) => value.hyphenated().to_string(),
            Self::Text(value) => value.clone(),
        }
    }
}

/// Values written for a row: column → text (`None` = NULL). A missing column takes
/// the schema's `DEFAULT`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    pub values: BTreeMap<String, Option<String>>,
}

/// The fully resolved rows of a scenario.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dataset {
    pub rows: BTreeMap<RowKey, Row>,
    pub ids: BTreeMap<RowKey, IdValue>,
}

impl Dataset {
    /// Builds the rows of a scenario from its JSON.
    pub fn build(
        schema: &Schema,
        relations: &Relations,
        scenario: &Value,
    ) -> Result<Self, MappingError> {
        let raw_rows = flatten::flatten(schema, relations, scenario)?;
        let ids = ids::assign_ids(schema, &raw_rows)?;
        let resolver = values::Resolver {
            schema,
            rows: &raw_rows,
            ids: &ids,
        };
        let mut rows = BTreeMap::new();
        for (row_key, fields) in &raw_rows {
            rows.insert(row_key.clone(), resolver.resolve_row(row_key, fields)?);
        }
        Ok(Self { rows, ids })
    }

    /// Id of `@pg.<table>.<key>`; `None` if the scenario has no such row.
    pub fn id(&self, reference: &str) -> Result<Option<&IdValue>, ReferenceError> {
        let (table, key) = parse_reference(reference)?;
        Ok(self.ids.get(&RowKey::new(table, key)))
    }
}

/// Splits `@pg.<table>.<key>` into its table and its key.
///
/// The former form `@<table>.<key>` and the namespaces reserved for later versions are
/// reported as such, with the form to write instead.
pub fn parse_reference(value: &str) -> Result<(&str, &str), ReferenceError> {
    let invalid = || ReferenceError::Invalid {
        reference: value.to_owned(),
    };
    let body = value.strip_prefix('@').ok_or_else(invalid)?;
    let (namespace, rest) = body.split_once('.').ok_or_else(invalid)?;
    if !is_identifier(namespace) || rest.is_empty() {
        return Err(invalid());
    }
    if namespace == PG {
        let (table, key) = rest.split_once('.').ok_or_else(invalid)?;
        return if is_identifier(table) && !key.is_empty() {
            Ok((table, key))
        } else {
            Err(invalid())
        };
    }
    if RESERVED.contains(&namespace) {
        return Err(ReferenceError::UnsupportedNamespace {
            reference: value.to_owned(),
            namespace: namespace.to_owned(),
        });
    }
    Err(ReferenceError::NotNamespaced {
        reference: value.to_owned(),
        suggestion: format!("@{PG}.{body}"),
    })
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// JSON kind of a value, for error messages.
pub(crate) fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
pub(crate) mod test_schema;

#[cfg(test)]
mod tests;
