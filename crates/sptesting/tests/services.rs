//! In-memory service mocks of a test: push notifications, emails, Slack messages, SFTP servers
//! and the Pennylane API, on the `library/services` scenario of the fixture.
//!
//! Each test plays the application: a client trait of its own, implemented on a clone of the
//! mock, and code under test that only knows the trait.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use sptesting::{
    Access, Attachment, Mail, MailFailure, Mailbox, PennylaneCall, PennylaneError, PennylaneStore,
    Project, PushFailure, PushMessage, PushOutbox, ScenarioContext, ScenarioRefs, SftpError,
    SftpOperation, SftpStore, SlackFailure, SlackMessage, SlackOutbox, scenario,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

// --- Push notifications -----------------------------------------------------------------------

/// Push client of the application.
trait Notifier {
    /// `Ok(false)` when the token is no longer valid.
    fn notify(&self, token: &str, title: &str) -> Result<bool, String>;
}

impl Notifier for PushOutbox {
    fn notify(&self, token: &str, title: &str) -> Result<bool, String> {
        let message = PushMessage {
            token: token.to_owned(),
            title: Some(title.to_owned()),
            data: BTreeMap::from([("kind".to_owned(), "reminder".to_owned())]),
            ..PushMessage::default()
        };
        match self.send(message) {
            Ok(_) => Ok(true),
            Err(PushFailure::Unregistered | PushFailure::InvalidArgument) => Ok(false),
            Err(other) => Err(other.to_string()),
        }
    }
}

/// Code under test: notifies every device, and returns the tokens to keep.
fn remind_devices(notifier: &impl Notifier, tokens: &[&str]) -> Result<Vec<String>, String> {
    let mut kept = Vec::new();
    for token in tokens {
        if notifier.notify(token, "Your book is due tomorrow")? {
            kept.push((*token).to_owned());
        }
    }
    Ok(kept)
}

#[scenario("library/services")]
async fn push_notifications_are_recorded_and_expired_tokens_dropped(
    ctx: ScenarioContext,
) -> TestResult {
    ctx.push().fail_token("expired", PushFailure::Unregistered);
    let kept = remind_devices(ctx.push(), &["phone", "expired", "tablet"])?;
    assert_eq!(kept, ["phone", "tablet"]);

    let sent = ctx.push().sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].title.as_deref(), Some("Your book is due tomorrow"));
    assert_eq!(
        sent[0].data.get("kind").map(String::as_str),
        Some("reminder")
    );
    assert_eq!(ctx.push().sent_to("tablet").len(), 1);
    assert!(ctx.push().sent_to("expired").is_empty());
    let rejected = ctx.push().rejected();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].0.token, "expired");
    assert_eq!(rejected[0].1, PushFailure::Unregistered);

    // A transient failure reaches the code under test once.
    ctx.push().clear();
    ctx.push().fail_next(PushFailure::Unavailable);
    assert_eq!(
        remind_devices(ctx.push(), &["phone"]),
        Err("UNAVAILABLE: the service is temporarily unavailable".to_owned())
    );
    assert_eq!(remind_devices(ctx.push(), &["phone"])?, ["phone"]);
    assert_eq!(ctx.push().sent_to("phone").len(), 1);
    Ok(())
}

// --- Emails -----------------------------------------------------------------------------------

/// Mailer of the application.
trait Mailer {
    fn deliver(&self, mail: Mail) -> Result<(), String>;
}

impl Mailer for Mailbox {
    fn deliver(&self, mail: Mail) -> Result<(), String> {
        self.send(mail).map_err(|failure| failure.to_string())
    }
}

/// Code under test: sends the monthly report of a library to its members.
fn send_report(mailer: &impl Mailer, recipients: &[&str]) -> Vec<String> {
    let mut failures = Vec::new();
    for recipient in recipients {
        let mail = Mail {
            from: "reports@library.test".to_owned(),
            to: vec![(*recipient).to_owned()],
            bcc: vec!["archive@library.test".to_owned()],
            reply_to: Some("desk@library.test".to_owned()),
            subject: "Monthly report".to_owned(),
            text: Some("See the attached report.".to_owned()),
            html: Some("<p>See the attached report.</p>".to_owned()),
            attachments: vec![Attachment {
                filename: "report.csv".to_owned(),
                content_type: "text/csv".to_owned(),
                bytes: b"loans;12".to_vec(),
            }],
            headers: BTreeMap::from([("X-Report".to_owned(), "monthly".to_owned())]),
            ..Mail::default()
        };
        if let Err(error) = mailer.deliver(mail) {
            failures.push(format!("{recipient}: {error}"));
        }
    }
    failures
}

#[scenario("library/services")]
async fn emails_are_recorded_and_failures_simulated(ctx: ScenarioContext) -> TestResult {
    ctx.mail().fail_recipient(
        "gone@members.test",
        MailFailure::new(550, "mailbox unavailable"),
    );
    let failures = send_report(
        ctx.mail(),
        &[
            "alice@members.test",
            "gone@members.test",
            "bruno@members.test",
        ],
    );
    assert_eq!(
        failures,
        ["gone@members.test: SMTP error 550: mailbox unavailable"]
    );
    let to_alice = ctx.mail().sent_to("alice@members.test");
    assert_eq!(to_alice.len(), 1);
    assert_eq!(to_alice[0].subject, "Monthly report");
    assert_eq!(to_alice[0].reply_to.as_deref(), Some("desk@library.test"));
    assert_eq!(to_alice[0].attachments[0].filename, "report.csv");
    assert_eq!(to_alice[0].attachments[0].bytes, b"loans;12");
    assert_eq!(
        to_alice[0].headers.get("X-Report").map(String::as_str),
        Some("monthly")
    );
    // A blind copy is a recipient too.
    assert_eq!(ctx.mail().sent_to("archive@library.test").len(), 2);
    assert_eq!(ctx.mail().rejected().len(), 1);

    ctx.mail()
        .fail_next(MailFailure::new(421, "service not available"));
    assert_eq!(
        send_report(ctx.mail(), &["alice@members.test"]),
        ["alice@members.test: SMTP error 421: service not available"]
    );
    assert_eq!(ctx.mail().sent().len(), 2);
    Ok(())
}

// --- Slack ------------------------------------------------------------------------------------

/// Slack client of the application.
trait Chat {
    fn say(&self, channel: &str, text: &str, thread: Option<&str>) -> Result<String, String>;
}

impl Chat for SlackOutbox {
    fn say(&self, channel: &str, text: &str, thread: Option<&str>) -> Result<String, String> {
        let message = SlackMessage {
            channel: channel.to_owned(),
            text: text.to_owned(),
            blocks: Some(
                json!([{ "type": "section", "text": { "type": "mrkdwn", "text": text } }]),
            ),
            thread_ts: thread.map(str::to_owned),
        };
        self.post(message).map_err(|failure| failure.error)
    }
}

/// Code under test: announces the late loans in a thread.
fn announce_late_loans(chat: &impl Chat, channel: &str, titles: &[&str]) -> Result<(), String> {
    let ts = chat.say(channel, "Late loans", None)?;
    for title in titles {
        chat.say(channel, title, Some(&ts))?;
    }
    Ok(())
}

/// Code under test: replaces the announcement with the loans still late.
fn refresh_announcement(
    slack: &SlackOutbox,
    channel: &str,
    ts: &str,
    titles: &[&str],
) -> Result<(), String> {
    let text = format!("Late loans: {}", titles.join(", "));
    slack
        .update(channel, ts, &text, None)
        .map_err(|failure| failure.error)
}

#[scenario("library/services")]
async fn slack_messages_are_updated_in_place(ctx: ScenarioContext) -> TestResult {
    announce_late_loans(ctx.slack(), "#loans", &["Earthsea"])?;
    let ts = ctx.slack().posted_in("#loans")[0].ts.clone();
    refresh_announcement(ctx.slack(), "#loans", &ts, &["Tombs"])?;
    assert_eq!(
        ctx.slack().posted_in("#loans")[0].message.text,
        "Late loans: Tombs"
    );
    assert_eq!(ctx.slack().posted().len(), 2);
    assert_eq!(ctx.slack().updates().len(), 1);
    assert_eq!(ctx.slack().updates()[0].previous_text, "Late loans");
    assert_eq!(
        refresh_announcement(ctx.slack(), "#loans", "1.000001", &[]),
        Err("message_not_found".to_owned())
    );
    assert_eq!(ctx.slack().rejected().len(), 1);
    Ok(())
}

#[scenario("library/services")]
async fn slack_messages_are_recorded_with_their_thread(ctx: ScenarioContext) -> TestResult {
    announce_late_loans(ctx.slack(), "#loans", &["Earthsea", "Tombs"])?;
    let posted = ctx.slack().posted_in("#loans");
    assert_eq!(posted.len(), 3);
    assert_eq!(posted[0].message.text, "Late loans");
    assert_eq!(posted[0].message.thread_ts, None);
    for reply in &posted[1..] {
        assert_eq!(
            reply.message.thread_ts.as_deref(),
            Some(posted[0].ts.as_str())
        );
    }
    assert!(posted[0].ts < posted[1].ts && posted[1].ts < posted[2].ts);
    assert_eq!(
        posted[1]
            .message
            .blocks
            .as_ref()
            .map(|blocks| blocks[0]["text"]["text"].clone()),
        Some(json!("Earthsea"))
    );

    ctx.slack()
        .fail_channel("#archived", SlackFailure::new("is_archived"));
    assert_eq!(
        announce_late_loans(ctx.slack(), "#archived", &["Earthsea"]),
        Err("is_archived".to_owned())
    );
    ctx.slack().fail_next(SlackFailure::new("ratelimited"));
    assert_eq!(
        announce_late_loans(ctx.slack(), "#loans", &[]),
        Err("ratelimited".to_owned())
    );
    assert_eq!(ctx.slack().posted().len(), 3);
    assert_eq!(ctx.slack().rejected().len(), 2);
    Ok(())
}

// --- SFTP -------------------------------------------------------------------------------------

/// SFTP client of the application, one connection per partner.
trait Transfer {
    fn download(&self, path: &str) -> Result<Vec<u8>, String>;
    fn upload(&self, path: &str, body: &[u8]) -> Result<(), String>;
    fn files(&self, directory: &str) -> Result<Vec<String>, String>;
    fn archive(&self, from: &str, to: &str) -> Result<(), String>;
}

struct SftpConnection {
    store: SftpStore,
    server: &'static str,
}

impl Transfer for SftpConnection {
    fn download(&self, path: &str) -> Result<Vec<u8>, String> {
        self.store
            .read(self.server, path)
            .map_err(|error| error.to_string())
    }

    fn upload(&self, path: &str, body: &[u8]) -> Result<(), String> {
        self.store
            .write(self.server, path, body)
            .map_err(|error| error.to_string())
    }

    fn files(&self, directory: &str) -> Result<Vec<String>, String> {
        self.store
            .list(self.server, directory)
            .map_err(|error| error.to_string())
    }

    fn archive(&self, from: &str, to: &str) -> Result<(), String> {
        self.store
            .rename(self.server, from, to)
            .map_err(|error| error.to_string())
    }
}

/// Code under test: imports the order files of `/in`, writes an acknowledgement for each one
/// in `/out` and moves it to `/done`.
fn import_orders(partner: &impl Transfer) -> Result<usize, String> {
    let mut lines = 0;
    for name in partner.files("/in")? {
        if !name.ends_with(".csv") {
            continue;
        }
        let body = partner.download(&format!("/in/{name}"))?;
        lines += String::from_utf8_lossy(&body).lines().skip(1).count();
        partner.upload(&format!("/out/{name}.ack"), b"ok")?;
        partner.archive(&format!("/in/{name}"), &format!("/done/{name}"))?;
    }
    Ok(lines)
}

#[derive(ScenarioRefs)]
struct ServiceRefs {
    #[scenario_ref("@sftp.partner.orders")]
    orders: String,
    #[scenario_ref("@sftp.archive.previous")]
    previous: String,
    #[scenario_ref("@pennylane.customers.central")]
    central: i64,
    #[scenario_ref("@pennylane.customers.branch")]
    branch: i32,
    #[scenario_ref("@pennylane.invoices.first")]
    invoice: String,
}

#[scenario("library/services")]
async fn sftp_files_are_prefilled_and_operations_recorded(
    ctx: ScenarioContext,
    refs: ServiceRefs,
) -> TestResult {
    assert_eq!(refs.orders, "/in/orders.csv");
    assert_eq!(refs.previous, "/2025/orders.csv");
    assert_eq!(
        ctx.sftp().peek_paths("partner"),
        ["/in/logo.bin", "/in/orders.csv"]
    );
    assert_eq!(
        ctx.sftp().peek("partner", "/in/logo.bin"),
        Some(vec![0, 1, 2, 255])
    );
    assert_eq!(
        ctx.sftp().peek("archive", "/2025/orders.csv"),
        Some(Vec::new())
    );

    let partner = SftpConnection {
        store: ctx.sftp().clone(),
        server: "partner",
    };
    assert_eq!(import_orders(&partner)?, 1);
    assert_eq!(
        ctx.sftp().peek_paths("partner"),
        ["/done/orders.csv", "/in/logo.bin", "/out/orders.csv.ack"]
    );
    assert_eq!(
        ctx.sftp().operations(),
        [
            SftpOperation::List {
                server: "partner".to_owned(),
                path: "/in".to_owned(),
            },
            SftpOperation::Read {
                server: "partner".to_owned(),
                path: "/in/orders.csv".to_owned(),
            },
            SftpOperation::Write {
                server: "partner".to_owned(),
                path: "/out/orders.csv.ack".to_owned(),
                body: b"ok".to_vec(),
            },
            SftpOperation::Rename {
                server: "partner".to_owned(),
                from: "/in/orders.csv".to_owned(),
                to: "/done/orders.csv".to_owned(),
            },
        ]
    );
    // The directory stays once its file is moved.
    assert_eq!(import_orders(&partner)?, 0);
    assert!(ctx.sftp().exists("partner", "/in")?);

    ctx.sftp().fail_next(SftpError::Failure {
        message: "connection refused".to_owned(),
    });
    assert_eq!(
        import_orders(&partner),
        Err("SFTP failure: connection refused".to_owned())
    );
    assert_eq!(
        partner.download("/in/missing.csv"),
        Err("no such file or directory `/in/missing.csv` on SFTP server `partner`".to_owned())
    );
    Ok(())
}

// --- Pennylane --------------------------------------------------------------------------------

/// Accounting client of the application.
trait Accounting {
    fn find_customer(&self, name: &str) -> Result<Option<i64>, String>;
    fn create_customer(&self, name: &str) -> Result<i64, String>;
    fn create_invoice(&self, customer_id: i64, amount: &str) -> Result<i64, String>;
}

impl Accounting for PennylaneStore {
    fn find_customer(&self, name: &str) -> Result<Option<i64>, String> {
        let customers = self
            .list_where("customers", "name", &json!(name))
            .map_err(|error| error.to_string())?;
        Ok(customers
            .first()
            .and_then(|customer| customer["id"].as_i64()))
    }

    fn create_customer(&self, name: &str) -> Result<i64, String> {
        self.create("customers", json!({ "name": name }))
            .map_err(|error| error.to_string())
    }

    fn create_invoice(&self, customer_id: i64, amount: &str) -> Result<i64, String> {
        self.create(
            "invoices",
            json!({ "customer_id": customer_id, "amount": amount }),
        )
        .map_err(|error| error.to_string())
    }
}

/// Code under test: invoices a library, creating its customer when needed.
fn invoice_library(accounting: &impl Accounting, name: &str, amount: &str) -> Result<i64, String> {
    let customer = match accounting.find_customer(name)? {
        Some(id) => id,
        None => accounting.create_customer(name)?,
    };
    accounting.create_invoice(customer, amount)
}

#[scenario("library/services")]
async fn pennylane_resources_are_prefilled_and_calls_recorded(
    ctx: ScenarioContext,
    refs: ServiceRefs,
) -> TestResult {
    assert_eq!((refs.central, refs.branch), (42, 1));
    assert_eq!(refs.invoice, "1");
    assert_eq!(
        ctx.pennylane().peek("invoices", 1),
        Some(json!({
            "id": 1,
            "customer_id": 42,
            "amount": "12.50",
            "lines": [{ "label": "Membership", "quantity": 2 }],
        }))
    );
    assert_eq!(
        ctx.pennylane().peek_all("customers"),
        [
            json!({ "id": 1, "name": "Branch library" }),
            json!({ "id": 42, "name": "Central library" }),
        ]
    );

    let accounting = ctx.pennylane().clone();
    let invoice = invoice_library(&accounting, "Central library", "30.00")?;
    assert_eq!(invoice, 2);
    let invoice = invoice_library(&accounting, "Night library", "5.00")?;
    assert_eq!(invoice, 3);
    assert_eq!(
        ctx.pennylane().peek("customers", 43),
        Some(json!({ "id": 43, "name": "Night library" }))
    );
    assert_eq!(
        ctx.pennylane().calls(),
        [
            PennylaneCall::List {
                collection: "customers".to_owned(),
                filter: Some(("name".to_owned(), json!("Central library"))),
            },
            PennylaneCall::Create {
                collection: "invoices".to_owned(),
                body: json!({ "customer_id": 42, "amount": "30.00" }),
            },
            PennylaneCall::List {
                collection: "customers".to_owned(),
                filter: Some(("name".to_owned(), json!("Night library"))),
            },
            PennylaneCall::Create {
                collection: "customers".to_owned(),
                body: json!({ "name": "Night library" }),
            },
            PennylaneCall::Create {
                collection: "invoices".to_owned(),
                body: json!({ "customer_id": 43, "amount": "5.00" }),
            },
        ]
    );

    let updated = accounting.update("invoices", invoice, json!({ "amount": "6.00" }))?;
    assert_eq!(updated["amount"], json!("6.00"));
    accounting.delete("invoices", invoice)?;
    assert_eq!(
        accounting.get("invoices", invoice),
        Err(PennylaneError::NotFound {
            collection: "invoices".to_owned(),
            id: 3,
        })
    );
    ctx.pennylane().fail_next(PennylaneError::Api {
        status: 429,
        message: "Too Many Requests".to_owned(),
    });
    assert_eq!(
        invoice_library(&accounting, "Central library", "1.00"),
        Err("Pennylane API error 429: Too Many Requests".to_owned())
    );
    Ok(())
}

// --- Isolation and sharing --------------------------------------------------------------------

/// Writes to every mock, through clones, from the code under test.
fn write_everything(ctx: &ScenarioContext, tag: &str) -> TestResult {
    ctx.push().clone().send(PushMessage {
        token: tag.to_owned(),
        ..PushMessage::default()
    })?;
    ctx.mail().clone().send(Mail {
        to: vec![format!("{tag}@members.test")],
        ..Mail::default()
    })?;
    ctx.slack().clone().post(SlackMessage {
        channel: tag.to_owned(),
        ..SlackMessage::default()
    })?;
    ctx.sftp()
        .clone()
        .write("partner", &format!("/out/{tag}"), tag)?;
    ctx.pennylane()
        .clone()
        .create("customers", json!({ "name": tag }))?;
    Ok(())
}

/// Two tests running at the same time each see their own mocks, prefilled from the scenario.
#[tokio::test]
async fn mocks_are_isolated_between_concurrent_tests() -> TestResult {
    let project = Project::from_env(Path::new(env!("CARGO_MANIFEST_DIR")))?;
    let run = |tag: &'static str| {
        project.run(
            "library/services",
            Access::ReadOnly,
            None,
            async move |ctx: ScenarioContext| -> TestResult {
                write_everything(&ctx, tag)?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert_eq!(ctx.push().sent().len(), 1);
                assert_eq!(ctx.push().sent_to(tag).len(), 1);
                assert_eq!(ctx.mail().sent().len(), 1);
                assert_eq!(ctx.mail().sent_to(&format!("{tag}@members.test")).len(), 1);
                assert_eq!(ctx.slack().posted().len(), 1);
                assert_eq!(ctx.slack().posted_in(tag).len(), 1);
                let outputs: Vec<String> = ctx
                    .sftp()
                    .peek_paths("partner")
                    .into_iter()
                    .filter(|path| path.starts_with("/out/"))
                    .collect();
                assert_eq!(outputs, [format!("/out/{tag}")]);
                assert_eq!(
                    ctx.pennylane().peek("customers", 43),
                    Some(json!({ "id": 43, "name": tag }))
                );
                assert_eq!(ctx.pennylane().peek("customers", 44), None);
                assert!(ctx.sftp().peek("partner", "/in/orders.csv").is_some());
                Ok(())
            },
        )
    };
    futures::join!(run("first"), run("second"));
    Ok(())
}

/// The mocks are shared by their clones across threads.
#[scenario("library/services", flavor = "multi_thread", worker_threads = 4)]
async fn mocks_are_shared_by_clones_across_threads(ctx: ScenarioContext) -> TestResult {
    let handles: Vec<_> = (0..8)
        .map(|thread| {
            let (push, pennylane) = (ctx.push().clone(), ctx.pennylane().clone());
            std::thread::spawn(move || {
                for index in 0..25 {
                    let token = format!("{thread}-{index}");
                    let pushed = push.send(PushMessage {
                        token: token.clone(),
                        ..PushMessage::default()
                    });
                    let created = pennylane.create("products", json!({ "sku": token }));
                    if pushed.is_err() || created.is_err() {
                        return false;
                    }
                }
                true
            })
        })
        .collect();
    for handle in handles {
        assert!(handle.join().map_err(|_| "thread panicked")?);
    }
    assert_eq!(ctx.push().sent().len(), 200);
    let ids: Vec<i64> = ctx
        .pennylane()
        .peek_all("products")
        .iter()
        .filter_map(|product| product["id"].as_i64())
        .collect();
    assert_eq!(ids, (1..=200).collect::<Vec<_>>());
    Ok(())
}

// --- Scenario errors --------------------------------------------------------------------------

/// An invalid `sftp` or `pennylane` namespace fails the tests of its scenario, with the
/// scenario.
#[tokio::test]
async fn invalid_service_namespaces_fail_their_scenario() -> TestResult {
    let temp = common::TempProject::new(&[
        (
            "bad_sftp",
            "{ sftp: { partner: { a: { path: '/in/a.csv', body: '' }, b: { path: '/in/a.csv/', body: '' } } } }",
        ),
        (
            "bad_pennylane",
            "{ pennylane: { invoices: { i: { customer_id: '@pennylane.customers.central' } } } }",
        ),
        (
            "bad_row",
            "{ pg: { libraries: { a: { name: '@sftp.partner.a' } } }, sftp: { partner: { a: { path: '/a', body: '' } } } }",
        ),
    ])?;
    let project = temp.open()?;
    let message = async |scenario: &str| -> Result<String, Box<dyn std::error::Error>> {
        match project
            .open_scenario(scenario, Access::ReadOnly, None)
            .await
        {
            Ok(_) => Err(format!("scenario `{scenario}` must be rejected").into()),
            Err(error) => Ok(error.to_string()),
        }
    };
    assert_eq!(
        message("bad_sftp").await?,
        "scenario `bad_sftp`: `@sftp.partner.a` and `@sftp.partner.b` have the same path `/in/a.csv`"
    );
    assert_eq!(
        message("bad_pennylane").await?,
        "scenario `bad_pennylane`: `@pennylane.invoices.i` references `@pennylane.customers.central`, which is not an entry of the `pennylane` namespace"
    );
    let row = message("bad_row").await?;
    assert!(
        row.contains("\"@sftp.partner.a\" names an SFTP file, not a row")
            && row.contains("$.sftp.<…>.path"),
        "{row}"
    );
    project.purge().await?;
    Ok(())
}
