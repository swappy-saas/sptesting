//! Valkey server of the test process, and the Redis databases leased to tests.
//!
//! One `valkey-server` runs per test process, on a free port of `127.0.0.1`, with its files in
//! `<servers dir>/valkey/run/<pid>`. It is started by the first test whose scenario has a
//! `redis` namespace, and stops shortly after the process exits (a shell watchdog waits for
//! the process, since the test harness exits without running destructors). Every Redis
//! database of a scenario is a logical database of that server leased to one test: filled from
//! the scenario before the test, emptied (`FLUSHDB`) and returned after it.
//!
//! The binary is, in order: the one `SPTESTING_VALKEY_BIN` points to, or a release downloaded
//! once into `<servers dir>/valkey/<version>-<os>-<arch>` and checked against its SHA-256:
//! the official Linux builds of download.valkey.io, or the macOS builds attached by the CI of
//! sptesting to a release of its repository (see `.github/workflows/valkey-binaries.yml`).
//! The servers directory is `~/.cache/sptesting` (`$XDG_CACHE_HOME/sptesting`) unless `servers_dir` or `SPTESTING_SERVERS_DIR`
//! says otherwise.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::OnceCell;
use tracing::info;

use crate::embedded::{
    download, extract_file, io_error, join, lock_file, log_tail, on_own_runtime, servers_dir,
    verify_checksum,
};
use crate::error::{Result, ScenarioError};
use crate::resp::RedisConnection;
use crate::stores::{RedisEntry, RedisValue};

/// Environment variable holding the path of a `valkey-server` binary to use instead of a
/// downloaded one.
pub const VALKEY_BIN_VARIABLE: &str = "SPTESTING_VALKEY_BIN";

/// Valkey release that is downloaded.
const VALKEY_VERSION: &str = "9.2.1";

/// Official Linux builds (Ubuntu 22.04, glibc 2.35) and their SHA-256 checksums.
const LINUX_ARCHIVES: [(&str, &str, &str); 2] = [
    (
        "x86_64",
        "jammy-x86_64",
        "5be088e5480e65d0824a6d9a95cf027aae56a4d6c115c19e00bc42bfbe602397",
    ),
    (
        "aarch64",
        "jammy-arm64",
        "25e7610f150a64688af6c19b9557ed483194e64180a64ce06e463a4cf1c1200b",
    ),
];

/// macOS builds attached to the release `binaries-valkey-<version>` of the sptesting
/// repository, each with a `.sha256` file.
const MACOS_ARCHIVES: [(&str, &str); 2] = [("aarch64", "macos-arm64"), ("x86_64", "macos-x86_64")];

/// Path of the server binary in the archives.
const SERVER_ENTRY: &str = "bin/valkey-server";

/// Logical databases of the server: tests running at the same time lease distinct ones.
const DATABASES: u32 = 1024;

/// Attempts to start the server, each on a new free port.
const START_ATTEMPTS: u32 = 3;
const START_TIMEOUT: Duration = Duration::from_secs(10);
const START_POLL: Duration = Duration::from_millis(20);

/// Runs `valkey-server` in the background and stops it once the test process is gone.
const WATCHDOG: &str = r#"bin=$1
shift
"$bin" "$@" &
child=$!
while kill -0 "$SPTESTING_PARENT_PID" 2>/dev/null && kill -0 "$child" 2>/dev/null; do
  sleep 1
done
if ! kill -0 "$SPTESTING_PARENT_PID" 2>/dev/null; then
  kill "$child" 2>/dev/null
  wait "$child"
  rm -rf "$SPTESTING_VALKEY_DIR"
fi"#;

struct Valkey {
    port: u16,
    /// Databases leased to running tests.
    leased: Mutex<BTreeSet<u32>>,
    /// Watchdog shell of the server, kept for the lifetime of the process.
    _watchdog: Child,
}

static VALKEY: OnceCell<Valkey> = OnceCell::const_new();

/// Redis databases leased to a test: database name of the scenario → logical database.
#[derive(Debug, Clone)]
pub(crate) struct RedisLease {
    port: u16,
    databases: BTreeMap<String, u32>,
}

impl RedisLease {
    /// `redis://127.0.0.1:<port>/<db>` of a database of the scenario.
    pub fn url(&self, database: &str) -> Option<String> {
        self.databases
            .get(database)
            .map(|index| format!("redis://127.0.0.1:{}/{index}", self.port))
    }
}

/// Leases one logical database per Redis database of the scenario and fills it.
pub(crate) async fn lease(
    configured_servers_dir: Option<&Path>,
    databases: &BTreeMap<String, BTreeMap<String, RedisEntry>>,
) -> Result<RedisLease> {
    let valkey = VALKEY
        .get_or_try_init(|| start(configured_servers_dir))
        .await?;
    let mut lease = RedisLease {
        port: valkey.port,
        databases: BTreeMap::new(),
    };
    {
        let mut leased = valkey.leased.lock().unwrap_or_else(PoisonError::into_inner);
        for name in databases.keys() {
            let Some(index) = (0..DATABASES).find(|index| !leased.contains(index)) else {
                for index in lease.databases.values() {
                    leased.remove(index);
                }
                return Err(ScenarioError::RedisDatabasesExhausted { count: DATABASES });
            };
            leased.insert(index);
            lease.databases.insert(name.clone(), index);
        }
    }
    if let Err(error) = fill(&lease, databases).await {
        // The databases are emptied before being returned; the fill error is the one reported.
        let _ = release(&lease).await;
        return Err(error);
    }
    Ok(lease)
}

/// Empties the databases of a lease and returns them. A database that cannot be emptied is not
/// returned: no other test will get it.
pub(crate) async fn release(lease: &RedisLease) -> Result<()> {
    let mut connection = RedisConnection::connect(lease.port).await?;
    for index in lease.databases.values() {
        let index = index.to_string();
        connection
            .run(&[b"SELECT".as_slice(), index.as_bytes()])
            .await?;
        connection.run(&[b"FLUSHDB".as_slice()]).await?;
    }
    if let Some(valkey) = VALKEY.get() {
        let mut leased = valkey.leased.lock().unwrap_or_else(PoisonError::into_inner);
        for index in lease.databases.values() {
            leased.remove(index);
        }
    }
    Ok(())
}

async fn fill(
    lease: &RedisLease,
    databases: &BTreeMap<String, BTreeMap<String, RedisEntry>>,
) -> Result<()> {
    let mut connection = RedisConnection::connect(lease.port).await?;
    for (name, entries) in databases {
        let Some(index) = lease.databases.get(name) else {
            continue;
        };
        let index = index.to_string();
        connection
            .run(&[b"SELECT".as_slice(), index.as_bytes()])
            .await?;
        for entry in entries.values() {
            let key = entry.key.as_bytes();
            let mut command: Vec<&[u8]> = Vec::new();
            match &entry.value {
                RedisValue::String(value) => {
                    command.extend([b"SET".as_slice(), key, value.as_bytes()])
                }
                RedisValue::Hash(fields) => {
                    command.extend([b"HSET".as_slice(), key]);
                    for (field, value) in fields {
                        command.extend([field.as_bytes(), value.as_bytes()]);
                    }
                }
                RedisValue::List(items) => {
                    command.extend([b"RPUSH".as_slice(), key]);
                    command.extend(items.iter().map(String::as_bytes));
                }
                RedisValue::Set(members) => {
                    command.extend([b"SADD".as_slice(), key]);
                    command.extend(members.iter().map(String::as_bytes));
                }
            }
            connection.run(&command).await?;
            if let Some(ttl) = entry.ttl {
                let ttl = ttl.to_string();
                connection
                    .run(&[b"EXPIRE".as_slice(), key, ttl.as_bytes()])
                    .await?;
            }
        }
    }
    Ok(())
}

/// Starts the server of the process.
async fn start(configured_servers_dir: Option<&Path>) -> Result<Valkey> {
    let servers = servers_dir(configured_servers_dir)?;
    let binary = valkey_binary(&servers).await.map_err(|error| match error {
        unsupported @ ScenarioError::UnsupportedValkeyPlatform { .. } => unsupported,
        other => ScenarioError::ValkeyInstall {
            source: Box::new(other),
        },
    })?;
    let directory = servers
        .join("valkey")
        .join("run")
        .join(std::process::id().to_string());
    fs::create_dir_all(&directory).map_err(io_error(&directory))?;
    let log = directory.join("valkey.log");
    let mut failure = String::new();
    for _ in 0..START_ATTEMPTS {
        let port = free_port().map_err(|error| ScenarioError::ValkeyStart {
            binary: binary.clone(),
            message: error.to_string(),
        })?;
        let mut watchdog = spawn(&binary, &directory, &log, port)?;
        match wait_until_ready(&mut watchdog, port).await {
            Ok(()) => {
                info!(port, binary = %binary.display(), "sptesting: Valkey server started");
                return Ok(Valkey {
                    port,
                    leased: Mutex::new(BTreeSet::new()),
                    _watchdog: watchdog,
                });
            }
            Err(reason) => {
                let _ = watchdog.kill();
                failure = format!("{reason}\n{}", log_tail(&log));
            }
        }
    }
    Err(ScenarioError::ValkeyStart {
        binary,
        message: failure,
    })
}

fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

fn spawn(binary: &Path, directory: &Path, log: &Path, port: u16) -> Result<Child> {
    Command::new("sh")
        .arg("-c")
        .arg(WATCHDOG)
        .arg("sptesting-valkey")
        .arg(binary)
        .args(["--port", &port.to_string(), "--bind", "127.0.0.1"])
        .args(["--save", "", "--appendonly", "no"])
        .args(["--databases", &DATABASES.to_string()])
        .arg("--dir")
        .arg(directory)
        .arg("--logfile")
        .arg(log)
        .env("SPTESTING_PARENT_PID", std::process::id().to_string())
        .env("SPTESTING_VALKEY_DIR", directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| ScenarioError::ValkeyStart {
            binary: binary.to_path_buf(),
            message: error.to_string(),
        })
}

/// Waits until the server answers `PING`; `Err` holds the reason it did not.
async fn wait_until_ready(watchdog: &mut Child, port: u16) -> std::result::Result<(), String> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Ok(Some(status)) = watchdog.try_wait() {
            return Err(format!("the server exited ({status})"));
        }
        if let Ok(mut connection) = RedisConnection::connect(port).await
            && connection.run(&[b"PING".as_slice()]).await.is_ok()
        {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!(
                "the server did not answer on port {port} within {START_TIMEOUT:?}"
            ));
        }
        tokio::time::sleep(START_POLL).await;
    }
}

/// Binary of the server: `SPTESTING_VALKEY_BIN`, or the release of the platform, downloaded
/// once.
async fn valkey_binary(servers: &Path) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(VALKEY_BIN_VARIABLE) {
        return Ok(PathBuf::from(path));
    }
    let archive = Archive::of_platform()?;
    let directory = servers.join("valkey").join(format!(
        "{VALKEY_VERSION}-{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    let binary = directory.join("valkey-server");
    if binary.is_file() {
        return Ok(binary);
    }
    let url = archive.url.clone();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let installed = binary.clone();
    let handle = on_own_runtime(move || async move {
        let result = install(&archive, &directory, &installed).await;
        let _ = sender.send(());
        result
    });
    // The installation runs on its own thread (it blocks on the lock of the directory): wait for
    // it without blocking the runtime of the test.
    let _ = receiver.await;
    join(handle, |message| ScenarioError::Download { url, message })?;
    Ok(binary)
}

/// Downloads, checks and extracts the server, under the lock of its directory (another process
/// may be installing it).
async fn install(archive: &Archive, directory: &Path, binary: &Path) -> Result<()> {
    fs::create_dir_all(directory).map_err(io_error(directory))?;
    let lock = lock_file(&directory.join("lock"))?;
    if binary.is_file() {
        return Ok(());
    }
    info!(url = %archive.url, "sptesting: downloading Valkey");
    let bytes = download(&archive.url).await?;
    let expected = match archive.checksum {
        Checksum::Known(checksum) => checksum.to_owned(),
        Checksum::Published => {
            let url = format!("{}.sha256", archive.url);
            let published = download(&url).await?;
            String::from_utf8_lossy(&published)
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned()
        }
    };
    verify_checksum(&archive.url, &bytes, &expected)?;
    extract_file(&archive.url, &bytes, SERVER_ENTRY, binary)?;
    drop(lock);
    Ok(())
}

/// Where the SHA-256 checksum of an archive comes from.
#[derive(Debug, Clone, Copy)]
enum Checksum {
    /// Written in this file.
    Known(&'static str),
    /// Published next to the archive, as `<archive>.sha256`.
    Published,
}

#[derive(Debug, Clone)]
struct Archive {
    url: String,
    checksum: Checksum,
}

impl Archive {
    fn of_platform() -> Result<Self> {
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let unsupported = || ScenarioError::UnsupportedValkeyPlatform { os, arch };
        match os {
            "linux" => {
                let (_, suffix, checksum) = LINUX_ARCHIVES
                    .iter()
                    .find(|(candidate, _, _)| *candidate == arch)
                    .ok_or_else(unsupported)?;
                Ok(Self {
                    url: format!(
                        "https://download.valkey.io/releases/valkey-{VALKEY_VERSION}-{suffix}.tar.gz"
                    ),
                    checksum: Checksum::Known(checksum),
                })
            }
            "macos" => {
                let (_, suffix) = MACOS_ARCHIVES
                    .iter()
                    .find(|(candidate, _)| *candidate == arch)
                    .ok_or_else(unsupported)?;
                Ok(Self {
                    url: format!(
                        "{}/releases/download/binaries-valkey-{VALKEY_VERSION}/valkey-{VALKEY_VERSION}-{suffix}.tar.gz",
                        env!("CARGO_PKG_REPOSITORY")
                    ),
                    checksum: Checksum::Published,
                })
            }
            _ => Err(unsupported()),
        }
    }
}
