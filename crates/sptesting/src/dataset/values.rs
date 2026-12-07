//! Value typing per column, reference resolution and generated values.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::flatten::Fields;
use super::{IdValue, Row, RowKey, json_kind, parse_row_reference};
use crate::error::{MappingError, Suggestion};
use crate::schema::{Column, ColumnKind, ScalarType, Schema, Table};

/// Namespace of the UUID v5 values derived from row keys.
const UUID_NAMESPACE: Uuid = Uuid::from_u128(0x5c3e_6a1d_2f4b_4e8a_9b7c_1d2e_3f4a_5b6c);

pub(super) struct Resolver<'a> {
    pub schema: &'a Schema,
    pub rows: &'a BTreeMap<RowKey, Fields>,
    pub ids: &'a BTreeMap<RowKey, IdValue>,
}

impl Resolver<'_> {
    /// Final values of a row: written fields, id, and generated values for required columns
    /// without a default; other columns keep their `DEFAULT` / NULL.
    pub fn resolve_row(&self, row_key: &RowKey, fields: &Fields) -> Result<Row, MappingError> {
        let mut row = Row::default();
        let Some(table) = self.schema.table(&row_key.table) else {
            return Ok(row);
        };
        let primary_key = table
            .single_primary_key()
            .map(|column| column.name.as_str());
        for column in &table.columns {
            if let Some(value) = fields.get(&column.name) {
                if column.generated {
                    return Err(MappingError::GeneratedColumn {
                        table: table.name.clone(),
                        key: row_key.key.clone(),
                        column: column.name.clone(),
                    });
                }
                let text = self.column_value(table, &row_key.key, column, value)?;
                row.values.insert(column.name.clone(), text);
            } else if Some(column.name.as_str()) == primary_key
                && let Some(id) = self.ids.get(row_key)
            {
                row.values
                    .insert(column.name.clone(), Some(id.to_sql_text()));
            } else if !(column.generated
                || column.identity
                || column.nullable
                || column.default.is_some())
            {
                let generated = generate(table, &row_key.key, column)?;
                row.values.insert(column.name.clone(), Some(generated));
            }
        }
        Ok(row)
    }

    /// Row and id designated by `@pg.<table>.<key>`.
    fn resolve_reference(&self, reference: &str) -> Result<(RowKey, &IdValue), MappingError> {
        let (table, key) = parse_row_reference(reference).map_err(|error| {
            MappingError::from_reference(error, || MappingError::ReferenceUnknownTable {
                reference: reference.to_owned(),
                suggestion: Suggestion(None),
            })
        })?;
        if self.schema.table(table).is_none() {
            return Err(MappingError::ReferenceUnknownTable {
                reference: reference.to_owned(),
                suggestion: Suggestion::closest(table, self.schema.table_names()),
            });
        }
        let row_key = RowKey::new(table, key);
        if !self.rows.contains_key(&row_key) {
            let keys = self
                .rows
                .keys()
                .filter(|candidate| candidate.table == table)
                .map(|candidate| candidate.key.as_str());
            return Err(MappingError::ReferenceUnknownRow {
                reference: reference.to_owned(),
                table: table.to_owned(),
                key: key.to_owned(),
                suggestion: Suggestion::closest(key, keys),
            });
        }
        let id = self
            .ids
            .get(&row_key)
            .ok_or_else(|| MappingError::NotReferenceable {
                reference: reference.to_owned(),
                table: table.to_owned(),
            })?;
        Ok((row_key, id))
    }

    /// Text of a value written to `column` (`None` = NULL).
    pub fn column_value(
        &self,
        table: &Table,
        key: &str,
        column: &Column,
        value: &Value,
    ) -> Result<Option<String>, MappingError> {
        let invalid = |reason: String| MappingError::InvalidValue {
            table: table.name.clone(),
            key: key.to_owned(),
            column: column.name.clone(),
            sql_type: column.sql_type.clone(),
            reason,
        };
        if value.is_null() {
            if column.nullable {
                return Ok(None);
            }
            return Err(invalid("the column is NOT NULL".to_owned()));
        }
        match &column.kind {
            ColumnKind::Scalar(scalar) => {
                if let Some(reference) = value.as_str().filter(|text| text.starts_with('@')) {
                    let (row_key, id) = self.resolve_reference(reference)?;
                    self.check_foreign_key(table, column, reference, &row_key)?;
                    return reference_text(table, column, scalar, reference, id).map(Some);
                }
                literal_text(scalar, value).map(Some).map_err(invalid)
            }
            ColumnKind::Array(scalar) => {
                let items = value
                    .as_array()
                    .ok_or_else(|| invalid(format!("expected a list, got {}", json_kind(value))))?;
                let mut elements = Vec::with_capacity(items.len());
                for item in items {
                    let element = if item.is_null() {
                        None
                    } else if let Some(reference) =
                        item.as_str().filter(|text| text.starts_with('@'))
                    {
                        let (_, id) = self.resolve_reference(reference)?;
                        Some(reference_text(table, column, scalar, reference, id)?)
                    } else {
                        Some(literal_text(scalar, item).map_err(invalid)?)
                    };
                    elements.push(element);
                }
                Ok(Some(array_literal(&elements)))
            }
        }
    }

    /// A reference written to a foreign-key column must target the referenced table, and the
    /// foreign key must point at its primary key.
    fn check_foreign_key(
        &self,
        table: &Table,
        column: &Column,
        reference: &str,
        target: &RowKey,
    ) -> Result<(), MappingError> {
        let Some(fk) = table.single_column_foreign_key(&column.name) else {
            return Ok(());
        };
        if fk.referenced_table != target.table {
            return Err(MappingError::ReferenceWrongTable {
                table: table.name.clone(),
                column: column.name.clone(),
                reference: reference.to_owned(),
                expected: fk.referenced_table.clone(),
                found: target.table.clone(),
            });
        }
        let target_primary_key = self
            .schema
            .table(&target.table)
            .and_then(Table::single_primary_key)
            .map(|primary_key| primary_key.name.as_str());
        if fk.referenced_columns.first().map(String::as_str) != target_primary_key {
            return Err(MappingError::ForeignKeyNotOnPrimaryKey {
                table: table.name.clone(),
                column: column.name.clone(),
                referenced_table: fk.referenced_table.clone(),
            });
        }
        Ok(())
    }
}

/// Text of a reference according to the type of the column receiving it.
fn reference_text(
    table: &Table,
    column: &Column,
    scalar: &ScalarType,
    reference: &str,
    id: &IdValue,
) -> Result<String, MappingError> {
    let fits = match (scalar, id) {
        (ScalarType::Int2, IdValue::Int(value)) => i16::try_from(*value).is_ok(),
        (ScalarType::Int4, IdValue::Int(value)) => i32::try_from(*value).is_ok(),
        (ScalarType::Int8, IdValue::Int(_)) => true,
        (ScalarType::Uuid, IdValue::Uuid(_)) => true,
        (ScalarType::Text { max_length }, id) => {
            max_length.is_none_or(|max| id.to_sql_text().chars().count() <= max)
        }
        (ScalarType::Other(_), _) => true,
        _ => false,
    };
    if fits {
        Ok(id.to_sql_text())
    } else {
        Err(MappingError::ReferenceTypeMismatch {
            reference: reference.to_owned(),
            table: table.name.clone(),
            column: column.name.clone(),
            sql_type: column.sql_type.clone(),
        })
    }
}

/// Text of a literal (non-reference) value for the scalar type; `Err` = reason.
pub(super) fn literal_text(scalar: &ScalarType, value: &Value) -> Result<String, String> {
    let expected = |what: &str| format!("expected {what}, got {}", json_kind(value));
    match scalar {
        ScalarType::Int2 => integer(value, i64::from(i16::MIN), i64::from(i16::MAX)),
        ScalarType::Int4 => integer(value, i64::from(i32::MIN), i64::from(i32::MAX)),
        ScalarType::Int8 => integer(value, i64::MIN, i64::MAX),
        ScalarType::Numeric | ScalarType::Float => match value {
            Value::Number(number) => Ok(number.to_string()),
            Value::String(text) if text.trim().parse::<f64>().is_ok() => Ok(text.trim().to_owned()),
            _ => Err(expected("a number")),
        },
        ScalarType::Bool => value
            .as_bool()
            .map(|flag| flag.to_string())
            .ok_or_else(|| expected("a boolean")),
        ScalarType::Text { max_length } => {
            let text = value.as_str().ok_or_else(|| expected("a string"))?;
            match max_length {
                Some(max) if text.chars().count() > *max => {
                    Err(format!("`{text}` is longer than {max} characters"))
                }
                _ => Ok(text.to_owned()),
            }
        }
        ScalarType::Uuid => {
            let text = value.as_str().ok_or_else(|| expected("a uuid string"))?;
            Uuid::parse_str(text)
                .map(|uuid| uuid.hyphenated().to_string())
                .map_err(|error| format!("`{text}` is not a uuid: {error}"))
        }
        ScalarType::Date => {
            let text = value.as_str().ok_or_else(|| expected("a date string"))?;
            NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .map(|date| date.to_string())
                .map_err(|_| format!("`{text}` is not a date formatted as YYYY-MM-DD"))
        }
        ScalarType::Time => {
            let text = value.as_str().ok_or_else(|| expected("a time string"))?;
            ["%H:%M:%S%.f", "%H:%M"]
                .iter()
                .find_map(|format| NaiveTime::parse_from_str(text, format).ok())
                .map(|time| time.to_string())
                .ok_or_else(|| format!("`{text}` is not a time formatted as HH:MM[:SS]"))
        }
        ScalarType::Timestamp => {
            let text = value
                .as_str()
                .ok_or_else(|| expected("a timestamp string"))?;
            [
                "%Y-%m-%dT%H:%M:%S%.f",
                "%Y-%m-%d %H:%M:%S%.f",
                "%Y-%m-%dT%H:%M",
                "%Y-%m-%d %H:%M",
            ]
            .iter()
            .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
            .map(|timestamp| timestamp.to_string())
            .ok_or_else(|| {
                format!("`{text}` is not a timestamp formatted as YYYY-MM-DD HH:MM[:SS]")
            })
        }
        ScalarType::Timestamptz => {
            let text = value
                .as_str()
                .ok_or_else(|| expected("a timestamp string"))?;
            DateTime::parse_from_rfc3339(text)
                .map(|timestamp| timestamp.to_rfc3339())
                .map_err(|_| {
                    format!("`{text}` is not an RFC 3339 timestamp with an offset (e.g. 2026-03-01T08:00:00+01:00)")
                })
        }
        ScalarType::Json => serde_json::to_string(value).map_err(|error| error.to_string()),
        ScalarType::Enum(labels) => {
            let text = value.as_str().ok_or_else(|| expected("a string"))?;
            if labels.iter().any(|label| label == text) {
                Ok(text.to_owned())
            } else {
                Err(format!(
                    "`{text}` is not a value of the enum ({}){}",
                    labels.join(", "),
                    Suggestion::closest(text, labels.iter().map(String::as_str))
                ))
            }
        }
        ScalarType::Other(_) => match value {
            Value::String(text) => Ok(text.clone()),
            Value::Number(number) => Ok(number.to_string()),
            Value::Bool(flag) => Ok(flag.to_string()),
            _ => Err(expected("a string, a number or a boolean")),
        },
    }
}

fn integer(value: &Value, min: i64, max: i64) -> Result<String, String> {
    let parsed = match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|float| float.fract() == 0.0 && float.abs() < 9.0e15)
                .map(|float| float as i64)
        }),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(integer) if (min..=max).contains(&integer) => Ok(integer.to_string()),
        Some(integer) => Err(format!("{integer} is out of range [{min}, {max}]")),
        None => Err(format!("expected an integer, got {}", json_kind(value))),
    }
}

/// Postgres array literal (`{"a","b",NULL}`).
fn array_literal(elements: &[Option<String>]) -> String {
    let items: Vec<String> = elements
        .iter()
        .map(|element| match element {
            Some(text) => format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"")),
            None => "NULL".to_owned(),
        })
        .collect();
    format!("{{{}}}", items.join(","))
}

/// Deterministic digest of `parts`.
pub(super) fn digest(parts: &[&str]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hasher.finalize().into()
}

/// Unsigned integer taken from a digest.
pub(super) fn digest_u64(digest: &[u8; 32]) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(bytes)
}

/// UUID v5 derived from `parts`.
pub(super) fn derived_uuid(parts: &[&str]) -> Uuid {
    Uuid::new_v5(&UUID_NAMESPACE, &digest(parts))
}

/// Deterministic generated value for an unset NOT NULL column without a default.
fn generate(table: &Table, key: &str, column: &Column) -> Result<String, MappingError> {
    let seed = digest(&[&table.name, key, &column.name]);
    let number = digest_u64(&seed);
    let cannot = || MappingError::CannotGenerate {
        table: table.name.clone(),
        key: key.to_owned(),
        column: column.name.clone(),
        sql_type: column.sql_type.clone(),
    };
    let scalar = match &column.kind {
        ColumnKind::Array(_) => return Ok("{}".to_owned()),
        ColumnKind::Scalar(scalar) => scalar,
    };
    let generated = match scalar {
        ScalarType::Int2 => (number % 10_000 + 1).to_string(),
        ScalarType::Int4 | ScalarType::Int8 => (number % 1_000_000 + 1).to_string(),
        ScalarType::Numeric | ScalarType::Float => "0".to_owned(),
        ScalarType::Bool => "false".to_owned(),
        ScalarType::Text { max_length } => {
            let text = format!("{}_{:08x}", column.name, number >> 32);
            match max_length {
                Some(max) => text
                    .chars()
                    .rev()
                    .take(*max)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect(),
                None => text,
            }
        }
        ScalarType::Uuid => derived_uuid(&[&table.name, key, &column.name])
            .hyphenated()
            .to_string(),
        ScalarType::Date => "2000-01-01".to_owned(),
        ScalarType::Time => "00:00:00".to_owned(),
        ScalarType::Timestamp => "2000-01-01 00:00:00".to_owned(),
        ScalarType::Timestamptz => "2000-01-01T00:00:00+00:00".to_owned(),
        ScalarType::Json => "{}".to_owned(),
        ScalarType::Enum(labels) => labels.first().cloned().ok_or_else(cannot)?,
        ScalarType::Other(_) => return Err(cannot()),
    };
    Ok(generated)
}
