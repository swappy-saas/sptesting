//! Servers run by sptesting itself, with their files in the servers directory: the embedded
//! Postgres server used when `DATABASE_URL` is not set, and the downloads they need.
//!
//! The servers directory is `$XDG_CACHE_HOME/sptesting` (`~/.cache/sptesting` when
//! `XDG_CACHE_HOME` is not set), shared by every project and git worktree of the machine, unless
//! the `servers_dir` key of `sptesting.toml` or the `SPTESTING_SERVERS_DIR` variable (which
//! wins) names another one. Without a usable `XDG_CACHE_HOME` or `HOME`, it is `target/sptesting`
//! in the cargo target directory.
//!
//! The embedded Postgres server is shared by every test process of the machine that uses the
//! same servers directory, whichever project or checkout it belongs to: the first one installs
//! and starts it under a file lock, the others find it running and connect to it. It keeps
//! running after the tests (like a Postgres server in a container);
//! `pg_ctl stop -D <servers dir>/postgres/data` stops it, and the next test process starts it
//! again.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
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
use tracing::{info, warn};

use crate::config::{Config, home_dir, resolve_path};
use crate::error::{Result, ScenarioError};
use crate::graph::hex;

/// Environment variable naming the servers directory; it takes precedence over `servers_dir`
/// in `sptesting.toml`. A relative path is relative to the current directory.
pub const SERVERS_DIR_VARIABLE: &str = "SPTESTING_SERVERS_DIR";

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

/// Name of the environment variable of the XDG base directory specification that holds the
/// user's cache directory.
const XDG_CACHE_HOME_VARIABLE: &str = "XDG_CACHE_HOME";

/// Default servers directory, shared by every project of the machine: `$XDG_CACHE_HOME/sptesting`
/// when `xdg_cache_home` is set, non-empty and absolute, otherwise `$HOME/.cache/sptesting`
/// (on macOS too), otherwise `None`.
fn user_cache_servers_dir(xdg_cache_home: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    xdg_cache_home
        .map(Path::new)
        .filter(|cache| cache.is_absolute())
        .map(|cache| cache.join("sptesting"))
        .or_else(|| home.map(|home| home.join(".cache").join("sptesting")))
}

/// Directory of sptesting in the cargo target directory: `target/sptesting`.
///
/// The target directory is the ancestor of the test binary that holds `CACHEDIR.TAG`, which
/// cargo writes at its root (custom `--target-dir` and target triples included).
fn target_servers_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().map_err(|source| ScenarioError::Io {
        path: PathBuf::from("<current executable>"),
        source,
    })?;
    exe.ancestors()
        .find(|directory| directory.join("CACHEDIR.TAG").is_file())
        .map(|target| target.join("sptesting"))
        .ok_or(ScenarioError::TargetDirNotFound { exe })
}

/// Servers directory of a project: `SPTESTING_SERVERS_DIR` when it is set, otherwise
/// `configured` (the `servers_dir` of its `sptesting.toml`, absolute), otherwise the cache
/// directory of the user (`$XDG_CACHE_HOME/sptesting` or `~/.cache/sptesting`), otherwise
/// `target/sptesting`.
pub(crate) fn servers_dir(configured: Option<&Path>) -> Result<PathBuf> {
    let cwd = std::env::current_dir().map_err(io_error(Path::new("<current directory>")))?;
    choose_servers_dir(
        std::env::var_os(SERVERS_DIR_VARIABLE).as_deref(),
        configured,
        &cwd,
        std::env::var_os(XDG_CACHE_HOME_VARIABLE).as_deref(),
        home_dir().as_deref(),
    )
}

/// [`servers_dir`] with its inputs: an empty `variable` counts as unset.
fn choose_servers_dir(
    variable: Option<&OsStr>,
    configured: Option<&Path>,
    cwd: &Path,
    xdg_cache_home: Option<&OsStr>,
    home: Option<&Path>,
) -> Result<PathBuf> {
    match (variable.filter(|value| !value.is_empty()), configured) {
        (Some(value), _) => resolve_path(Path::new(value), cwd, home).map_err(|problem| {
            ScenarioError::InvalidServersDirVariable {
                value: value.to_string_lossy().into_owned(),
                expected: problem.expected(),
            }
        }),
        (None, Some(configured)) => Ok(configured.to_path_buf()),
        (None, None) => {
            user_cache_servers_dir(xdg_cache_home, home).map_or_else(target_servers_dir, Ok)
        }
    }
}

/// `servers_dir` of the `sptesting.toml` found from the current directory upwards, if any.
fn servers_dir_from_current_directory() -> Result<Option<PathBuf>> {
    if std::env::var_os(SERVERS_DIR_VARIABLE).is_some_and(|value| !value.is_empty()) {
        return Ok(None);
    }
    let cwd = std::env::current_dir().map_err(io_error(Path::new("<current directory>")))?;
    match Config::discover(&cwd) {
        Ok(config) => Ok(config.servers_dir),
        Err(ScenarioError::ConfigNotFound { .. }) => Ok(None),
        Err(error) => Err(error),
    }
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
/// if needed. Its files are under `postgres` in the servers directory (`~/.cache/sptesting` by
/// default; see `servers_dir` in `sptesting.toml` and `SPTESTING_SERVERS_DIR`; the
/// `sptesting.toml` is the one found from the current directory upwards), and it is shared by
/// every test process that uses this directory.
pub fn embedded_postgres_url() -> Result<String> {
    let configured = servers_dir_from_current_directory()?;
    embedded_postgres_url_in(&servers_dir(configured.as_deref())?)
}

/// URL of the embedded Postgres server of the servers directory `servers`, started if needed.
pub(crate) fn embedded_postgres_url_in(servers: &Path) -> Result<String> {
    static URLS: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());
    let mut urls = URLS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(url) = urls.get(servers) {
        return Ok(url.clone());
    }
    let directory = servers.to_path_buf();
    let started = join(
        on_own_runtime(move || start_postgres(directory)),
        |message| ScenarioError::EmbeddedPostgres { message },
    )?;
    urls.insert(servers.to_path_buf(), started.clone());
    Ok(started)
}

fn embedded_error(error: impl std::fmt::Display) -> ScenarioError {
    ScenarioError::EmbeddedPostgres {
        message: error.to_string(),
    }
}

/// Reuses the server started by another process (of any project that shares the servers
/// directory `servers`), or installs and starts it (under the lock of its directory).
async fn start_postgres(servers: PathBuf) -> Result<String> {
    let directory = servers.join("postgres");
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
    if running_pid(&data_dir).is_some_and(process_is_alive) {
        // A live server may be in use by other processes: it is never reinstalled, only waited
        // for.
        let url = wait_for_running_server(&data_dir, &password).await?;
        drop(lock);
        return Ok(url);
    }
    let settings = || postgres_settings(&directory, &password);
    let mut failure = match bring_up(settings()?).await {
        Ok(url) => {
            drop(lock);
            return Ok(url);
        }
        Err(error) => error,
    };
    // Files left by an earlier run (a restored build cache, an interrupted install) may be
    // unusable, and no server is running from them: remove the installation, then the data.
    for stale in [directory.join("install"), data_dir] {
        warn!(
            %failure,
            path = %stale.display(),
            "sptesting: embedded Postgres failed to start, removing its files and retrying"
        );
        match fs::remove_dir_all(&stale) {
            Err(source) if source.kind() != io::ErrorKind::NotFound => {
                return Err(io_error(&stale)(source));
            }
            _ => {}
        }
        match bring_up(settings()?).await {
            Ok(url) => {
                drop(lock);
                return Ok(url);
            }
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

/// Attempts to reach a server that is running (its process is alive) but not answering yet.
const REACH_ATTEMPTS: u32 = 10;
const REACH_PAUSE: Duration = Duration::from_millis(500);

async fn wait_for_running_server(data_dir: &Path, password: &str) -> Result<String> {
    for _ in 0..REACH_ATTEMPTS {
        if let Some(port) = running_port(data_dir) {
            let url = server_url(password, port);
            if is_reachable(&url).await {
                return Ok(url);
            }
        }
        tokio::time::sleep(REACH_PAUSE).await;
    }
    Err(ScenarioError::EmbeddedPostgres {
        message: format!(
            "the Postgres server of {} is running but does not accept connections; it was left untouched, stop it or retry",
            data_dir.display()
        ),
    })
}

/// Process id of the server whose `postmaster.pid` is in `data_dir` (its first line).
fn running_pid(data_dir: &Path) -> Option<u32> {
    fs::read_to_string(data_dir.join("postmaster.pid"))
        .ok()?
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

/// Is there a live process with this id? (`kill -0`: nothing is sent.)
fn process_is_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn postgres_settings(directory: &Path, password: &str) -> Result<Settings> {
    Ok(Settings {
        releases_url: postgresql_archive::configuration::theseus::URL.to_owned(),
        version: VersionReq::parse(POSTGRES_VERSION).map_err(embedded_error)?,
        installation_dir: directory.join("install"),
        password_file: directory.join("password"),
        data_dir: directory.join("data"),
        host: "127.0.0.1".to_owned(),
        port: 0,
        username: BOOTSTRAP_SUPERUSER.to_owned(),
        password: password.to_owned(),
        temporary: false,
        timeout: Some(POSTGRES_COMMAND_TIMEOUT),
        configuration: POSTGRES_CONFIGURATION
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<HashMap<_, _>>(),
        trust_installation_dir: false,
        socket_dir: None,
    })
}

/// Installs (if needed) and starts the server described by `settings`; returns its URL.
async fn bring_up(settings: Settings) -> Result<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/home/dev";
    const CWD: &str = "/work/cwd";

    fn choose(variable: Option<&str>, configured: Option<&str>) -> Result<PathBuf> {
        choose_servers_dir(
            variable.map(OsStr::new),
            configured.map(Path::new),
            Path::new(CWD),
            None,
            Some(Path::new(HOME)),
        )
    }

    fn choose_default(xdg: Option<&str>, home: Option<&str>) -> Result<PathBuf> {
        choose_servers_dir(
            None,
            None,
            Path::new(CWD),
            xdg.map(OsStr::new),
            home.map(Path::new),
        )
    }

    #[test]
    fn without_configuration_the_servers_are_in_the_cache_directory_of_the_user() -> Result<()> {
        let home_cache = PathBuf::from("/home/dev/.cache/sptesting");
        assert_eq!(choose(None, None)?, home_cache);
        assert_eq!(choose(Some(""), None)?, home_cache);
        assert_eq!(
            choose_default(Some("/var/cache/dev"), Some(HOME))?,
            PathBuf::from("/var/cache/dev/sptesting")
        );
        assert_eq!(
            choose_default(Some("/var/cache/dev"), None)?,
            PathBuf::from("/var/cache/dev/sptesting")
        );
        Ok(())
    }

    #[test]
    fn an_empty_or_relative_xdg_cache_home_falls_back_to_the_home_directory() -> Result<()> {
        let home_cache = PathBuf::from("/home/dev/.cache/sptesting");
        assert_eq!(choose_default(Some(""), Some(HOME))?, home_cache);
        assert_eq!(choose_default(Some("cache"), Some(HOME))?, home_cache);
        assert_eq!(choose_default(None, Some(HOME))?, home_cache);
        Ok(())
    }

    #[test]
    fn without_xdg_cache_home_nor_home_the_servers_are_under_the_target_directory() -> Result<()> {
        let target = target_servers_dir()?;
        assert_eq!(choose_default(None, None)?, target);
        assert_eq!(choose_default(Some(""), None)?, target);
        assert_eq!(target.file_name(), Some(OsStr::new("sptesting")));
        assert!(
            target
                .parent()
                .is_some_and(|target| target.join("CACHEDIR.TAG").is_file()),
            "{}",
            target.display()
        );
        Ok(())
    }

    #[test]
    fn a_configured_directory_replaces_the_default() -> Result<()> {
        assert_eq!(
            choose(None, Some("/srv/sptesting"))?,
            PathBuf::from("/srv/sptesting")
        );
        assert_eq!(
            choose(Some(""), Some("/srv/sptesting"))?,
            PathBuf::from("/srv/sptesting")
        );
        Ok(())
    }

    #[test]
    fn the_variable_wins_over_the_configuration() -> Result<()> {
        assert_eq!(
            choose(Some("/tmp/servers"), Some("/srv/sptesting"))?,
            PathBuf::from("/tmp/servers")
        );
        assert_eq!(
            choose(Some("~/servers"), Some("/srv/sptesting"))?,
            PathBuf::from("/home/dev/servers")
        );
        assert_eq!(
            choose(Some("servers"), Some("/srv/sptesting"))?,
            PathBuf::from("/work/cwd/servers")
        );
        Ok(())
    }

    #[test]
    fn the_variable_needs_a_home_directory_for_a_home_path() {
        let result = choose_servers_dir(
            Some(OsStr::new("~/servers")),
            None,
            Path::new(CWD),
            None,
            None,
        );
        assert!(matches!(
            result,
            Err(ScenarioError::InvalidServersDirVariable { .. })
        ));
    }

    /// Project directory whose `sptesting.toml` sets `servers_dir` to `value`.
    fn project_with(value: &str) -> Result<tempdir::Dir> {
        let dir = tempdir::Dir::new()?;
        let path = dir.path().join("sptesting.toml");
        let content = format!(
            "schema = \"schema.sql\"\nscenarios = \"scenarios\"\nservers_dir = {value:?}\n"
        );
        fs::write(&path, content).map_err(io_error(&path))?;
        Ok(dir)
    }

    /// Stops the server of a servers directory (the test's own: it must not outlive its files).
    fn stop_postgres(servers: &Path) {
        let data = servers.join("postgres").join("data");
        let _ = std::process::Command::new(
            servers
                .join("postgres")
                .join("install")
                .join(POSTGRES_VERSION.trim_start_matches('='))
                .join("bin")
                .join("pg_ctl"),
        )
        .args(["stop", "-m", "immediate", "-D"])
        .arg(data)
        .output();
    }

    /// Minimal temporary directory (the crate has no dependency for it).
    mod tempdir {
        use super::*;

        pub struct Dir(PathBuf);

        impl Dir {
            pub fn new() -> Result<Self> {
                static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                let path = std::env::temp_dir().join(format!(
                    "sptesting_servers_dir_{}_{}",
                    std::process::id(),
                    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                let _ = fs::remove_dir_all(&path);
                fs::create_dir_all(&path).map_err(io_error(&path))?;
                Ok(Self(path))
            }

            pub fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn the_configuration_accepts_absolute_home_and_relative_paths() -> Result<()> {
        let absolute = project_with("/srv/sptesting")?;
        assert_eq!(
            Config::load(absolute.path())?.servers_dir,
            Some(PathBuf::from("/srv/sptesting"))
        );
        let relative = project_with("servers/here")?;
        assert_eq!(
            Config::load(relative.path())?.servers_dir,
            Some(
                relative
                    .path()
                    .canonicalize()
                    .map_err(io_error(relative.path()))?
                    .join("servers/here")
            )
        );
        if let Some(home) = home_dir() {
            let in_home = project_with("~/.cache/sptesting")?;
            assert_eq!(
                Config::load(in_home.path())?.servers_dir,
                Some(home.join(".cache/sptesting"))
            );
        }
        let absent = tempdir::Dir::new()?;
        let path = absent.path().join("sptesting.toml");
        fs::write(
            &path,
            "schema = \"schema.sql\"\nscenarios = \"scenarios\"\n",
        )
        .map_err(io_error(&path))?;
        assert_eq!(Config::load(absent.path())?.servers_dir, None);
        let empty = project_with("")?;
        assert!(matches!(
            Config::load(empty.path()),
            Err(ScenarioError::InvalidSetting {
                key: "servers_dir",
                ..
            })
        ));
        Ok(())
    }

    /// A `postmaster.pid` of a live process whose server does not answer: nothing is removed
    /// and the error says so.
    #[test]
    fn a_live_but_unreachable_server_is_never_reinstalled() -> Result<()> {
        let servers = tempdir::Dir::new()?;
        let data = servers.path().join("postgres").join("data");
        fs::create_dir_all(&data).map_err(io_error(&data))?;
        let witness = data.join("witness");
        fs::write(&witness, "kept").map_err(io_error(&witness))?;
        let pid_file = data.join("postmaster.pid");
        let pid = std::process::id();
        fs::write(&pid_file, format!("{pid}\n{}\n0\n1\n", data.display()))
            .map_err(io_error(&pid_file))?;
        let directory = servers.path().to_path_buf();
        let result = join(
            on_own_runtime(move || start_postgres(directory)),
            |message| ScenarioError::EmbeddedPostgres { message },
        );
        assert!(
            matches!(&result, Err(ScenarioError::EmbeddedPostgres { message }) if message.contains("left untouched")),
            "{result:?}"
        );
        assert!(witness.is_file());
        assert!(pid_file.is_file());
        Ok(())
    }

    /// Projects whose `sptesting.toml` point to the same servers directory get the same embedded
    /// Postgres server: the first installs and starts it in the directory, the second (which
    /// does not go through the in-process cache) finds it running and connects to it.
    #[test]
    fn projects_that_share_a_servers_dir_share_the_postgres_server() -> Result<()> {
        let shared = tempdir::Dir::new()?;
        let first = project_with(&shared.path().to_string_lossy())?;
        let second = project_with(&shared.path().to_string_lossy())?;
        let dir = |project: &tempdir::Dir| {
            Config::load(project.path())?.servers_dir.ok_or_else(|| {
                ScenarioError::EmbeddedPostgres {
                    message: "servers_dir is not set".to_owned(),
                }
            })
        };
        let (first_dir, second_dir) = (dir(&first)?, dir(&second)?);
        assert_eq!(first_dir, second_dir);
        let first_url = embedded_postgres_url_in(&first_dir)?;
        let reused = join(
            on_own_runtime(move || start_postgres(second_dir)),
            |message| ScenarioError::EmbeddedPostgres { message },
        )?;
        assert_eq!(first_url, reused);
        stop_postgres(&first_dir);
        Ok(())
    }
}
