//! Database writes: initial schema and the difference between two scenarios.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use sqlx::postgres::PgArguments;
use sqlx::query::Query;
use sqlx::{AssertSqlSafe, Connection, PgConnection, Postgres, Row as _};

use crate::config::read_file;
use crate::dataset::Row;
use crate::diff::Diff;
use crate::error::{Result, ScenarioError};
use crate::order::TableOrder;
use crate::schema::{Schema, Table, quote_ident};

/// Maximum number of parameters of a Postgres query.
const MAX_PARAMETERS: usize = 65_535;

/// Applies the schema file (psql meta-commands `\…` from a `pg_dump` are ignored).
pub async fn apply_schema(conn: &mut PgConnection, path: &Path) -> Result<()> {
    let content = read_file(path)?;
    let sql: String = String::from_utf8_lossy(&content)
        .lines()
        .filter(|line| !line.starts_with('\\'))
        .collect::<Vec<_>>()
        .join("\n");
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(conn)
        .await
        .map_err(|source| ScenarioError::SchemaApply {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(())
}

/// How to write the rows of a table that is part of a foreign-key cycle.
enum CycleMode<'s> {
    /// The columns that close the cycle (all nullable) are written as NULL, then set by UPDATE
    /// once all rows are in place.
    Deferred(Vec<&'s str>),
    /// A column that closes the cycle is NOT NULL: write with
    /// `session_replication_role = replica`, foreign keys checked afterwards.
    Replica,
}

/// Write mode of `table` if it is part of a cycle.
fn cycle_mode<'s>(table: &'s Table, order: &TableOrder) -> Option<CycleMode<'s>> {
    let component = order.components.get(&table.name)?;
    let columns: Vec<&str> = table
        .foreign_keys
        .iter()
        .filter(|fk| order.components.get(&fk.referenced_table) == Some(component))
        .flat_map(|fk| fk.columns.iter().map(String::as_str))
        .collect();
    let not_null = columns
        .iter()
        .any(|column| table.column(column).is_some_and(|column| !column.nullable));
    Some(if not_null {
        CycleMode::Replica
    } else {
        CycleMode::Deferred(columns)
    })
}

/// Deferred columns of table `name` (empty outside [`CycleMode::Deferred`] mode).
fn deferred_columns<'m, 's: 'm>(
    modes: &'m BTreeMap<&str, CycleMode<'s>>,
    name: &str,
) -> &'m [&'s str] {
    match modes.get(name) {
        Some(CycleMode::Deferred(columns)) => columns,
        Some(CycleMode::Replica) | None => &[],
    }
}

/// Row with the columns `columns` set to NULL (only those that are written).
fn without(row: &Row, columns: &[&str]) -> Row {
    let mut stripped = row.clone();
    for column in columns {
        if let Some(value) = stripped.values.get_mut(*column) {
            *value = None;
        }
    }
    stripped
}

/// Row to complete afterwards: deferred columns of `row`, row identified by `identity`.
struct Restore<'a> {
    table: &'a Table,
    columns: &'a [&'a str],
    identity: Row,
    row: &'a Row,
}

/// Applies `diff` in a transaction: inserts in foreign-key order, updates, then deletes in
/// reverse order, triggers included. In a table that is part of a cycle, the columns that close
/// the cycle are written last (see [`CycleMode`]); sequences are realigned to the written ids.
pub async fn apply_diff(
    conn: &mut PgConnection,
    schema: &Schema,
    scenario: &str,
    diff: &Diff<'_>,
) -> Result<()> {
    if diff.is_empty() {
        return Ok(());
    }
    let order = TableOrder::of(schema);
    let modes: BTreeMap<&str, CycleMode<'_>> = order
        .tables
        .iter()
        .filter_map(|name| {
            let table = schema.table(name)?;
            Some((name.as_str(), cycle_mode(table, &order)?))
        })
        .collect();
    let replica_tables: BTreeSet<&str> = modes
        .iter()
        .filter(|(_, mode)| matches!(mode, CycleMode::Replica))
        .map(|(name, _)| *name)
        .collect();
    let mut tx = conn.begin().await?;

    let mut inserts: BTreeMap<&str, Vec<&Row>> = BTreeMap::new();
    for (row_key, row) in &diff.inserts {
        inserts.entry(row_key.table.as_str()).or_default().push(row);
    }
    let mut updates: BTreeMap<&str, Vec<(&Row, &Row)>> = BTreeMap::new();
    for (row_key, before, after) in &diff.updates {
        updates
            .entry(row_key.table.as_str())
            .or_default()
            .push((before, after));
    }
    let mut deletes: BTreeMap<&str, Vec<&Row>> = BTreeMap::new();
    for (row_key, row) in &diff.deletes {
        deletes.entry(row_key.table.as_str()).or_default().push(row);
    }

    let mut restores: Vec<Restore<'_>> = Vec::new();
    for table_name in &order.tables {
        let Some(table) = schema.table(table_name) else {
            continue;
        };
        let replica = replica_tables.contains(table_name.as_str());
        let columns = deferred_columns(&modes, table_name);
        if let Some(rows) = inserts.get(table_name.as_str()) {
            set_replica(&mut tx, replica, true).await?;
            if columns.is_empty() {
                insert_rows(&mut tx, table, rows).await?;
            } else {
                let stripped: Vec<Row> = rows.iter().map(|row| without(row, columns)).collect();
                insert_rows(&mut tx, table, &stripped.iter().collect::<Vec<_>>()).await?;
                restores.extend(
                    stripped
                        .into_iter()
                        .zip(rows.iter())
                        .map(|(identity, row)| Restore {
                            table,
                            columns,
                            identity,
                            row,
                        }),
                );
            }
            set_replica(&mut tx, replica, false).await?;
        }
        if let Some(rows) = updates.get(table_name.as_str()) {
            set_replica(&mut tx, replica, true).await?;
            for (before, after) in rows {
                if columns.is_empty() {
                    update_row(&mut tx, table, before, after).await?;
                } else {
                    let stripped = without(after, columns);
                    update_row(&mut tx, table, before, &stripped).await?;
                    restores.push(Restore {
                        table,
                        columns,
                        identity: stripped,
                        row: after,
                    });
                }
            }
            set_replica(&mut tx, replica, false).await?;
        }
    }
    for restore in &restores {
        set_columns(
            &mut tx,
            restore.table,
            &restore.identity,
            restore.row,
            restore.columns,
        )
        .await?;
    }

    // Columns that close a cycle are cleared before any delete: reverse foreign-key order is
    // then enough.
    let mut emptied: BTreeMap<&str, Vec<Row>> = BTreeMap::new();
    for (table_name, rows) in &deletes {
        let columns = deferred_columns(&modes, table_name);
        let Some(table) = schema.table(table_name) else {
            continue;
        };
        if columns.is_empty() {
            continue;
        }
        for row in rows {
            let stripped = without(row, columns);
            set_columns(&mut tx, table, row, &stripped, columns).await?;
            emptied.entry(*table_name).or_default().push(stripped);
        }
    }
    for table_name in order.tables.iter().rev() {
        let (Some(table), Some(rows)) =
            (schema.table(table_name), deletes.get(table_name.as_str()))
        else {
            continue;
        };
        let replica = replica_tables.contains(table_name.as_str());
        set_replica(&mut tx, replica, true).await?;
        match emptied.get(table_name.as_str()) {
            Some(stripped) => {
                for row in stripped {
                    delete_row(&mut tx, table, row).await?;
                }
            }
            None => {
                for row in rows {
                    delete_row(&mut tx, table, row).await?;
                }
            }
        }
        set_replica(&mut tx, replica, false).await?;
    }

    check_replica_foreign_keys(&mut tx, schema, &replica_tables, scenario).await?;
    reset_sequences(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn set_replica(conn: &mut PgConnection, replica: bool, enabled: bool) -> Result<()> {
    if !replica {
        return Ok(());
    }
    let role = if enabled { "replica" } else { "origin" };
    sqlx::raw_sql(AssertSqlSafe(format!(
        "SET LOCAL session_replication_role = {role}"
    )))
    .execute(conn)
    .await?;
    Ok(())
}

/// Writes the columns `columns` of `row` (NULL included) onto the row identified by `identity`.
async fn set_columns(
    conn: &mut PgConnection,
    table: &Table,
    identity: &Row,
    row: &Row,
    columns: &[&str],
) -> Result<()> {
    let mut values = Vec::new();
    let mut assignments = Vec::new();
    for column in columns {
        if let Some(value) = row.values.get(*column) {
            values.push(value.clone());
            assignments.push(format!(
                "{} = {}",
                quote_ident(column),
                placeholder(values.len(), table, column)
            ));
        }
    }
    if assignments.is_empty() {
        return Ok(());
    }
    let condition = identity_condition(table, identity, &mut values);
    let sql = format!(
        "UPDATE {} SET {} WHERE {condition}",
        quote_ident(&table.name),
        assignments.join(", ")
    );
    bind_all(sqlx::query(AssertSqlSafe(sql)), &values)
        .execute(conn)
        .await?;
    Ok(())
}

/// Parameter `$n` cast to the column type.
fn placeholder(index: usize, table: &Table, column: &str) -> String {
    let sql_type = table
        .column(column)
        .map_or("text", |definition| definition.sql_type.as_str());
    format!("${index}::text::{sql_type}")
}

fn bind_all<'q>(
    mut query: Query<'q, Postgres, PgArguments>,
    values: &'q [Option<String>],
) -> Query<'q, Postgres, PgArguments> {
    for value in values {
        query = query.bind(value.as_deref());
    }
    query
}

/// Inserts grouped by column set, as multi-row queries.
async fn insert_rows(conn: &mut PgConnection, table: &Table, rows: &[&Row]) -> Result<()> {
    let overriding = if table.columns.iter().any(|column| column.identity) {
        " OVERRIDING SYSTEM VALUE"
    } else {
        ""
    };
    let mut groups: BTreeMap<Vec<&str>, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        let columns = row.values.keys().map(String::as_str).collect();
        groups.entry(columns).or_default().push(row);
    }
    for (columns, rows) in groups {
        if columns.is_empty() {
            for _ in &rows {
                sqlx::raw_sql(AssertSqlSafe(format!(
                    "INSERT INTO {} DEFAULT VALUES",
                    quote_ident(&table.name)
                )))
                .execute(&mut *conn)
                .await?;
            }
            continue;
        }
        let column_list = columns
            .iter()
            .map(|column| quote_ident(column))
            .collect::<Vec<_>>()
            .join(", ");
        for chunk in rows.chunks(MAX_PARAMETERS / columns.len()) {
            let mut tuples = Vec::with_capacity(chunk.len());
            let mut values = Vec::with_capacity(chunk.len() * columns.len());
            for row in chunk {
                let placeholders: Vec<String> = columns
                    .iter()
                    .map(|column| {
                        values.push(row.values.get(*column).cloned().flatten());
                        placeholder(values.len(), table, column)
                    })
                    .collect();
                tuples.push(format!("({})", placeholders.join(", ")));
            }
            let sql = format!(
                "INSERT INTO {} ({column_list}){overriding} VALUES {}",
                quote_ident(&table.name),
                tuples.join(", ")
            );
            bind_all(sqlx::query(AssertSqlSafe(sql)), &values)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// Condition identifying an existing row: its primary key if written, otherwise all its
/// written values.
fn identity_condition(table: &Table, row: &Row, values: &mut Vec<Option<String>>) -> String {
    let primary_key_written = !table.primary_key.is_empty()
        && table
            .primary_key
            .iter()
            .all(|column| row.values.contains_key(column));
    let columns: Vec<&str> = if primary_key_written {
        table.primary_key.iter().map(String::as_str).collect()
    } else {
        row.values.keys().map(String::as_str).collect()
    };
    columns
        .into_iter()
        .map(|column| {
            values.push(row.values.get(column).cloned().flatten());
            format!(
                "{} IS NOT DISTINCT FROM {}",
                quote_ident(column),
                placeholder(values.len(), table, column)
            )
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

async fn update_row(
    conn: &mut PgConnection,
    table: &Table,
    before: &Row,
    after: &Row,
) -> Result<()> {
    let mut values = Vec::new();
    let mut assignments = Vec::new();
    for (column, value) in &after.values {
        values.push(value.clone());
        assignments.push(format!(
            "{} = {}",
            quote_ident(column),
            placeholder(values.len(), table, column)
        ));
    }
    for column in before.values.keys() {
        if !after.values.contains_key(column) {
            assignments.push(format!("{} = DEFAULT", quote_ident(column)));
        }
    }
    let condition = identity_condition(table, before, &mut values);
    let sql = format!(
        "UPDATE {} SET {} WHERE {condition}",
        quote_ident(&table.name),
        assignments.join(", ")
    );
    bind_all(sqlx::query(AssertSqlSafe(sql)), &values)
        .execute(conn)
        .await?;
    Ok(())
}

async fn delete_row(conn: &mut PgConnection, table: &Table, row: &Row) -> Result<()> {
    let mut values = Vec::new();
    let condition = identity_condition(table, row, &mut values);
    let sql = format!("DELETE FROM {} WHERE {condition}", quote_ident(&table.name));
    bind_all(sqlx::query(AssertSqlSafe(sql)), &values)
        .execute(conn)
        .await?;
    Ok(())
}

/// Checks the foreign keys of tables written without enforcement (`replica`).
async fn check_replica_foreign_keys(
    conn: &mut PgConnection,
    schema: &Schema,
    replica_tables: &BTreeSet<&str>,
    scenario: &str,
) -> Result<()> {
    let mut checks = Vec::new();
    for table_name in replica_tables {
        let Some(table) = schema.table(table_name) else {
            continue;
        };
        for fk in &table.foreign_keys {
            let not_null = fk
                .columns
                .iter()
                .map(|column| format!("c.{} IS NOT NULL", quote_ident(column)))
                .collect::<Vec<_>>()
                .join(" AND ");
            let matches = fk
                .columns
                .iter()
                .zip(&fk.referenced_columns)
                .map(|(column, referenced)| {
                    format!("p.{} = c.{}", quote_ident(referenced), quote_ident(column))
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            checks.push((
                table.name.clone(),
                fk.name.clone(),
                format!(
                    "SELECT count(*) AS violations FROM {} c WHERE {not_null} AND NOT EXISTS (SELECT 1 FROM {} p WHERE {matches})",
                    quote_ident(&table.name),
                    quote_ident(&fk.referenced_table)
                ),
            ));
        }
    }
    for (table, constraint, sql) in checks {
        let row = sqlx::query(AssertSqlSafe(sql))
            .fetch_one(&mut *conn)
            .await?;
        let count: i64 = row.try_get("violations")?;
        if count > 0 {
            return Err(ScenarioError::ForeignKeyViolation {
                scenario: scenario.to_owned(),
                table,
                constraint,
                count,
            });
        }
    }
    Ok(())
}

/// Realigns each sequence owned by a column to the maximum of that column.
async fn reset_sequences(conn: &mut PgConnection) -> Result<()> {
    let rows = sqlx::query(
        r#"
        -- sptesting:owned_sequences
        SELECT quote_ident(sn.nspname) || '.' || quote_ident(s.relname) AS sequence_name,
               c.relname::text AS table_name,
               a.attname::text AS column_name
        FROM pg_depend d
        JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
        JOIN pg_namespace sn ON sn.oid = s.relnamespace
        JOIN pg_class c ON c.oid = d.refobjid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.refobjsubid
        WHERE d.classid = 'pg_class'::regclass
          AND d.refclassid = 'pg_class'::regclass
          AND d.deptype IN ('a', 'i')
          AND n.nspname = 'public'
        ORDER BY 1
        "#,
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut statements = Vec::with_capacity(rows.len());
    for row in rows {
        let sequence: String = row.try_get("sequence_name")?;
        let table: String = row.try_get("table_name")?;
        let column: String = row.try_get("column_name")?;
        let column = quote_ident(&column);
        statements.push(format!(
            "SELECT setval('{}', COALESCE(MAX({column}), 1), MAX({column}) IS NOT NULL) FROM {}",
            sequence.replace('\'', "''"),
            quote_ident(&table)
        ));
    }
    if !statements.is_empty() {
        sqlx::raw_sql(AssertSqlSafe(statements.join(";\n")))
            .execute(conn)
            .await?;
    }
    Ok(())
}
