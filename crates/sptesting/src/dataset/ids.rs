//! Deterministic ids: a row's id depends only on its table and its key.
//!
//! Integer: `1 + h(table, key, attempt) mod range`, where `h` is a truncated SHA-256; on a
//! collision within the table the next attempt is used (keys are processed in order). UUID: v5
//! of the same triple. An explicitly written id (literal or `'@pg.<table>.<key>'`) is kept as is.
//! Adding a row therefore does not change the ids of the others (barring a collision, which is
//! unlikely given the range).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::flatten::Fields;
use super::values::{derived_uuid, digest, digest_u64, literal_text};
use super::{IdValue, RowKey, parse_row_reference};
use crate::error::{MappingError, Suggestion};
use crate::schema::{ColumnKind, ScalarType, Schema, Table};

/// Ranges of generated integer ids: wide enough to make collisions unlikely, bounded to
/// leave headroom for sequences that are resynchronized after loading.
const INT2_RANGE: u64 = 30_000;
const INT4_RANGE: u64 = 1 << 30;
const INT8_RANGE: u64 = 1 << 52;

pub(super) fn assign_ids(
    schema: &Schema,
    rows: &BTreeMap<RowKey, Fields>,
) -> Result<BTreeMap<RowKey, IdValue>, MappingError> {
    let mut ids: BTreeMap<RowKey, IdValue> = BTreeMap::new();
    let mut deferred: Vec<(RowKey, RowKey)> = Vec::new();

    for table in schema.tables.values() {
        let Some(primary_key) = table.single_primary_key() else {
            continue;
        };
        let ColumnKind::Scalar(scalar) = &primary_key.kind else {
            continue;
        };
        let table_rows: Vec<(&RowKey, &Fields)> = rows
            .iter()
            .filter(|(row_key, _)| row_key.table == table.name)
            .collect();
        let mut used: BTreeMap<IdValue, RowKey> = BTreeMap::new();
        let mut generated: Vec<&RowKey> = Vec::new();
        for (row_key, fields) in table_rows {
            match fields.get(&primary_key.name) {
                Some(Value::String(text)) if text.starts_with('@') => {
                    let target = parse_row_reference(text)
                        .map(|(target_table, target_key)| RowKey::new(target_table, target_key))
                        .map_err(|error| {
                            MappingError::from_reference(error, || {
                                MappingError::ReferenceUnknownTable {
                                    reference: text.clone(),
                                    suggestion: Suggestion(None),
                                }
                            })
                        })?;
                    deferred.push((row_key.clone(), target));
                }
                Some(value) => {
                    let text = literal_text(scalar, value).map_err(|reason| {
                        MappingError::InvalidValue {
                            table: table.name.clone(),
                            key: row_key.key.clone(),
                            column: primary_key.name.clone(),
                            sql_type: primary_key.sql_type.clone(),
                            reason,
                        }
                    })?;
                    let id = id_from_text(scalar, text);
                    claim(table, &mut used, id.clone(), row_key)?;
                    ids.insert(row_key.clone(), id);
                }
                None => generated.push(row_key),
            }
        }
        for row_key in generated {
            let mut attempt = 0u32;
            let id = loop {
                let Some(candidate) = generate_id(scalar, table, &row_key.key, attempt) else {
                    return Err(MappingError::CannotGenerate {
                        table: table.name.clone(),
                        key: row_key.key.clone(),
                        column: primary_key.name.clone(),
                        sql_type: primary_key.sql_type.clone(),
                    });
                };
                if !used.contains_key(&candidate) {
                    break candidate;
                }
                attempt += 1;
            };
            used.insert(id.clone(), row_key.clone());
            ids.insert(row_key.clone(), id);
        }
    }

    // Primary keys that are themselves references (1-1 tables): resolved in a chain.
    while !deferred.is_empty() {
        let before = deferred.len();
        deferred.retain(|(row_key, target)| match ids.get(target).cloned() {
            Some(id) => {
                ids.insert(row_key.clone(), id);
                false
            }
            None => true,
        });
        if deferred.len() == before {
            return Err(unresolved(schema, rows, &deferred));
        }
    }

    check_unique(&ids)?;
    Ok(ids)
}

fn claim(
    table: &Table,
    used: &mut BTreeMap<IdValue, RowKey>,
    id: IdValue,
    row_key: &RowKey,
) -> Result<(), MappingError> {
    if let Some(existing) = used.get(&id) {
        return Err(MappingError::DuplicatePrimaryKey {
            table: table.name.clone(),
            first: existing.key.clone(),
            second: row_key.key.clone(),
            value: id.to_sql_text(),
        });
    }
    used.insert(id, row_key.clone());
    Ok(())
}

fn id_from_text(scalar: &ScalarType, text: String) -> IdValue {
    match scalar {
        ScalarType::Int2 | ScalarType::Int4 | ScalarType::Int8 => text
            .parse::<i64>()
            .map(IdValue::Int)
            .unwrap_or(IdValue::Text(text)),
        ScalarType::Uuid => uuid::Uuid::parse_str(&text)
            .map(IdValue::Uuid)
            .unwrap_or(IdValue::Text(text)),
        _ => IdValue::Text(text),
    }
}

/// Id generated for attempt `attempt`; `None` if the key type cannot be generated.
fn generate_id(scalar: &ScalarType, table: &Table, key: &str, attempt: u32) -> Option<IdValue> {
    let attempt = attempt.to_string();
    let parts = [table.name.as_str(), key, attempt.as_str()];
    let int_in = |range: u64| {
        let value = 1 + digest_u64(&digest(&parts)) % range;
        i64::try_from(value).ok().map(IdValue::Int)
    };
    match scalar {
        ScalarType::Int2 => int_in(INT2_RANGE),
        ScalarType::Int4 => int_in(INT4_RANGE),
        ScalarType::Int8 => int_in(INT8_RANGE),
        ScalarType::Uuid => Some(IdValue::Uuid(derived_uuid(&parts))),
        ScalarType::Text { max_length } => {
            let hex: String = digest(&parts)
                .iter()
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let length = max_length.map_or(hex.len(), |max| max.min(hex.len()));
            Some(IdValue::Text(hex[..length].to_owned()))
        }
        _ => None,
    }
}

/// Error for reference primary keys that cannot be resolved.
fn unresolved(
    schema: &Schema,
    rows: &BTreeMap<RowKey, Fields>,
    deferred: &[(RowKey, RowKey)],
) -> MappingError {
    for (_, target) in deferred {
        if schema.table(&target.table).is_none() {
            return MappingError::ReferenceUnknownTable {
                reference: target.to_string(),
                suggestion: Suggestion::closest(&target.table, schema.table_names()),
            };
        }
        if !rows.contains_key(target) {
            let keys = rows
                .keys()
                .filter(|candidate| candidate.table == target.table)
                .map(|candidate| candidate.key.as_str());
            return MappingError::ReferenceUnknownRow {
                reference: target.to_string(),
                table: target.table.clone(),
                key: target.key.clone(),
                suggestion: Suggestion::closest(&target.key, keys),
            };
        }
        if schema
            .table(&target.table)
            .and_then(Table::single_primary_key)
            .is_none()
        {
            return MappingError::NotReferenceable {
                reference: target.to_string(),
                table: target.table.clone(),
            };
        }
    }
    let tables: BTreeSet<&str> = deferred.iter().map(|(row, _)| row.table.as_str()).collect();
    MappingError::CyclicPrimaryKeys {
        table: tables.into_iter().collect::<Vec<_>>().join(", "),
        keys: deferred
            .iter()
            .map(|(row, target)| format!("{row} -> {target}"))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// Two rows of the same table never share an id (including through a reference).
fn check_unique(ids: &BTreeMap<RowKey, IdValue>) -> Result<(), MappingError> {
    let mut seen: BTreeMap<(&str, &IdValue), &RowKey> = BTreeMap::new();
    for (row_key, id) in ids {
        if let Some(first) = seen.insert((row_key.table.as_str(), id), row_key) {
            return Err(MappingError::DuplicatePrimaryKey {
                table: row_key.table.clone(),
                first: first.key.clone(),
                second: row_key.key.clone(),
                value: id.to_sql_text(),
            });
        }
    }
    Ok(())
}
