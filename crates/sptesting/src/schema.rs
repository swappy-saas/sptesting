//! Schema description (tables, columns, keys) read from `pg_catalog`.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};

use crate::error::Result;

/// Postgres schema (the `public` schema) as the framework uses it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Schema {
    pub tables: BTreeMap<String, Table>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Table {
    pub name: String,
    /// Columns in table order.
    pub columns: Vec<Column>,
    /// Primary-key columns (empty if the table has none).
    pub primary_key: Vec<String>,
    pub foreign_keys: Vec<ForeignKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    /// Type as written by `format_type` (used for casts).
    pub sql_type: String,
    pub kind: ColumnKind,
    pub nullable: bool,
    pub default: Option<String>,
    /// `GENERATED ... AS IDENTITY` column.
    pub identity: bool,
    /// Computed column (`GENERATED ALWAYS AS (...) STORED`): never written.
    pub generated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ColumnKind {
    Scalar(ScalarType),
    Array(ScalarType),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ScalarType {
    Int2,
    Int4,
    Int8,
    Numeric,
    Float,
    Bool,
    /// `text`, `varchar(n)`, `char(n)`... with the maximum length, if any.
    Text {
        max_length: Option<usize>,
    },
    Uuid,
    Date,
    Time,
    Timestamp,
    Timestamptz,
    Json,
    /// Postgres enum and its values, in order.
    Enum(Vec<String>),
    /// Any other type: the value is passed to Postgres as is.
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
}

impl Schema {
    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables.get(name)
    }

    pub fn table_names(&self) -> impl Iterator<Item = &str> {
        self.tables.keys().map(String::as_str)
    }
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|column| column.name == name)
    }

    /// Primary-key column if the key is single-column.
    pub fn single_primary_key(&self) -> Option<&Column> {
        match self.primary_key.as_slice() {
            [column] => self.column(column),
            _ => None,
        }
    }

    /// Single-column foreign key held by `column`.
    pub fn single_column_foreign_key(&self, column: &str) -> Option<&ForeignKey> {
        self.foreign_keys
            .iter()
            .find(|fk| fk.columns.len() == 1 && fk.columns[0] == column)
    }

    /// Columns holding a single-column foreign key to `table`.
    pub fn link_columns_to(&self, table: &str) -> Vec<&str> {
        self.foreign_keys
            .iter()
            .filter(|fk| fk.referenced_table == table && fk.columns.len() == 1)
            .map(|fk| fk.columns[0].as_str())
            .collect()
    }
}

impl ScalarType {
    /// Scalar type from `pg_type` (`typname`, `typtype`) and `format_type`.
    fn from_catalog(
        typname: &str,
        typtype: &str,
        sql_type: &str,
        enum_labels: Option<&Vec<String>>,
    ) -> Self {
        if typtype == "e" {
            // An enum with no values has no row in `pg_enum`.
            return Self::Enum(enum_labels.cloned().unwrap_or_else(Vec::new));
        }
        match typname {
            "int2" => Self::Int2,
            "int4" => Self::Int4,
            "int8" => Self::Int8,
            "numeric" => Self::Numeric,
            "float4" | "float8" => Self::Float,
            "bool" => Self::Bool,
            "text" | "citext" | "name" => Self::Text { max_length: None },
            "varchar" | "bpchar" => Self::Text {
                max_length: parse_length(sql_type),
            },
            "uuid" => Self::Uuid,
            "date" => Self::Date,
            "time" => Self::Time,
            "timestamp" => Self::Timestamp,
            "timestamptz" => Self::Timestamptz,
            "json" | "jsonb" => Self::Json,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// Length `n` of `character varying(n)` / `character(n)`.
fn parse_length(sql_type: &str) -> Option<usize> {
    let start = sql_type.find('(')?;
    let end = sql_type[start..].find(')')? + start;
    sql_type[start + 1..end].parse().ok()
}

/// Reads the `public` schema of the connected database.
pub async fn introspect(conn: &mut PgConnection) -> Result<Schema> {
    let enum_rows = sqlx::query(
        r#"
        -- sptesting:introspect:enums
        SELECT e.enumtypid::int8 AS type_oid,
               array_agg(e.enumlabel::text ORDER BY e.enumsortorder) AS labels
        FROM pg_enum e
        GROUP BY e.enumtypid
        "#,
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut enums: HashMap<i64, Vec<String>> = HashMap::new();
    for row in enum_rows {
        enums.insert(row.try_get("type_oid")?, row.try_get("labels")?);
    }

    let column_rows = sqlx::query(
        r#"
        -- sptesting:introspect:columns
        SELECT c.relname::text AS table_name,
               a.attname::text AS column_name,
               format_type(a.atttypid, a.atttypmod) AS sql_type,
               (CASE WHEN t.typcategory = 'A' THEN et.oid ELSE t.oid END)::int8 AS scalar_oid,
               (CASE WHEN t.typcategory = 'A' THEN et.typname ELSE t.typname END)::text AS scalar_name,
               (CASE WHEN t.typcategory = 'A' THEN et.typtype ELSE t.typtype END)::text AS scalar_kind,
               t.typcategory = 'A' AS is_array,
               NOT a.attnotnull AS nullable,
               pg_get_expr(d.adbin, d.adrelid) AS default_expr,
               a.attidentity <> '' AS is_identity,
               a.attgenerated <> '' AS is_generated
        FROM pg_attribute a
        JOIN pg_class c ON c.oid = a.attrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_type t ON t.oid = a.atttypid
        LEFT JOIN pg_type et ON et.oid = t.typelem
        LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
        WHERE n.nspname = 'public'
          AND c.relkind IN ('r', 'p')
          AND NOT c.relispartition
          AND a.attnum > 0
          AND NOT a.attisdropped
        ORDER BY c.relname, a.attnum
        "#,
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut schema = Schema::default();
    for row in column_rows {
        let table_name: String = row.try_get("table_name")?;
        let sql_type: String = row.try_get("sql_type")?;
        let scalar_oid: i64 = row.try_get("scalar_oid")?;
        let scalar_name: String = row.try_get("scalar_name")?;
        let scalar_kind: String = row.try_get("scalar_kind")?;
        let is_array: bool = row.try_get("is_array")?;
        let scalar = ScalarType::from_catalog(
            &scalar_name,
            &scalar_kind,
            &sql_type,
            enums.get(&scalar_oid),
        );
        let column = Column {
            name: row.try_get("column_name")?,
            kind: if is_array {
                ColumnKind::Array(scalar)
            } else {
                ColumnKind::Scalar(scalar)
            },
            sql_type,
            nullable: row.try_get("nullable")?,
            default: row.try_get("default_expr")?,
            identity: row.try_get("is_identity")?,
            generated: row.try_get("is_generated")?,
        };
        schema
            .tables
            .entry(table_name.clone())
            .or_insert_with(|| Table {
                name: table_name,
                columns: Vec::new(),
                primary_key: Vec::new(),
                foreign_keys: Vec::new(),
            })
            .columns
            .push(column);
    }

    let primary_key_rows = sqlx::query(
        r#"
        -- sptesting:introspect:primary_keys
        SELECT c.relname::text AS table_name,
               ARRAY(
                   SELECT a.attname::text
                   FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, position)
                   JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum
                   ORDER BY k.position
               ) AS columns
        FROM pg_constraint con
        JOIN pg_class c ON c.oid = con.conrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND NOT c.relispartition AND con.contype = 'p'
        "#,
    )
    .fetch_all(&mut *conn)
    .await?;
    for row in primary_key_rows {
        let table_name: String = row.try_get("table_name")?;
        if let Some(table) = schema.tables.get_mut(&table_name) {
            table.primary_key = row.try_get("columns")?;
        }
    }

    let foreign_key_rows = sqlx::query(
        r#"
        -- sptesting:introspect:foreign_keys
        SELECT con.conname::text AS name,
               c.relname::text AS table_name,
               rc.relname::text AS referenced_table,
               ARRAY(
                   SELECT a.attname::text
                   FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, position)
                   JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum
                   ORDER BY k.position
               ) AS columns,
               ARRAY(
                   SELECT a.attname::text
                   FROM unnest(con.confkey) WITH ORDINALITY AS k(attnum, position)
                   JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.attnum
                   ORDER BY k.position
               ) AS referenced_columns
        FROM pg_constraint con
        JOIN pg_class c ON c.oid = con.conrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_class rc ON rc.oid = con.confrelid
        JOIN pg_namespace rn ON rn.oid = rc.relnamespace
        WHERE n.nspname = 'public'
          AND rn.nspname = 'public'
          AND NOT c.relispartition
          AND con.contype = 'f'
        ORDER BY c.relname, con.conname
        "#,
    )
    .fetch_all(&mut *conn)
    .await?;
    for row in foreign_key_rows {
        let table_name: String = row.try_get("table_name")?;
        if let Some(table) = schema.tables.get_mut(&table_name) {
            table.foreign_keys.push(ForeignKey {
                name: row.try_get("name")?,
                columns: row.try_get("columns")?,
                referenced_table: row.try_get("referenced_table")?,
                referenced_columns: row.try_get("referenced_columns")?,
            });
        }
    }
    Ok(schema)
}

/// Quotes a SQL identifier (`"name"`).
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varchar_length_is_parsed() {
        assert_eq!(parse_length("character varying(12)"), Some(12));
        assert_eq!(parse_length("text"), None);
        assert_eq!(
            ScalarType::from_catalog("varchar", "b", "character varying(5)", None),
            ScalarType::Text {
                max_length: Some(5)
            }
        );
    }

    #[test]
    fn identifiers_are_quoted() {
        assert_eq!(quote_ident("members"), "\"members\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
    }
}
