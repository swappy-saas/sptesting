//! Native bridge (`cdylib`) that lets tests written in another language (Dart through
//! `dart:ffi`, Node, Python…) call an in-memory Rust HTTP application on a sptesting scenario.
//!
//! Enabled by the `ffi` cargo feature. The application implements [`FfiApp`]; the macro
//! [`export_ffi!`](crate::export_ffi) generates, in a `cdylib` crate, the `extern "C"` functions
//! the other language calls:
//!
//! | function | arguments | result (JSON) |
//! |---|---|---|
//! | `sptesting_open` | `root`, `scenario`, `today` (nullable, `YYYY-MM-DD`) | `{"session": <u64>}` |
//! | `sptesting_login` | `session`, `reference` (e.g. `@pg.members.alice`) | `{"token": "…"}` |
//! | `sptesting_request` | `session`, `request_json` | response, see below |
//! | `sptesting_outbox` | `session` | `{"push": […], "mail": […], "slack": […]}` |
//! | `sptesting_close` | `session` | `{"closed": true}` |
//! | `sptesting_free` | the pointer of a result | nothing |
//!
//! # Contract
//!
//! - **Strings**: arguments are NUL-terminated UTF-8 strings that stay owned by the caller.
//!   Every function except `sptesting_free` returns a NUL-terminated UTF-8 JSON string
//!   allocated by sptesting; the caller must release it with `sptesting_free` exactly once
//!   (and never with its own allocator). `sptesting_free(NULL)` does nothing.
//! - **Errors**: every failure, including a panic, is reported as `{"error": "<message>"}` in
//!   place of the result. Nothing unwinds across the FFI boundary.
//! - **Synchronous**: every function blocks the calling thread until the work is done (the
//!   work runs on a process-wide multi-thread tokio runtime created on first use). They can be
//!   called concurrently from several threads.
//! - **Sessions**: `sptesting_open` opens the scenario with [`Access::Mutable`] (a database
//!   copy of its own, plus Redis databases when the scenario has some), builds the application
//!   on it, and returns a session id. Sessions are independent. `sptesting_close` runs the same
//!   cleanup as [`Project::close_scenario`] (drops the copy, empties and returns the Redis
//!   databases) after the requests in flight finish; a session that is never closed leaves its
//!   copy to the cleanup of abandoned copies of the next processes. Using a session after its
//!   close is an error.
//! - **`sptesting_open`**: `root` is the directory the search of `sptesting.toml` starts from
//!   (see [`Project::from_env`]); the project of a root is opened once per process.
//! - **`sptesting_request`**: the request is
//!   `{"method": "POST", "url": "/members?x=1", "headers": {"content-type": "…"},
//!   "body_base64": "…"}` (`headers` and `body_base64` optional; `url` is a path with query, or a
//!   full URL); the response is `{"status": 201, "headers": {"content-type": "…"},
//!   "body_base64": "…"}`. Bodies are base64 (standard alphabet, padded) so multipart and
//!   binary content go through unchanged. Response headers that appear several times are joined
//!   with `, `. A request that cannot be built (unknown method, invalid URL, header or base64)
//!   is an `error`, not a response.
//! - **`sptesting_outbox`**: what the application sent through the mocks of the session, in
//!   order: `push` (`token`, `title`, `body`, `data`), `mail` (`from`, `to`, `cc`, `bcc`,
//!   `reply_to`, `subject`, `text`, `html`, `attachments` with `filename`, `content_type` and
//!   `body_base64`, `headers`) and `slack` (`ts`, `channel`, `text`, `blocks`, `thread_ts`).
//!   The application sends through the clones of `ctx.push()`, `ctx.mail()` and `ctx.slack()`
//!   it takes in [`FfiApp::build`].
//!
//! ```ignore
//! // Cargo.toml: crate-type = ["cdylib"], sptesting = { version = "0.7", features = ["ffi"] }
//! struct MyApp { /* router, state… */ }
//!
//! impl sptesting::ffi::FfiApp for MyApp {
//!     async fn build(ctx: &ScenarioContext) -> Result<Self, BoxError> { /* … */ }
//!     async fn handle(&self, request: Request<Bytes>) -> Response<Bytes> { /* … */ }
//!     async fn login(&self, ctx: &ScenarioContext, reference: &str) -> Result<String, BoxError> { /* … */ }
//! }
//!
//! sptesting::export_ffi!(MyApp);
//! ```

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString, c_char};
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::NaiveDate;
use futures::FutureExt;
pub use {bytes, http};

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::{Method, Request, Response, Uri};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::Runtime;
use tokio::sync::RwLock;

use crate::context::{Access, ScenarioContext};
use crate::error::ScenarioError;
use crate::project::Project;

/// Error type of the application hooks.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// In-memory HTTP application driven from another language, see the [module](self)
/// documentation.
pub trait FfiApp: Send + Sync + 'static {
    /// Builds the application on a freshly opened session: state, router… Clone from `ctx` what
    /// the application keeps (`ctx.db()`, `ctx.push()`, `ctx.mail()`, `ctx.slack()`,
    /// `ctx.redis_url(…)`…).
    fn build(ctx: &ScenarioContext) -> impl Future<Output = Result<Self, BoxError>> + Send
    where
        Self: Sized;

    /// Handles an HTTP request in memory.
    fn handle(&self, request: Request<Bytes>) -> impl Future<Output = Response<Bytes>> + Send;

    /// Authentication token of the row (or entry) `reference` of the scenario, e.g.
    /// `@pg.members.alice`.
    fn login(
        &self,
        ctx: &ScenarioContext,
        reference: &str,
    ) -> impl Future<Output = Result<String, BoxError>> + Send;
}

#[derive(Debug, thiserror::Error)]
enum FfiError {
    #[error("{0}")]
    Scenario(#[from] ScenarioError),
    #[error("argument `{name}` {reason}")]
    Argument {
        name: &'static str,
        reason: &'static str,
    },
    #[error("`today` is \"{value}\", expected a YYYY-MM-DD date")]
    InvalidToday { value: String },
    #[error("unknown session {session}")]
    UnknownSession { session: u64 },
    #[error("session {session} is closed")]
    SessionClosed { session: u64 },
    #[error("cannot start the tokio runtime: {0}")]
    Runtime(String),
    #[error("invalid request: {0}")]
    Request(String),
    #[error("{0}")]
    Application(String),
    #[error("panic: {0}")]
    Panic(String),
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Serialize)]
struct SessionBody {
    session: u64,
}

#[derive(Serialize)]
struct TokenBody {
    token: String,
}

#[derive(Serialize)]
struct ClosedBody {
    closed: bool,
}

#[derive(Deserialize)]
struct RequestBody {
    method: String,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body_base64: String,
}

#[derive(Serialize)]
struct ResponseBody {
    status: u16,
    headers: BTreeMap<String, String>,
    body_base64: String,
}

#[derive(Serialize)]
struct PushBody {
    token: String,
    title: Option<String>,
    body: Option<String>,
    data: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct AttachmentBody {
    filename: String,
    content_type: String,
    body_base64: String,
}

#[derive(Serialize)]
struct MailBody {
    from: String,
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
    reply_to: Option<String>,
    subject: String,
    text: Option<String>,
    html: Option<String>,
    attachments: Vec<AttachmentBody>,
    headers: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct SlackBody {
    ts: String,
    channel: String,
    text: String,
    blocks: Option<Value>,
    thread_ts: Option<String>,
}

#[derive(Serialize)]
struct OutboxBody {
    push: Vec<PushBody>,
    mail: Vec<MailBody>,
    slack: Vec<SlackBody>,
}

/// Opened scenario and application. The context is taken out of the lock by the close; every
/// other operation holds the read lock, so a close waits for the operations in flight.
struct Session<A> {
    project: Arc<Project>,
    app: A,
    ctx: RwLock<Option<ScenarioContext>>,
}

struct State<A> {
    runtime: Runtime,
    projects: Mutex<HashMap<PathBuf, Arc<Project>>>,
    sessions: Mutex<HashMap<u64, Arc<Session<A>>>>,
    next_session: AtomicU64,
}

impl<A: FfiApp> State<A> {
    fn new() -> Result<Self, FfiError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| FfiError::Runtime(error.to_string()))?;
        Ok(Self {
            runtime,
            projects: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            next_session: AtomicU64::new(1),
        })
    }

    fn project(&self, root: &str) -> Result<Arc<Project>, FfiError> {
        let mut projects = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        let key = PathBuf::from(root);
        if let Some(project) = projects.get(&key) {
            return Ok(project.clone());
        }
        let project = Arc::new(Project::from_env(Path::new(root))?);
        projects.insert(key, project.clone());
        Ok(project)
    }

    fn session(&self, session: u64) -> Result<Arc<Session<A>>, FfiError> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&session)
            .cloned()
            .ok_or(FfiError::UnknownSession { session })
    }

    async fn open(
        &self,
        root: &str,
        scenario: &str,
        today: Option<NaiveDate>,
    ) -> Result<u64, FfiError> {
        let project = self.project(root)?;
        let ctx = project
            .open_scenario(scenario, Access::Mutable, today)
            .await?;
        let built = AssertUnwindSafe(async { A::build(&ctx).await })
            .catch_unwind()
            .await;
        let failure = match built {
            Ok(Ok(app)) => return Ok(self.register(project, app, ctx)),
            Ok(Err(error)) => FfiError::Application(error.to_string()),
            Err(payload) => FfiError::Panic(panic_message(payload.as_ref())),
        };
        // The failure of the build is the one reported.
        let _ = project.close_scenario(ctx).await;
        Err(failure)
    }

    fn register(&self, project: Arc<Project>, app: A, ctx: ScenarioContext) -> u64 {
        let id = self.next_session.fetch_add(1, Ordering::Relaxed);
        let session = Session {
            project,
            app,
            ctx: RwLock::new(Some(ctx)),
        };
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, Arc::new(session));
        id
    }

    async fn login(&self, session_id: u64, reference: &str) -> Result<String, FfiError> {
        let session = self.session(session_id)?;
        let guard = session.ctx.read().await;
        let ctx = guard.as_ref().ok_or(FfiError::SessionClosed {
            session: session_id,
        })?;
        session
            .app
            .login(ctx, reference)
            .await
            .map_err(|error| FfiError::Application(error.to_string()))
    }

    async fn request(&self, session_id: u64, request: &str) -> Result<ResponseBody, FfiError> {
        let request = build_request(request)?;
        let session = self.session(session_id)?;
        let guard = session.ctx.read().await;
        if guard.is_none() {
            return Err(FfiError::SessionClosed {
                session: session_id,
            });
        }
        let response = session.app.handle(request).await;
        Ok(response_body(&response))
    }

    async fn outbox(&self, session_id: u64) -> Result<OutboxBody, FfiError> {
        let session = self.session(session_id)?;
        let guard = session.ctx.read().await;
        let ctx = guard.as_ref().ok_or(FfiError::SessionClosed {
            session: session_id,
        })?;
        Ok(outbox_body(ctx))
    }

    async fn close(&self, session_id: u64) -> Result<(), FfiError> {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&session_id)
            .ok_or(FfiError::UnknownSession {
                session: session_id,
            })?;
        let ctx = session.ctx.write().await.take();
        if let Some(ctx) = ctx {
            session.project.close_scenario(ctx).await?;
        }
        Ok(())
    }
}

fn build_request(json: &str) -> Result<Request<Bytes>, FfiError> {
    let invalid = |reason: String| FfiError::Request(reason);
    let parsed: RequestBody =
        serde_json::from_str(json).map_err(|error| invalid(error.to_string()))?;
    let method = Method::from_bytes(parsed.method.as_bytes())
        .map_err(|_| invalid(format!("unknown method `{}`", parsed.method)))?;
    let uri: Uri = parsed
        .url
        .parse()
        .map_err(|_| invalid(format!("invalid url `{}`", parsed.url)))?;
    let body = STANDARD
        .decode(parsed.body_base64)
        .map_err(|error| invalid(format!("invalid body_base64: {error}")))?;
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Bytes::from(body))
        .map_err(|error| invalid(error.to_string()))?;
    for (name, value) in &parsed.headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| invalid(format!("invalid header name `{name}`")))?;
        let header_value = HeaderValue::from_str(value)
            .map_err(|_| invalid(format!("invalid value for the header `{name}`")))?;
        request.headers_mut().append(header_name, header_value);
    }
    Ok(request)
}

fn response_body(response: &Response<Bytes>) -> ResponseBody {
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in response.headers() {
        let value = String::from_utf8_lossy(value.as_bytes());
        match headers.get_mut(name.as_str()) {
            Some(existing) => {
                existing.push_str(", ");
                existing.push_str(&value);
            }
            None => {
                headers.insert(name.as_str().to_owned(), value.into_owned());
            }
        }
    }
    ResponseBody {
        status: response.status().as_u16(),
        headers,
        body_base64: STANDARD.encode(response.body()),
    }
}

fn outbox_body(ctx: &ScenarioContext) -> OutboxBody {
    OutboxBody {
        push: ctx
            .push()
            .sent()
            .into_iter()
            .map(|message| PushBody {
                token: message.token,
                title: message.title,
                body: message.body,
                data: message.data,
            })
            .collect(),
        mail: ctx
            .mail()
            .sent()
            .into_iter()
            .map(|mail| MailBody {
                from: mail.from,
                to: mail.to,
                cc: mail.cc,
                bcc: mail.bcc,
                reply_to: mail.reply_to,
                subject: mail.subject,
                text: mail.text,
                html: mail.html,
                attachments: mail
                    .attachments
                    .into_iter()
                    .map(|attachment| AttachmentBody {
                        filename: attachment.filename,
                        content_type: attachment.content_type,
                        body_base64: STANDARD.encode(attachment.bytes),
                    })
                    .collect(),
                headers: mail.headers,
            })
            .collect(),
        slack: ctx
            .slack()
            .posted()
            .into_iter()
            .map(|post| SlackBody {
                ts: post.ts,
                channel: post.message.channel,
                text: post.message.text,
                blocks: post.message.blocks,
                thread_ts: post.message.thread_ts,
            })
            .collect(),
    }
}

/// Reads an argument string.
///
/// # Safety
///
/// `ptr` is null or points to a NUL-terminated string valid for the duration of the call.
unsafe fn read_arg(ptr: *const c_char, name: &'static str) -> Result<Option<String>, FfiError> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: not null, and a valid NUL-terminated string by the contract of the caller.
    let text = unsafe { CStr::from_ptr(ptr) };
    text.to_str()
        .map(|text| Some(text.to_owned()))
        .map_err(|_| FfiError::Argument {
            name,
            reason: "is not valid UTF-8",
        })
}

/// Reads a mandatory argument string.
///
/// # Safety
///
/// Same as [`read_arg`].
unsafe fn read_required(ptr: *const c_char, name: &'static str) -> Result<String, FfiError> {
    // SAFETY: forwarded to the caller.
    unsafe { read_arg(ptr, name) }?.ok_or(FfiError::Argument {
        name,
        reason: "is null",
    })
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|message| (*message).to_owned())
        })
        .unwrap_or_else(|| "unknown panic".to_owned())
}

/// Runs `call`, turns a panic into an error and returns the JSON of the result as a C string
/// owned by the caller.
fn reply<T: Serialize>(call: impl FnOnce() -> Result<T, FfiError>) -> *mut c_char {
    let outcome = catch_unwind(AssertUnwindSafe(call))
        .unwrap_or_else(|payload| Err(FfiError::Panic(panic_message(payload.as_ref()))));
    let json = match outcome {
        Ok(value) => serde_json::to_string(&value),
        Err(error) => serde_json::to_string(&ErrorBody {
            error: error.to_string(),
        }),
    }
    .unwrap_or_else(|error| format!("{{\"error\":\"cannot serialize the result: {error}\"}}"));
    // A JSON text has no NUL byte (serde_json escapes it).
    CString::new(json).unwrap_or_default().into_raw()
}

/// State of the bridge of one application: the runtime, the projects and the sessions of the
/// process. Created by [`export_ffi!`](crate::export_ffi) as a `static`; its methods are the
/// bodies of the exported functions.
pub struct Bridge<A: FfiApp> {
    state: OnceLock<Result<State<A>, String>>,
}

impl<A: FfiApp> Default for Bridge<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: FfiApp> Bridge<A> {
    pub const fn new() -> Self {
        Self {
            state: OnceLock::new(),
        }
    }

    fn state(&self) -> Result<&State<A>, FfiError> {
        self.state
            .get_or_init(|| State::new().map_err(|error| error.to_string()))
            .as_ref()
            .map_err(|message| FfiError::Runtime(message.clone()))
    }

    /// Opens a session: see `sptesting_open`.
    ///
    /// # Safety
    ///
    /// Each pointer is null or points to a NUL-terminated string valid for the call.
    pub unsafe fn open(
        &self,
        root: *const c_char,
        scenario: *const c_char,
        today: *const c_char,
    ) -> *mut c_char {
        // SAFETY: forwarded to the caller.
        let arguments = unsafe {
            (
                read_required(root, "root"),
                read_required(scenario, "scenario"),
                read_arg(today, "today"),
            )
        };
        reply(|| {
            let (root, scenario, today) = (arguments.0?, arguments.1?, arguments.2?);
            let today = today
                .map(|value| {
                    NaiveDate::parse_from_str(&value, "%Y-%m-%d")
                        .map_err(|_| FfiError::InvalidToday { value })
                })
                .transpose()?;
            let state = self.state()?;
            let session = state
                .runtime
                .block_on(state.open(&root, &scenario, today))?;
            Ok(SessionBody { session })
        })
    }

    /// Token for a reference of the scenario: see `sptesting_login`.
    ///
    /// # Safety
    ///
    /// `reference` is null or points to a NUL-terminated string valid for the call.
    pub unsafe fn login(&self, session: u64, reference: *const c_char) -> *mut c_char {
        // SAFETY: forwarded to the caller.
        let reference = unsafe { read_required(reference, "reference") };
        reply(|| {
            let reference = reference?;
            let state = self.state()?;
            let token = state.runtime.block_on(state.login(session, &reference))?;
            Ok(TokenBody { token })
        })
    }

    /// Handles an HTTP request: see `sptesting_request`.
    ///
    /// # Safety
    ///
    /// `request_json` is null or points to a NUL-terminated string valid for the call.
    pub unsafe fn request(&self, session: u64, request_json: *const c_char) -> *mut c_char {
        // SAFETY: forwarded to the caller.
        let request = unsafe { read_required(request_json, "request_json") };
        reply(|| {
            let request = request?;
            let state = self.state()?;
            state.runtime.block_on(state.request(session, &request))
        })
    }

    /// What the application sent through the mocks: see `sptesting_outbox`.
    pub fn outbox(&self, session: u64) -> *mut c_char {
        reply(|| {
            let state = self.state()?;
            state.runtime.block_on(state.outbox(session))
        })
    }

    /// Closes a session: see `sptesting_close`.
    pub fn close(&self, session: u64) -> *mut c_char {
        reply(|| {
            let state = self.state()?;
            state.runtime.block_on(state.close(session))?;
            Ok(ClosedBody { closed: true })
        })
    }
}

/// Releases a string returned by the exported functions: see `sptesting_free`.
///
/// # Safety
///
/// `ptr` is null, or a pointer returned by one of the exported functions that was not freed yet.
pub unsafe fn free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        // SAFETY: allocated by `CString::into_raw` in `reply`, released once, by the contract of
        // the caller.
        drop(unsafe { CString::from_raw(ptr) });
    }
}

/// Generates the `extern "C"` functions of a `cdylib` for the application type `$app`
/// (an [`FfiApp`]): `sptesting_open`, `sptesting_login`, `sptesting_request`,
/// `sptesting_outbox`, `sptesting_close` and `sptesting_free`. Call it once per crate; the
/// contract is described in [`sptesting::ffi`](crate::ffi).
#[macro_export]
macro_rules! export_ffi {
    ($app:ty) => {
        #[doc(hidden)]
        static __SPTESTING_BRIDGE: $crate::ffi::Bridge<$app> = $crate::ffi::Bridge::new();

        /// Opens a session on a scenario and returns `{"session": <id>}`.
        ///
        /// # Safety
        ///
        /// `root` and `scenario` point to NUL-terminated UTF-8 strings, `today` is null or
        /// points to one; the caller frees the result with `sptesting_free`.
        #[allow(clippy::missing_safety_doc)]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn sptesting_open(
            root: *const ::std::ffi::c_char,
            scenario: *const ::std::ffi::c_char,
            today: *const ::std::ffi::c_char,
        ) -> *mut ::std::ffi::c_char {
            // SAFETY: forwarded to the caller.
            unsafe { __SPTESTING_BRIDGE.open(root, scenario, today) }
        }

        /// Returns `{"token": "…"}` for a reference of the scenario.
        ///
        /// # Safety
        ///
        /// `reference` points to a NUL-terminated UTF-8 string; the caller frees the result
        /// with `sptesting_free`.
        #[allow(clippy::missing_safety_doc)]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn sptesting_login(
            session: u64,
            reference: *const ::std::ffi::c_char,
        ) -> *mut ::std::ffi::c_char {
            // SAFETY: forwarded to the caller.
            unsafe { __SPTESTING_BRIDGE.login(session, reference) }
        }

        /// Handles an HTTP request given as JSON and returns the response as JSON.
        ///
        /// # Safety
        ///
        /// `request_json` points to a NUL-terminated UTF-8 string; the caller frees the
        /// result with `sptesting_free`.
        #[allow(clippy::missing_safety_doc)]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn sptesting_request(
            session: u64,
            request_json: *const ::std::ffi::c_char,
        ) -> *mut ::std::ffi::c_char {
            // SAFETY: forwarded to the caller.
            unsafe { __SPTESTING_BRIDGE.request(session, request_json) }
        }

        /// Returns the push notifications, emails and Slack messages sent so far.
        #[unsafe(no_mangle)]
        pub extern "C" fn sptesting_outbox(session: u64) -> *mut ::std::ffi::c_char {
            __SPTESTING_BRIDGE.outbox(session)
        }

        /// Closes a session: drops its database copy and empties its Redis databases.
        #[unsafe(no_mangle)]
        pub extern "C" fn sptesting_close(session: u64) -> *mut ::std::ffi::c_char {
            __SPTESTING_BRIDGE.close(session)
        }

        /// Frees a string returned by the other functions.
        ///
        /// # Safety
        ///
        /// `ptr` is null or a result that was not freed yet.
        #[allow(clippy::missing_safety_doc)]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn sptesting_free(ptr: *mut ::std::ffi::c_char) {
            // SAFETY: forwarded to the caller.
            unsafe { $crate::ffi::free_string(ptr) }
        }
    };
}
