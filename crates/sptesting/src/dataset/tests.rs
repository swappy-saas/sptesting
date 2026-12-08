use serde_json::{Value, json};

use super::test_schema::library;
use super::*;
use crate::error::{ReferenceError, Suggestion};

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

fn build(scenario: Value) -> Result<Dataset, MappingError> {
    Dataset::build(&library(), &Relations::default(), &scenario)
}

/// Builds a scenario that is expected to be rejected and returns the error.
fn build_error(scenario: Value) -> MappingError {
    match build(scenario) {
        Err(error) => error,
        Ok(_) => panic!("the scenario should have been rejected"),
    }
}

fn value<'a>(dataset: &'a Dataset, table: &str, key: &str, column: &str) -> Option<&'a str> {
    dataset
        .rows
        .get(&RowKey::new(table, key))
        .and_then(|row| row.values.get(column))
        .and_then(|value| value.as_deref())
}

fn int_id(dataset: &Dataset, reference: &str) -> i64 {
    match dataset.id(reference) {
        Ok(Some(IdValue::Int(id))) => *id,
        other => panic!("{reference} has no integer id: {other:?}"),
    }
}

fn base_scenario() -> Value {
    json!({
        "libraries": { "central": { "name": "Central Library" } },
        "members": {
            "alice": {
                "library_id": "@pg.libraries.central",
                "name": "Alice",
                "email": "alice@central.example",
                "birth": "1990-05-04",
                "kind": "reader",
                "tags": ["fiction", "poetry"],
                "settings": { "theme": "dark" },
                "created_at": "2026-03-01T08:00:00+01:00",
                "pickup_time": "07:30",
            },
        },
    })
}

#[test]
fn rows_are_typed_and_references_resolved() -> TestResult {
    let dataset = build(base_scenario())?;
    let library_id = int_id(&dataset, "@pg.libraries.central");
    assert_eq!(
        value(&dataset, "members", "alice", "library_id"),
        Some(library_id.to_string().as_str())
    );
    assert_eq!(
        value(&dataset, "members", "alice", "birth"),
        Some("1990-05-04")
    );
    assert_eq!(
        value(&dataset, "members", "alice", "tags"),
        Some("{\"fiction\",\"poetry\"}")
    );
    assert_eq!(
        value(&dataset, "members", "alice", "settings"),
        Some("{\"theme\":\"dark\"}")
    );
    assert_eq!(
        value(&dataset, "members", "alice", "created_at"),
        Some("2026-03-01T08:00:00+01:00")
    );
    assert_eq!(
        value(&dataset, "members", "alice", "pickup_time"),
        Some("07:30:00")
    );
    // A column with a DEFAULT that is not written is left to the schema.
    assert!(
        !dataset.rows[&RowKey::new("members", "alice")]
            .values
            .contains_key("active")
    );
    Ok(())
}

#[test]
fn ids_are_deterministic_and_stable_when_rows_are_added() -> TestResult {
    let first = build(base_scenario())?;
    let again = build(base_scenario())?;
    assert_eq!(first.ids, again.ids);

    let mut extended = base_scenario();
    extended["members"]["aaa_first"] =
        json!({ "library_id": "@pg.libraries.central", "name": "Zed" });
    extended["libraries"]["other"] = json!({ "name": "Other" });
    let extended = build(extended)?;
    for (row_key, id) in &first.ids {
        assert_eq!(extended.ids.get(row_key), Some(id), "{row_key} moved");
    }
    let id = int_id(&first, "@pg.members.alice");
    assert!((1..=1 << 30).contains(&id));
    Ok(())
}

#[test]
fn uuid_primary_keys_are_v5() -> TestResult {
    let mut scenario = base_scenario();
    scenario["roles"] =
        json!({ "borrower": { "library_id": "@pg.libraries.central", "name": "Borrower" } });
    let dataset = build(scenario)?;
    match dataset.id("@pg.roles.borrower")? {
        Some(IdValue::Uuid(uuid)) => assert_eq!(uuid.get_version_num(), 5),
        other => panic!("unexpected id {other:?}"),
    }
    Ok(())
}

#[test]
fn unknown_field_and_table_suggest_the_closest_name() {
    let mut scenario = base_scenario();
    scenario["members"]["alice"]["emial"] = json!("x");
    let error = build_error(scenario);
    assert!(
        matches!(&error, MappingError::UnknownField { field, suggestion, .. }
            if field == "emial" && suggestion.0.as_deref() == Some("email")),
        "{error}"
    );

    let error = build_error(json!({ "member": {} }));
    assert_eq!(
        error,
        MappingError::UnknownTable {
            table: "member".to_owned(),
            suggestion: Suggestion(Some("members".to_owned())),
        }
    );
}

#[test]
fn values_are_validated_against_the_column_type() {
    let cases = [
        ("birth", json!("04/05/1990")),
        (
            "email",
            json!("a-very-long-email-address@library.example.org"),
        ),
        ("created_at", json!("2026-03-01 08:00:00")),
        ("tags", json!("fiction")),
        ("name", json!(12)),
    ];
    for (column, invalid) in cases {
        let mut scenario = base_scenario();
        scenario["members"]["alice"][column] = invalid;
        let error = build_error(scenario);
        assert!(
            matches!(&error, MappingError::InvalidValue { column: c, .. } if c == column),
            "{column}: {error}"
        );
    }

    let mut scenario = base_scenario();
    scenario["members"]["alice"]["kind"] = json!("studnt");
    let error = build_error(scenario);
    assert!(
        error.to_string().contains("did you mean `student`"),
        "{error}"
    );
}

#[test]
fn references_are_checked_against_foreign_keys() {
    let mut scenario = base_scenario();
    scenario["members"]["alice"]["mentor_id"] = json!("@pg.libraries.central");
    let error = build_error(scenario);
    assert!(
        matches!(&error, MappingError::ReferenceWrongTable { expected, found, .. }
            if expected == "members" && found == "libraries"),
        "{error}"
    );

    let mut scenario = base_scenario();
    scenario["members"]["alice"]["library_id"] = json!("@pg.libraries.centra");
    let error = build_error(scenario);
    assert!(
        error.to_string().contains("did you mean `central`"),
        "{error}"
    );
}

#[test]
fn references_work_in_text_and_array_columns() -> TestResult {
    let mut scenario = base_scenario();
    scenario["events"] = json!({
        "created": { "target": "@pg.members.alice", "member_ids": ["@pg.members.alice", 42, null] },
    });
    let dataset = build(scenario)?;
    let member = int_id(&dataset, "@pg.members.alice");
    assert_eq!(
        value(&dataset, "events", "created", "target"),
        Some(member.to_string().as_str())
    );
    assert_eq!(
        value(&dataset, "events", "created", "member_ids"),
        Some(format!("{{\"{member}\",\"42\",NULL}}").as_str())
    );
    Ok(())
}

#[test]
fn nested_children_are_linked_to_their_parent() -> TestResult {
    let mut scenario = base_scenario();
    scenario["members"]["alice"]["subscriptions"] = json!([
        { "start_date": "2026-01-01", "monthly_fee": 35 },
        { "start_date": "2027-01-01", "monthly_fee": "17.5" },
    ]);
    scenario["members"]["bruno"] = json!({
        "library_id": "@pg.libraries.central",
        "name": "Bruno",
        "subscriptions": { "annual_bruno": { "start_date": "2026-02-01" } },
    });
    let dataset = build(scenario)?;
    let alice = int_id(&dataset, "@pg.members.alice").to_string();
    assert_eq!(
        value(&dataset, "subscriptions", "members.alice.0", "member_id"),
        Some(alice.as_str())
    );
    assert_eq!(
        value(&dataset, "subscriptions", "members.alice.1", "monthly_fee"),
        Some("17.5")
    );
    let bruno = int_id(&dataset, "@pg.members.bruno").to_string();
    assert_eq!(
        value(&dataset, "subscriptions", "annual_bruno", "member_id"),
        Some(bruno.as_str())
    );
    Ok(())
}

#[test]
fn ambiguous_links_require_an_explicit_column() -> TestResult {
    let mut scenario = base_scenario();
    scenario["members"]["alice"]["loans"] = json!([{}]);
    let error = build_error(scenario);
    assert!(
        matches!(&error, MappingError::AmbiguousLinkForeignKey { columns, .. }
            if columns == "lender_id, borrower_id"),
        "{error}"
    );

    let mut scenario = base_scenario();
    scenario["members"]["bruno"] =
        json!({ "library_id": "@pg.libraries.central", "name": "Bruno" });
    scenario["members"]["alice"]["loans.lender_id"] =
        json!([{ "borrower_id": "@pg.members.bruno" }]);
    let dataset = build(scenario)?;
    let loan = RowKey::new("loans", "members.alice.lender_id.0");
    assert_eq!(
        dataset.rows[&loan].values["lender_id"].as_deref(),
        Some(int_id(&dataset, "@pg.members.alice").to_string().as_str())
    );

    let mut scenario = base_scenario();
    scenario["members"]["alice"]["loans.name"] = json!([]);
    assert!(matches!(
        build(scenario),
        Err(MappingError::NotALinkForeignKey { .. })
    ));
    Ok(())
}

#[test]
fn missing_required_values_are_generated_or_get_a_minimal_parent() -> TestResult {
    let dataset = build(json!({ "members": { "solo": {} } }))?;
    let parent = RowKey::new("libraries", "_auto");
    assert!(
        dataset.rows.contains_key(&parent),
        "minimal library created"
    );
    assert_eq!(
        value(&dataset, "members", "solo", "library_id"),
        Some(int_id(&dataset, "@pg.libraries._auto").to_string().as_str())
    );
    let generated_name =
        value(&dataset, "members", "solo", "name").ok_or("the name should be generated")?;
    assert!(generated_name.starts_with("name_"));
    assert!(value(&dataset, "libraries", "_auto", "name").is_some());
    // Nullable columns that are not written keep the schema's NULL default.
    assert!(
        !dataset.rows[&RowKey::new("members", "solo")]
            .values
            .contains_key("email")
    );
    Ok(())
}

#[test]
fn relation_aliases_create_link_rows() -> TestResult {
    let schema = library();
    let relations = Relations::from_json(
        &json!({ "members.roles": { "via": ["library_cards", "library_card_roles"], "target": "roles" } }),
        &schema,
    )?;
    let mut scenario = base_scenario();
    scenario["roles"] = json!({
        "borrower": { "library_id": "@pg.libraries.central", "name": "Borrower" },
        "manager": { "library_id": "@pg.libraries.central", "name": "Manager" },
    });
    scenario["members"]["alice"]["roles"] = json!(["@pg.roles.borrower", "@pg.roles.manager"]);
    let dataset = Dataset::build(&schema, &relations, &scenario)?;

    let link = RowKey::new("library_cards", "members.alice.roles");
    let member = int_id(&dataset, "@pg.members.alice").to_string();
    assert_eq!(
        dataset.rows[&link].values["member_id"].as_deref(),
        Some(member.as_str())
    );
    let link_id = int_id(&dataset, "@pg.library_cards.members.alice.roles").to_string();
    for role in ["borrower", "manager"] {
        let row = &dataset.rows
            [&RowKey::new("library_card_roles", format!("members.alice.roles.{role}"))];
        assert_eq!(
            row.values["library_card_id"].as_deref(),
            Some(link_id.as_str())
        );
        let role_id = dataset
            .id(&format!("@pg.roles.{role}"))?
            .ok_or("the role should have an id")?
            .to_sql_text();
        assert_eq!(row.values["role_id"].as_deref(), Some(role_id.as_str()));
    }

    scenario["members"]["alice"]["roles"] = json!(["@pg.libraries.central"]);
    assert!(matches!(
        Dataset::build(&schema, &relations, &scenario),
        Err(MappingError::AliasTargetMismatch { .. })
    ));
    Ok(())
}

#[test]
fn invalid_relations_are_rejected() {
    let schema = library();
    let Err(error) = Relations::from_json(
        &json!({ "members.loans": { "via": ["loans"], "target": "members" } }),
        &schema,
    ) else {
        panic!("the ambiguous relation should have been rejected");
    };
    assert!(
        error.to_string().contains("several foreign keys"),
        "{error}"
    );
}

#[test]
fn explicit_primary_keys_are_kept_and_duplicates_rejected() -> TestResult {
    let mut scenario = base_scenario();
    scenario["libraries"]["fixed"] = json!({ "id": 7, "name": "Fixed" });
    let dataset = build(scenario.clone())?;
    assert_eq!(int_id(&dataset, "@pg.libraries.fixed"), 7);

    scenario["libraries"]["other"] = json!({ "id": 7, "name": "Other" });
    assert!(matches!(
        build(scenario),
        Err(MappingError::DuplicatePrimaryKey { .. })
    ));
    Ok(())
}

#[test]
fn references_parse_only_the_explicit_form() {
    assert_eq!(
        parse_reference("@pg.members.alice"),
        Ok(Reference::Row {
            table: "members",
            key: "alice"
        })
    );
    assert_eq!(
        parse_reference("@pg.subscriptions.members.alice.0"),
        Ok(Reference::Row {
            table: "subscriptions",
            key: "members.alice.0"
        })
    );
    assert_eq!(
        parse_reference("@s3.assets.example.cover"),
        Ok(Reference::S3 {
            path: "assets.example.cover"
        })
    );
    assert_eq!(
        parse_reference("@redis.cache.session.alice"),
        Ok(Reference::Redis {
            database: "cache",
            entry: "session.alice"
        })
    );
    assert_eq!(
        parse_reference("@sftp.partner.orders.csv"),
        Ok(Reference::Sftp {
            server: "partner",
            file: "orders.csv"
        })
    );
    assert_eq!(
        parse_reference("@pennylane.customers.central"),
        Ok(Reference::Pennylane {
            collection: "customers",
            entry: "central"
        })
    );
    for malformed in [
        "members.alice",
        "@members",
        "@pg.members",
        "@pg.1members.x",
        "@.x",
        "@s3.bucket",
        "@s3..object",
        "@redis.cache",
        "@redis.1cache.entry",
        "@sftp.partner",
        "@sftp.1partner.orders",
        "@pennylane.customers",
        "@pennylane.customer-list.central",
    ] {
        assert_eq!(
            parse_reference(malformed),
            Err(ReferenceError::Invalid {
                reference: malformed.to_owned()
            }),
            "{malformed}"
        );
    }
}

#[test]
fn the_former_reference_form_suggests_the_namespaced_one() {
    let error = parse_reference("@clients.main").err();
    assert_eq!(
        error.map(|error| error.to_string()).as_deref(),
        Some(
            "unknown reference \"@clients.main\": references are namespaced, did you mean \"@pg.clients.main\"?"
        )
    );
}

#[test]
fn a_row_cannot_reference_an_s3_object_or_a_redis_entry() {
    for (reference, namespace, what, hint) in [
        (
            "@s3.covers.earthsea",
            "s3",
            "an S3 object",
            "write the key itself, e.g. `$.s3.<…>.key`",
        ),
        (
            "@redis.cache.session",
            "redis",
            "a Redis entry",
            "write the key itself, e.g. `$.redis.<…>.key`",
        ),
        (
            "@sftp.partner.orders",
            "sftp",
            "an SFTP file",
            "write the path itself, e.g. `$.sftp.<…>.path`",
        ),
        (
            "@pennylane.customers.central",
            "pennylane",
            "a Pennylane resource",
            "give the resource an `id` in the scenario and write that id",
        ),
    ] {
        let mut scenario = base_scenario();
        scenario["members"]["alice"]["email"] = json!(reference);
        assert_eq!(
            build_error(scenario),
            MappingError::Reference(ReferenceError::NotARow {
                reference: reference.to_owned(),
                namespace,
                what,
                hint,
            })
        );
    }
}

#[test]
fn a_scenario_with_the_former_reference_form_is_rejected() -> TestResult {
    let mut scenario = base_scenario();
    scenario["members"]["alice"]["library_id"] = json!("@libraries.central");
    match build(scenario) {
        Err(MappingError::Reference(ReferenceError::NotNamespaced { suggestion, .. })) => {
            assert_eq!(suggestion, "@pg.libraries.central");
        }
        other => panic!("unexpected result {other:?}"),
    }
    Ok(())
}
