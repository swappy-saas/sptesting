//! `#[scenario]` tests on the `tests/fixture` fixture (see the crate's `sptesting.toml`).

use chrono::{NaiveDate, NaiveTime, Utc};
use serde_json::json;
use sptesting::{ScenarioContext, ScenarioRefs, scenario};
use sqlx::Row;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[scenario("library")]
async fn scenario_rows_are_loaded_with_their_types(ctx: ScenarioContext) -> TestResult {
    let alice: i32 = ctx.id("@pg.members.alice");
    let row = sqlx::query(
        "SELECT first_name, upper_name, email, kind::text AS kind, birth_date, tags, settings, mentor_id, section_id
         FROM members WHERE id = $1",
    )
    .bind(alice)
    .fetch_one(ctx.db())
    .await?;
    assert_eq!(row.get::<String, _>("first_name"), "Alice");
    assert_eq!(row.get::<String, _>("upper_name"), "ALICE");
    assert_eq!(row.get::<String, _>("kind"), "reader", "enum default kept");
    assert_eq!(
        row.get::<NaiveDate, _>("birth_date"),
        NaiveDate::from_ymd_opt(1990, 5, 4).ok_or("date")?
    );
    assert_eq!(row.get::<Vec<String>, _>("tags"), ["night", "weekend"]);
    assert_eq!(
        row.get::<serde_json::Value, _>("settings"),
        json!({ "theme": "dark" })
    );
    assert_eq!(
        row.get::<Option<i32>, _>("mentor_id"),
        Some(ctx.id::<i32>("@pg.members.claire"))
    );
    assert_eq!(
        row.get::<Option<i32>, _>("section_id"),
        Some(ctx.id::<i32>("@pg.sections.fiction"))
    );

    // The sections <-> members cycle is loaded.
    let head: Option<i32> = sqlx::query_scalar("SELECT head_member_id FROM sections WHERE id = $1")
        .bind(ctx.id::<i32>("@pg.sections.fiction"))
        .fetch_one(ctx.db())
        .await?;
    assert_eq!(head, Some(ctx.id::<i32>("@pg.members.claire")));

    // Child rows (subscription) and numeric default.
    let (fee, pickup_time): (String, Option<NaiveTime>) = sqlx::query_as(
        "SELECT monthly_fee::text, pickup_time FROM subscriptions WHERE member_id = $1",
    )
    .bind(alice)
    .fetch_one(ctx.db())
    .await?;
    assert_eq!(fee, "35.00");
    assert_eq!(
        pickup_time.map(|time| time.to_string()).as_deref(),
        Some("07:30:00")
    );

    // References in a text column and in an array of ids.
    let (target, member_ids): (String, Vec<i32>) =
        sqlx::query_as("SELECT target, member_ids FROM audit_events")
            .fetch_one(ctx.db())
            .await?;
    assert_eq!(target, alice.to_string());
    assert_eq!(member_ids, [alice, ctx.id::<i32>("@pg.members.claire")]);
    Ok(())
}

#[scenario("library")]
async fn relation_alias_rows_link_members_to_roles(ctx: ScenarioContext) -> TestResult {
    let role: Uuid = ctx.id("@pg.roles.borrower");
    let roles: Vec<Uuid> = sqlx::query_scalar(
        "SELECT lcr.role_id FROM library_cards lc
         JOIN library_card_roles lcr ON lcr.library_card_id = lc.id
         WHERE lc.member_id = $1",
    )
    .bind(ctx.id::<i32>("@pg.members.alice"))
    .fetch_all(ctx.db())
    .await?;
    assert_eq!(roles, [role]);
    assert_eq!(role.get_version_num(), 5);
    // `library_cards.library_id` is required and not written: minimal parent `@libraries._auto`.
    let libraries: i64 = sqlx::query_scalar("SELECT count(*) FROM libraries")
        .fetch_one(ctx.db())
        .await?;
    assert_eq!(libraries, 2);
    Ok(())
}

#[scenario("library/arrival", today = "2026-03-01")]
async fn child_scenario_adds_rows_and_today_is_frozen(ctx: ScenarioContext) -> TestResult {
    let date = NaiveDate::from_ymd_opt(2026, 3, 1).ok_or("date")?;
    assert_eq!(ctx.today(), date);
    assert_eq!(ctx.now().to_rfc3339(), "2026-03-01T12:00:00+00:00");
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM members")
        .fetch_one(ctx.db())
        .await?;
    assert_eq!(members, 3);
    let borrower: i32 = sqlx::query_scalar("SELECT borrower_id FROM loans")
        .fetch_one(ctx.db())
        .await?;
    assert_eq!(borrower, ctx.id::<i32>("@pg.members.bruno"));
    let bruno_subscription: i64 = ctx.id("@pg.subscriptions.bruno_trial");
    let end: Option<NaiveDate> =
        sqlx::query_scalar("SELECT end_date FROM subscriptions WHERE id = $1")
            .bind(bruno_subscription)
            .fetch_one(ctx.db())
            .await?;
    assert_eq!(end, NaiveDate::from_ymd_opt(2026, 8, 31));
    Ok(())
}

#[scenario("library/departure")]
async fn child_scenario_updates_and_deletes_parent_rows(ctx: ScenarioContext) -> TestResult {
    let email: Option<String> = sqlx::query_scalar("SELECT email FROM members WHERE id = $1")
        .bind(ctx.id::<i32>("@pg.members.alice"))
        .fetch_one(ctx.db())
        .await?;
    assert_eq!(email.as_deref(), Some("alice@elsewhere.test"));
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_events")
        .fetch_one(ctx.db())
        .await?;
    assert_eq!(events, 0);
    Ok(())
}

#[scenario("library", mut)]
async fn mut_scenario_accepts_writes(ctx: ScenarioContext) -> TestResult {
    let library_id: i32 = ctx.id("@pg.libraries.central");
    let id: i32 = sqlx::query_scalar(
        "INSERT INTO members (library_id, first_name) VALUES ($1, 'New') RETURNING id",
    )
    .bind(library_id)
    .fetch_one(ctx.db())
    .await?;
    assert!(
        id > ctx
            .id::<i32>("@pg.members.alice")
            .max(ctx.id::<i32>("@pg.members.claire"))
    );
    sqlx::query("UPDATE members SET first_name = 'Changed' WHERE id = $1")
        .bind(ctx.id::<i32>("@pg.members.alice"))
        .execute(ctx.db())
        .await?;
    Ok(())
}

#[scenario("library")]
#[should_panic(expected = "add `mut`")]
async fn read_only_scenario_rejects_writes(ctx: ScenarioContext) -> TestResult {
    sqlx::query("UPDATE members SET first_name = 'X'")
        .execute(ctx.db())
        .await?;
    Ok(())
}

#[scenario("library")]
async fn today_defaults_to_the_real_clock(ctx: ScenarioContext) -> TestResult {
    assert_eq!(ctx.today(), Utc::now().date_naive());
    let skew = (Utc::now() - ctx.now()).num_seconds().abs();
    assert!(skew < 5, "now() is {skew}s away from the real clock");
    Ok(())
}

#[scenario("library")]
async fn default_flavor_is_current_thread(_ctx: ScenarioContext) -> TestResult {
    assert_eq!(
        tokio::runtime::Handle::current().runtime_flavor(),
        tokio::runtime::RuntimeFlavor::CurrentThread
    );
    Ok(())
}

#[scenario("library", flavor = "multi_thread")]
async fn multi_thread_flavor_allows_block_in_place(ctx: ScenarioContext) -> TestResult {
    assert_eq!(
        tokio::runtime::Handle::current().runtime_flavor(),
        tokio::runtime::RuntimeFlavor::MultiThread
    );
    let doubled = tokio::task::block_in_place(|| ctx.id::<i32>("@pg.libraries.central") * 2);
    assert_eq!(doubled, ctx.id::<i32>("@pg.libraries.central") * 2);
    Ok(())
}

#[scenario(
    "library",
    mut,
    today = "2026-03-01",
    flavor = "multi_thread",
    worker_threads = 2
)]
async fn worker_threads_is_forwarded_to_the_runtime(ctx: ScenarioContext) -> TestResult {
    assert_eq!(tokio::runtime::Handle::current().metrics().num_workers(), 2);
    assert_eq!(
        ctx.today(),
        NaiveDate::from_ymd_opt(2026, 3, 1).ok_or("invalid date")?
    );
    Ok(())
}

#[derive(ScenarioRefs)]
struct LibraryIds {
    #[scenario_ref("@pg.members.alice")]
    alice: i32,
    #[scenario_ref("@pg.roles.borrower")]
    borrower: Uuid,
    #[scenario_ref("@pg.libraries.central")]
    central_text: String,
}

#[scenario("library", mut)]
async fn refs_are_passed_as_second_argument(ctx: ScenarioContext, ids: LibraryIds) -> TestResult {
    assert_eq!(ids.alice, ctx.id::<i32>("@pg.members.alice"));
    assert_eq!(ids.borrower, ctx.id::<Uuid>("@pg.roles.borrower"));
    assert_eq!(
        ids.central_text,
        ctx.id::<i32>("@pg.libraries.central").to_string()
    );
    let first_name: String = sqlx::query_scalar("SELECT first_name FROM members WHERE id = $1")
        .bind(ids.alice)
        .fetch_one(ctx.db())
        .await?;
    assert_eq!(first_name, "Alice");
    Ok(())
}

#[scenario("library")]
async fn refs_accept_a_mutable_binding(ctx: ScenarioContext, mut ids: LibraryIds) {
    ids.alice += 0;
    assert_eq!(ids.alice, ctx.id::<i32>("@pg.members.alice"));
}

#[derive(ScenarioRefs)]
struct UnknownRow {
    #[scenario_ref("@pg.members.nobody")]
    _nobody: i32,
}

#[derive(ScenarioRefs)]
struct WrongType {
    #[scenario_ref("@pg.members.alice")]
    _alice: Uuid,
}

#[scenario("library")]
async fn unknown_ref_error_names_the_field_and_the_reference(ctx: ScenarioContext) -> TestResult {
    let message = UnknownRow::load(&ctx)
        .err()
        .ok_or("expected an error")?
        .to_string();
    assert!(message.contains("UnknownRow::_nobody"), "{message}");
    assert!(message.contains("\"@pg.members.nobody\""), "{message}");
    Ok(())
}

#[scenario("library")]
async fn the_former_reference_form_is_rejected_with_the_namespaced_form(
    ctx: ScenarioContext,
) -> TestResult {
    let message = ctx
        .try_id::<i32>("@members.alice")
        .err()
        .ok_or("expected an error")?
        .to_string();
    assert_eq!(
        message,
        "unknown reference \"@members.alice\": references are namespaced, did you mean \"@pg.members.alice\"?"
    );
    Ok(())
}

#[scenario("library")]
async fn an_unknown_s3_or_redis_reference_is_reported(ctx: ScenarioContext) -> TestResult {
    for reference in ["@s3.bucket.object", "@redis.cache.entry"] {
        let message = ctx
            .try_id::<String>(reference)
            .err()
            .ok_or("expected an error")?
            .to_string();
        assert!(
            message.starts_with(&format!("unknown reference \"{reference}\"")),
            "{message}"
        );
    }
    Ok(())
}

#[scenario("library")]
async fn unconvertible_ref_error_names_the_field_and_the_type(ctx: ScenarioContext) -> TestResult {
    let message = WrongType::load(&ctx)
        .err()
        .ok_or("expected an error")?
        .to_string();
    assert!(message.contains("WrongType::_alice"), "{message}");
    assert!(message.contains("`@pg.members.alice`"), "{message}");
    assert!(message.contains("Uuid"), "{message}");
    Ok(())
}

#[scenario("library")]
#[should_panic(expected = "UnknownRow::_nobody")]
async fn unknown_ref_as_second_argument_fails_the_test(_ctx: ScenarioContext, _ids: UnknownRow) {}
