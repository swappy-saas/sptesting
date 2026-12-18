//! Scenario opened by a test, and execution of a test on a scenario.

use std::any::{Any, type_name};
use std::fmt::Debug;
use std::future::Future;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveTime, TimeDelta, Utc};
use futures::FutureExt;
use sqlx::PgPool;
use tracing::warn;
use uuid::Uuid;

use crate::dataset::{Dataset, IdValue, Reference, parse_reference};
use crate::error::{Result, ScenarioError};
use crate::mail::Mailbox;
use crate::pennylane::PennylaneStore;
use crate::project::Project;
use crate::push::PushOutbox;
use crate::s3::S3Store;
use crate::sftp::SftpStore;
use crate::slack::SlackOutbox;
use crate::stores::Stores;
use crate::valkey::{self, RedisLease};

/// Access of a test to its database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Shared copy, read-only Postgres role.
    ReadOnly,
    /// Copy dedicated to the test, dropped at the end.
    Mutable,
}

/// Loaded scenario, as seen by a test.
pub struct ScenarioContext {
    pool: PgPool,
    dataset: Arc<Dataset>,
    stores: Arc<Stores>,
    s3: S3Store,
    sftp: SftpStore,
    pennylane: PennylaneStore,
    push: PushOutbox,
    mail: Mailbox,
    slack: SlackOutbox,
    redis: Option<RedisLease>,
    scenario: String,
    today: Option<NaiveDate>,
    database: String,
    access: Access,
}

/// Parts of an opened scenario, assembled by [`Project::open_scenario`].
pub(crate) struct OpenedScenario {
    pub pool: PgPool,
    pub dataset: Arc<Dataset>,
    pub stores: Arc<Stores>,
    pub redis: Option<RedisLease>,
    pub scenario: String,
    pub today: Option<NaiveDate>,
    pub database: String,
    pub access: Access,
}

/// Types into which the id of a row can be converted.
pub trait FromId: Sized {
    fn from_id(id: &IdValue) -> Option<Self>;
}

impl FromId for i16 {
    fn from_id(id: &IdValue) -> Option<Self> {
        match id {
            IdValue::Int(value) => Self::try_from(*value).ok(),
            IdValue::Uuid(_) | IdValue::Text(_) => None,
        }
    }
}

impl FromId for i32 {
    fn from_id(id: &IdValue) -> Option<Self> {
        match id {
            IdValue::Int(value) => Self::try_from(*value).ok(),
            IdValue::Uuid(_) | IdValue::Text(_) => None,
        }
    }
}

impl FromId for i64 {
    fn from_id(id: &IdValue) -> Option<Self> {
        match id {
            IdValue::Int(value) => Some(*value),
            IdValue::Uuid(_) | IdValue::Text(_) => None,
        }
    }
}

impl FromId for Uuid {
    fn from_id(id: &IdValue) -> Option<Self> {
        match id {
            IdValue::Uuid(value) => Some(*value),
            IdValue::Int(_) | IdValue::Text(_) => None,
        }
    }
}

impl FromId for String {
    fn from_id(id: &IdValue) -> Option<Self> {
        Some(id.to_sql_text())
    }
}

/// Set of scenario row ids loaded in one go and handed to a `#[scenario]` test as its second
/// argument.
///
/// Implement it with `#[derive(ScenarioRefs)]`: each field carries the reference of a row of
/// the scenario in `#[scenario_ref("@pg.<table>.<key>")]` and has the type of the column of that row
/// (any [`FromId`] type), or the reference of an S3 object or a Redis entry
/// (`@s3.<bucket>.<object>`, `@redis.<database>.<entry>`) and the type `String` (its key), of an
/// SFTP file (`@sftp.<server>.<file>`) and the type `String` (its path), or of a Pennylane
/// resource (`@pennylane.<collection>.<entry>`) and an integer type (its id).
///
/// ```ignore
/// #[derive(ScenarioRefs)]
/// struct Ids {
///     #[scenario_ref("@pg.members.alice")]
///     alice: i32,
///     #[scenario_ref("@pg.roles.borrower")]
///     borrower: Uuid,
/// }
///
/// #[scenario("library")]
/// async fn t(ctx: ScenarioContext, ids: Ids) { /* ids.alice, ids.borrower */ }
/// ```
///
/// The ids are loaded once the database is ready, before the test body runs. An unknown
/// reference, or an id that does not convert to the type of the field, fails the test with a
/// message naming the struct, the field and the reference.
pub trait ScenarioRefs: Sized {
    /// Resolves every field against the scenario of `ctx`.
    fn load(ctx: &ScenarioContext) -> Result<Self, ScenarioError>;
}

/// Value returned by the body of a test: `()` or `Result<(), E>` with `E: Debug`.
///
/// An `Err` fails the test like a panic would, with the `Debug` rendering of the error.
pub trait TestOutcome {
    /// `Err` carries the failure message.
    fn into_failure(self) -> Result<(), String>;
}

impl TestOutcome for () {
    fn into_failure(self) -> Result<(), String> {
        Ok(())
    }
}

impl<E: Debug> TestOutcome for Result<(), E> {
    fn into_failure(self) -> Result<(), String> {
        self.map_err(|error| format!("test returned an error: {error:?}"))
    }
}

impl ScenarioContext {
    pub(crate) fn new(opened: OpenedScenario) -> Self {
        Self {
            s3: S3Store::from_scenario(&opened.stores.s3),
            sftp: SftpStore::from_scenario(&opened.stores.sftp),
            pennylane: PennylaneStore::from_scenario(&opened.stores.pennylane),
            push: PushOutbox::default(),
            mail: Mailbox::default(),
            slack: SlackOutbox::default(),
            pool: opened.pool,
            dataset: opened.dataset,
            stores: opened.stores,
            redis: opened.redis,
            scenario: opened.scenario,
            today: opened.today,
            database: opened.database,
            access: opened.access,
        }
    }

    /// Pool connected to the database of the test.
    pub fn db(&self) -> &PgPool {
        &self.pool
    }

    /// Id of the row `@pg.<table>.<key>`, in the type of the column (`i32`, `i64`, `Uuid`…),
    /// key of the object `@s3.<bucket>.<object>` or of the entry `@redis.<database>.<entry>`
    /// (as a `String`), path of the file `@sftp.<server>.<file>` (as a `String`), or id of the
    /// resource `@pennylane.<collection>.<entry>` (as an integer, or a `String`).
    ///
    /// Panics if the reference is unknown or does not convert: that is a bug in the test. See
    /// [`ScenarioContext::try_id`] for the fallible variant.
    pub fn id<T: FromId>(&self, reference: &str) -> T {
        match self.try_id(reference) {
            Ok(value) => value,
            Err(error) => panic!("{error}"),
        }
    }

    /// Same as [`ScenarioContext::id`]; an error if the reference is unknown or does not
    /// convert.
    pub fn try_id<T: FromId>(&self, reference: &str) -> Result<T, ScenarioError> {
        let unknown = || ScenarioError::UnknownReference {
            reference: reference.to_owned(),
        };
        let key = match parse_reference(reference)? {
            Reference::Row { .. } => None,
            Reference::S3 { path } => Some(IdValue::Text(
                self.stores.s3_key(path).ok_or_else(unknown)?.to_owned(),
            )),
            Reference::Redis { database, entry } => Some(IdValue::Text(
                self.stores
                    .redis_key(database, entry)
                    .ok_or_else(unknown)?
                    .to_owned(),
            )),
            Reference::Sftp { server, file } => Some(IdValue::Text(
                self.stores
                    .sftp_path(server, file)
                    .ok_or_else(unknown)?
                    .to_owned(),
            )),
            Reference::Pennylane { collection, entry } => Some(IdValue::Int(
                self.stores
                    .pennylane_id(collection, entry)
                    .ok_or_else(unknown)?,
            )),
        };
        let id = match &key {
            Some(key) => key,
            None => self.dataset.id(reference)?.ok_or_else(unknown)?,
        };
        T::from_id(id).ok_or_else(|| ScenarioError::UnconvertibleReference {
            reference: reference.to_owned(),
            id: id.to_sql_text(),
            target: type_name::<T>(),
        })
    }

    /// In-memory S3 store of the test, prefilled from the `s3` namespace of the scenario.
    pub fn s3(&self) -> &S3Store {
        &self.s3
    }

    /// In-memory SFTP servers of the test, prefilled from the `sftp` namespace of the scenario.
    pub fn sftp(&self) -> &SftpStore {
        &self.sftp
    }

    /// In-memory Pennylane API of the test, prefilled from the `pennylane` namespace of the
    /// scenario.
    pub fn pennylane(&self) -> &PennylaneStore {
        &self.pennylane
    }

    /// Push notification outbox of the test, empty at the start.
    pub fn push(&self) -> &PushOutbox {
        &self.push
    }

    /// Mailbox of the test, empty at the start.
    pub fn mail(&self) -> &Mailbox {
        &self.mail
    }

    /// Slack outbox of the test, empty at the start.
    pub fn slack(&self) -> &SlackOutbox {
        &self.slack
    }

    /// URL (`redis://127.0.0.1:<port>/<db>`) of the Redis database `database` of the scenario:
    /// a logical database of the Valkey server of the process, filled from the scenario and
    /// dedicated to this test.
    ///
    /// Panics if the scenario has no such database. See [`ScenarioContext::try_redis_url`] for
    /// the fallible variant.
    pub fn redis_url(&self, database: &str) -> String {
        match self.try_redis_url(database) {
            Ok(url) => url,
            Err(error) => panic!("{error}"),
        }
    }

    /// Same as [`ScenarioContext::redis_url`]; an error if the scenario has no such database.
    pub fn try_redis_url(&self, database: &str) -> Result<String, ScenarioError> {
        self.redis
            .as_ref()
            .and_then(|lease| lease.url(database))
            .ok_or_else(|| ScenarioError::UnknownRedisDatabase {
                scenario: self.scenario.clone(),
                database: database.to_owned(),
            })
    }

    /// Current date of the test: the one of `today = "…"`, otherwise the real date (UTC).
    pub fn today(&self) -> NaiveDate {
        match self.today {
            Some(date) => date,
            None => Utc::now().date_naive(),
        }
    }

    /// Current instant of the test: frozen at noon UTC on the day of `today = "…"`, otherwise
    /// the real time. Build the clock injected into the tested code from it.
    pub fn now(&self) -> DateTime<Utc> {
        match self.today {
            Some(date) => date
                .and_time(NaiveTime::MIN + TimeDelta::hours(12))
                .and_utc(),
            None => Utc::now(),
        }
    }

    /// Name of the Postgres database of the test.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Access of the test to its database.
    pub fn access(&self) -> Access {
        self.access
    }
}

/// How the body of a test failed.
enum Failure {
    Panic(Box<dyn Any + Send>),
    Error(String),
}

impl Project {
    /// Closes a scenario opened by [`Project::open_scenario`], with the cleanup [`Project::run`]
    /// does at the end of a test: a `mut` copy is dropped and the Redis databases of the
    /// scenario are emptied and returned to the server.
    ///
    /// Both steps are always attempted and each failure is logged; the first error is returned.
    pub async fn close_scenario(&self, ctx: ScenarioContext) -> Result<()> {
        ctx.pool.close().await;
        self.release(ctx.access, &ctx.database, ctx.redis.as_ref())
            .await
    }

    /// Drops the `mut` copy `database` and empties the Redis databases of `redis`.
    async fn release(
        &self,
        access: Access,
        database: &str,
        redis: Option<&RedisLease>,
    ) -> Result<()> {
        let dropped = match access {
            Access::Mutable => self.drop_copy(database).await,
            Access::ReadOnly => Ok(()),
        };
        if let Err(error) = &dropped {
            warn!(%database, %error, "sptesting: cannot drop the test database");
        }
        let emptied = match redis {
            Some(redis) => valkey::release(redis).await,
            None => Ok(()),
        };
        if let Err(error) = &emptied {
            warn!(%error, "sptesting: cannot empty the Redis databases of the test");
        }
        dropped.and(emptied)
    }

    /// Runs `body` on the scenario `scenario` (`today` freezes the date of the context). A `mut`
    /// copy is dropped and the Redis databases are emptied at the end, even if `body` panics or
    /// returns an error; the failure is then propagated as a panic.
    pub async fn run<F, Fut>(
        &self,
        scenario: &str,
        access: Access,
        today: Option<NaiveDate>,
        body: F,
    ) where
        F: FnOnce(ScenarioContext) -> Fut,
        Fut: Future,
        Fut::Output: TestOutcome,
    {
        let opened = match self.open_scenario(scenario, access, today).await {
            Ok(opened) => opened,
            Err(error) => panic!("scenario `{scenario}`: {error}"),
        };
        let database = opened.database.clone();
        let redis = opened.redis.clone();
        let failure = match AssertUnwindSafe(body(opened)).catch_unwind().await {
            Ok(outcome) => outcome.into_failure().err().map(Failure::Error),
            Err(payload) => Some(Failure::Panic(payload)),
        };
        // `release` logs each failure.
        let _ = self.release(access, &database, redis.as_ref()).await;
        let Some(failure) = failure else {
            return;
        };
        let message = match &failure {
            Failure::Panic(payload) => panic_message(payload.as_ref()),
            Failure::Error(message) => Some(message.clone()),
        };
        if access == Access::ReadOnly
            && let Some(message) = message
                .as_deref()
                .filter(|message| is_write_refusal(message))
        {
            panic!(
                "{message}\n\nhint: this test writes to the database, which is read-only by default: add `mut`, e.g. #[scenario(\"{scenario}\", mut)]"
            );
        }
        match failure {
            Failure::Panic(payload) => resume_unwind(payload),
            Failure::Error(message) => panic!("{message}"),
        }
    }
}

/// Write refused to the read-only role (it has SELECT on every table of `public`): not a refusal
/// on a schema or a function, which `mut` would not fix.
fn is_write_refusal(message: &str) -> bool {
    message.contains("permission denied for table")
        || message.contains("permission denied for sequence")
}

fn panic_message(payload: &(dyn Any + Send)) -> Option<String> {
    payload.downcast_ref::<String>().cloned().or_else(|| {
        payload
            .downcast_ref::<&str>()
            .map(|message| (*message).to_owned())
    })
}
