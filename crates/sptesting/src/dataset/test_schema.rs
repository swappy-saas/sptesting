//! Hand-built schemas for unit tests.

use crate::schema::{Column, ColumnKind, ForeignKey, ScalarType, Schema, Table};

pub fn column(name: &str, scalar: ScalarType, sql_type: &str) -> Column {
    Column {
        name: name.to_owned(),
        sql_type: sql_type.to_owned(),
        kind: ColumnKind::Scalar(scalar),
        nullable: true,
        default: None,
        identity: false,
        generated: false,
    }
}

pub fn not_null(mut column: Column) -> Column {
    column.nullable = false;
    column
}

pub fn with_default(mut column: Column, default: &str) -> Column {
    column.default = Some(default.to_owned());
    column
}

pub fn array(mut column: Column) -> Column {
    if let ColumnKind::Scalar(scalar) = column.kind {
        column.kind = ColumnKind::Array(scalar);
    }
    column
}

pub fn int_pk_table(name: &str) -> Table {
    Table {
        name: name.to_owned(),
        columns: vec![with_default(
            not_null(column("id", ScalarType::Int4, "integer")),
            "nextval('seq'::regclass)",
        )],
        primary_key: vec!["id".to_owned()],
        foreign_keys: Vec::new(),
    }
}

pub fn fk(table: &str, column: &str, referenced: &str) -> ForeignKey {
    ForeignKey {
        name: format!("{table}_{column}_fkey"),
        columns: vec![column.to_owned()],
        referenced_table: referenced.to_owned(),
        referenced_columns: vec!["id".to_owned()],
    }
}

fn table(name: &str, columns: Vec<Column>, foreign_keys: Vec<ForeignKey>) -> Table {
    let mut table = int_pk_table(name);
    table.columns.extend(columns);
    table.foreign_keys = foreign_keys;
    table
}

fn int(name: &str) -> Column {
    column(name, ScalarType::Int4, "integer")
}

fn text(name: &str) -> Column {
    column(name, ScalarType::Text { max_length: None }, "text")
}

/// Small "library" schema covering the mapping cases.
pub fn library() -> Schema {
    let mut schema = Schema::default();
    let tables = vec![
        table("libraries", vec![not_null(text("name"))], vec![]),
        table(
            "members",
            vec![
                not_null(int("library_id")),
                not_null(text("name")),
                column(
                    "email",
                    ScalarType::Text {
                        max_length: Some(30),
                    },
                    "character varying(30)",
                ),
                column("birth", ScalarType::Date, "date"),
                with_default(
                    not_null(column("active", ScalarType::Bool, "boolean")),
                    "true",
                ),
                column(
                    "kind",
                    ScalarType::Enum(vec!["reader".into(), "student".into(), "librarian".into()]),
                    "member_kind",
                ),
                array(text("tags")),
                column("settings", ScalarType::Json, "jsonb"),
                int("mentor_id"),
                column(
                    "created_at",
                    ScalarType::Timestamptz,
                    "timestamp with time zone",
                ),
                column("pickup_time", ScalarType::Time, "time without time zone"),
            ],
            vec![
                fk("members", "library_id", "libraries"),
                fk("members", "mentor_id", "members"),
            ],
        ),
        table(
            "subscriptions",
            vec![
                not_null(int("member_id")),
                not_null(column("start_date", ScalarType::Date, "date")),
                column("monthly_fee", ScalarType::Numeric, "numeric"),
            ],
            vec![fk("subscriptions", "member_id", "members")],
        ),
        Table {
            name: "roles".to_owned(),
            columns: vec![
                with_default(
                    not_null(column("id", ScalarType::Uuid, "uuid")),
                    "gen_random_uuid()",
                ),
                not_null(int("library_id")),
                not_null(text("name")),
            ],
            primary_key: vec!["id".to_owned()],
            foreign_keys: vec![fk("roles", "library_id", "libraries")],
        },
        table(
            "library_cards",
            vec![not_null(int("library_id")), not_null(int("member_id"))],
            vec![
                fk("library_cards", "library_id", "libraries"),
                fk("library_cards", "member_id", "members"),
            ],
        ),
        table(
            "library_card_roles",
            vec![
                not_null(int("library_card_id")),
                not_null(column("role_id", ScalarType::Uuid, "uuid")),
            ],
            vec![
                fk("library_card_roles", "library_card_id", "library_cards"),
                fk("library_card_roles", "role_id", "roles"),
            ],
        ),
        table(
            "loans",
            vec![not_null(int("lender_id")), not_null(int("borrower_id"))],
            vec![
                fk("loans", "lender_id", "members"),
                fk("loans", "borrower_id", "members"),
            ],
        ),
        table(
            "events",
            vec![text("target"), array(int("member_ids"))],
            vec![],
        ),
    ];
    for table in tables {
        schema.tables.insert(table.name.clone(), table);
    }
    schema
}
