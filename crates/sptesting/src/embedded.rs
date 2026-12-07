//! Servers run by sptesting itself, with their files under the cargo target directory
//! (`target/sptesting/`): the embedded Postgres server used when `DATABASE_URL` is not set, and
//! the downloads they need.
//!
//! The embedded Postgres server is shared by every test process of the machine that uses the
//! same target directory: the first one installs and starts it under a file lock, the others
//! find it running and connect to it. It keeps running after the tests (like a Postgres server
//! in a container); `pg_ctl stop -D target/sptesting/postgres/data` stops it, and the next test
//! process starts it again.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, PoisonError};
use std::time::Duration;

use flate2::read::GzDecoder;
use postgresql_embedded::{
    BOOTSTRAP_DATABASE, BOOTSTRAP_SUPERUSER, PostgreSQL, Settings, VersionReq,
};
use sha2::{Digest, Sha256};
use sqlx::{ConnectOptions, Connection};
use tracing::info;

use crate::error::{Result, ScenarioError};
use crate::graph::hex;

/// Version of the embedded Postgres server (binaries of the `postgresql_embedded` crate).
const POSTGRES_VERSION: &str = "=18.7.0";

/// Durability settings turned off: test data never needs to survive a crash of the server.
const POSTGRES_CONFIGURATION: [(&str, &str); 3] = [
    ("fsync", "off"),
    ("synchronous_commit", "off"),
    ("full_page_writes", "off"),
];

/// Delay allowed to each `initdb` / `pg_ctl` command (the first start also installs).
const POSTGRES_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Delay allowed to a connection that checks whether the server is up.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Directory of sptesting in the cargo target directory: `target/sptesting`.
///
/// The target directory is the ancestor of the test binary that holds `CACHEDIR.TAG`, which
/// cargo writes at its root (custom `--target-dir` and target triples included).
pub(crate) fn sptesting_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().map_err(|source| ScenarioError::Io {
        path: PathBuf::from("<current executable>"),
        source,
    })?;
    exe.ancestors()
        .find(|directory| directory.join("CACHEDIR.TAG").is_file())
        .map(|target| target.join("sptesting"))
        .ok_or(ScenarioError::TargetDirNotFound { exe })
}

pub(crate) fn io_error(path: &Path) -> impl FnOnce(io::Error) -> ScenarioError + '_ {
    move |source| ScenarioError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Takes an exclusive lock on the file `path` (created if needed), released when the returned
/// file is dropped. Blocks until the lock is free.
pub(crate) fn lock_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(io_error(path))?;
    file.lock().map_err(io_error(path))?;
    Ok(file)
}

/// Runs `work` on a dedicated thread with its own Tokio runtime: the setup of a shared server
/// must not depend on the runtime of the test that triggers it (each test has its own).
pub(crate) fn on_own_runtime<T, F, Fut>(work: F) -> std::thread::JoinHandle<Result<T>>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T>>,
{
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(io_error(Path::new("<tokio runtime>")))?
            .block_on(work())
    })
}

/// Joins a thread of [`on_own_runtime`]; `error` builds the error reported if it panicked.
pub(crate) fn join<T>(
    handle: std::thread::JoinHandle<Result<T>>,
    error: impl FnOnce(String) -> ScenarioError,
) -> Result<T> {
    handle
        .join()
        .unwrap_or_else(|_| Err(error("the setup thread panicked".to_owned())))
}

/// URL (superuser, `postgres` database) of the embedded Postgres server, installed and started
/// if needed. Its files are under `target/sptesting/postgres`, and it is shared by every test
/// process that uses this target directory.
pub fn embedded_postgres_url() -> Result<String> {
    static URL: Mutex<Option<String>> = Mutex::new(None);
    let mut url = URL.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(url) = url.as_ref() {
        return Ok(url.clone());
    }
    let started = join(on_own_runtime(start_postgres), |message| {
        ScenarioError::EmbeddedPostgres { message }
    })?;
    *url = Some(started.clone());
    Ok(started)
}

fn embedded_error(error: impl std::fmt::Display) -> ScenarioError {
    ScenarioError::EmbeddedPostgres {
        message: error.to_string(),
    }
}

/// Reuses the server started by another process, or installs and starts it (under the lock of
/// its directory).
async fn start_postgres() -> Result<String> {
    let directory = sptesting_dir()?.join("postgres");
    fs::create_dir_all(&directory).map_err(io_error(&directory))?;
    let lock = lock_file(&directory.join("lock"))?;
    let password_file = directory.join("password");
    let password = match fs::read_to_string(&password_file) {
        Ok(password) => password,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let password = uuid::Uuid::new_v4().simple().to_string();
            fs::write(&password_file, &password).map_err(io_error(&password_file))?;
            password
        }
        Err(error) => return Err(io_error(&password_file)(error)),
    };
    let data_dir = directory.join("data");
    if let Some(port) = running_port(&data_dir) {
        let url = server_url(&password, port);
        if is_reachable(&url).await {
            drop(lock);
            return Ok(url);
        }
    }
    let settings = Settings {
        releases_url: postgresql_archive::configuration::theseus::URL.to_owned(),
        version: VersionReq::parse(POSTGRES_VERSION).map_err(embedded_error)?,
        installation_dir: directory.join("install"),
        password_file,
        data_dir,
        host: "127.0.0.1".to_owned(),
        port: 0,
        username: BOOTSTRAP_SUPERUSER.to_owned(),
        password,
        temporary: false,
        timeout: Some(POSTGRES_COMMAND_TIMEOUT),
        configuration: POSTGRES_CONFIGURATION
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<HashMap<_, _>>(),
        trust_installation_dir: false,
        socket_dir: None,
    };
    let mut server = PostgreSQL::new(settings);
    server.setup().await.map_err(embedded_error)?;
    server.start().await.map_err(embedded_error)?;
    let url = server.settings().url(BOOTSTRAP_DATABASE);
    info!(
        port = server.settings().port,
        "sptesting: embedded Postgres server started"
    );
    // Dropping the handle would stop the server, which other test processes may already use.
    std::mem::forget(server);
    drop(lock);
    Ok(url)
}

fn server_url(password: &str, port: u16) -> String {
    format!("postgresql://{BOOTSTRAP_SUPERUSER}:{password}@127.0.0.1:{port}/{BOOTSTRAP_DATABASE}")
}

/// Port of the server whose `postmaster.pid` is in `data_dir` (its fourth line).
fn running_port(data_dir: &Path) -> Option<u16> {
    fs::read_to_string(data_dir.join("postmaster.pid"))
        .ok()?
        .lines()
        .nth(3)?
        .trim()
        .parse()
        .ok()
}

async fn is_reachable(url: &str) -> bool {
    let Ok(options) = url.parse::<sqlx::postgres::PgConnectOptions>() else {
        return false;
    };
    let connected =
        tokio::time::timeout(PROBE_TIMEOUT, options.disable_statement_logging().connect()).await;
    match connected {
        Ok(Ok(connection)) => connection.close().await.is_ok(),
        _ => false,
    }
}

/// Downloads `url` (HTTPS).
pub(crate) async fn download(url: &str) -> Result<Vec<u8>> {
    static CRYPTO_PROVIDER: Once = Once::new();
    // The ring provider, as `postgresql_embedded` installs it: its post-quantum key exchanges
    // do not matter for downloading binaries.
    #[allow(deprecated)]
    CRYPTO_PROVIDER.call_once(|| {
        // Already installed by another crate of the process: theirs is kept.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    let failed = |error: reqwest::Error| ScenarioError::Download {
        url: url.to_owned(),
        message: error.to_string(),
    };
    // Some servers (download.valkey.io) refuse requests without a user agent.
    let client = reqwest::Client::builder()
        .user_agent(concat!("sptesting/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(failed)?;
    let response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(failed)?;
    Ok(response.bytes().await.map_err(failed)?.to_vec())
}

/// Checks the SHA-256 checksum (hexadecimal) of a downloaded file.
pub(crate) fn verify_checksum(url: &str, bytes: &[u8], expected: &str) -> Result<()> {
    let actual = hex(&Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(expected.trim()) {
        Ok(())
    } else {
        Err(ScenarioError::ChecksumMismatch {
            url: url.to_owned(),
            expected: expected.trim().to_owned(),
            actual,
        })
    }
}

/// Extracts from a `.tar.gz` archive the file whose path ends with `suffix` to `destination`
/// (written next to it first, then renamed: a reader never sees a partial file).
pub(crate) fn extract_file(
    url: &str,
    archive: &[u8],
    suffix: &'static str,
    destination: &Path,
) -> Result<()> {
    let mut entries = tar::Archive::new(GzDecoder::new(archive));
    for entry in entries.entries().map_err(io_error(Path::new(url)))? {
        let mut entry = entry.map_err(io_error(Path::new(url)))?;
        let matches = entry
            .path()
            .map_err(io_error(Path::new(url)))?
            .to_string_lossy()
            .ends_with(suffix);
        if !matches {
            continue;
        }
        let partial = destination.with_extension(format!("partial-{}", std::process::id()));
        entry.unpack(&partial).map_err(io_error(&partial))?;
        fs::rename(&partial, destination).map_err(io_error(destination))?;
        return Ok(());
    }
    Err(ScenarioError::MissingArchiveEntry {
        url: url.to_owned(),
        entry: suffix,
    })
}

/// Last lines of a log file, for error messages.
pub(crate) fn log_tail(path: &Path) -> String {
    let mut content = String::new();
    if File::open(path)
        .and_then(|mut file| file.read_to_string(&mut content))
        .is_err()
    {
        return String::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    lines[lines.len().saturating_sub(10)..].join("\n")
}
