//! In-memory SFTP servers of a test.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::stores::SftpFileSpec;

/// Error of an operation on an [`SftpStore`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SftpError {
    #[error(
        "invalid SFTP path `{path}`: expected an absolute path without empty, `.` or `..` segments"
    )]
    InvalidPath { path: String },
    #[error("no such file or directory `{path}` on SFTP server `{server}`")]
    NoSuchFile { server: String, path: String },
    #[error("`{path}` already exists on SFTP server `{server}`")]
    AlreadyExists { server: String, path: String },
    #[error("`{path}` is a directory on SFTP server `{server}`")]
    IsADirectory { server: String, path: String },
    #[error("`{path}` is not a directory on SFTP server `{server}`")]
    NotADirectory { server: String, path: String },
    /// Failure of the connection or of the server, simulated with [`SftpStore::fail_next`].
    #[error("SFTP failure: {message}")]
    Failure { message: String },
}

/// Operation requested from an [`SftpStore`], with the paths as given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SftpOperation {
    Read {
        server: String,
        path: String,
    },
    Write {
        server: String,
        path: String,
        body: Vec<u8>,
    },
    List {
        server: String,
        path: String,
    },
    Remove {
        server: String,
        path: String,
    },
    Rename {
        server: String,
        from: String,
        to: String,
    },
    Mkdir {
        server: String,
        path: String,
    },
    Exists {
        server: String,
        path: String,
    },
}

/// Normalized form of an absolute path (`/` or `/a/b`, a trailing `/` removed), if valid.
pub(crate) fn normalize_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix('/')?;
    if rest.is_empty() {
        return Some("/".to_owned());
    }
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    rest.split('/')
        .all(|segment| !matches!(segment, "" | "." | ".."))
        .then(|| format!("/{rest}"))
}

/// Strict ancestors of a normalized path, root included (`/a/b` → `/`, `/a`).
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(move |(index, _)| if index == 0 { "/" } else { &path[..index] })
        .filter(move |ancestor| *ancestor != path)
}

/// Prefix of the paths inside the normalized directory `directory`.
fn inside(directory: &str) -> String {
    if directory == "/" {
        "/".to_owned()
    } else {
        format!("{directory}/")
    }
}

/// Files and directories of one server. `directories` holds every ancestor of a file and every
/// created directory, so that a directory stays when its files are removed.
#[derive(Debug, Default)]
struct Server {
    files: BTreeMap<String, Vec<u8>>,
    directories: BTreeSet<String>,
}

impl Server {
    fn is_directory(&self, path: &str) -> bool {
        path == "/" || self.directories.contains(path)
    }

    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path) || self.is_directory(path)
    }

    /// The first ancestor of `path` that is a file, if any.
    fn file_ancestor<'a>(&self, path: &'a str) -> Option<&'a str> {
        ancestors(path).find(|ancestor| self.files.contains_key(*ancestor))
    }

    fn add_ancestors(&mut self, path: &str) {
        for ancestor in ancestors(path).filter(|ancestor| *ancestor != "/") {
            self.directories.insert(ancestor.to_owned());
        }
    }
}

#[derive(Debug, Default)]
struct State {
    servers: BTreeMap<String, Server>,
    operations: Vec<SftpOperation>,
    next_failures: VecDeque<SftpError>,
}

/// In-memory SFTP servers of a test: one file system per server name, prefilled from the `sftp`
/// namespace of the scenario.
///
/// Every test gets its own servers (`ctx.sftp()`): what a test writes is invisible to the
/// others. Clones share the same content, so the code under test can hold a clone (behind the
/// application's own SFTP client trait) while the test asserts on what it did. Every operation
/// is recorded ([`SftpStore::operations`]); [`SftpStore::peek`] and [`SftpStore::peek_paths`]
/// read the files without being recorded.
///
/// Paths are absolute. Writing a file creates its missing parent directories; a server named
/// for the first time starts empty.
#[derive(Debug, Clone, Default)]
pub struct SftpStore {
    state: Arc<Mutex<State>>,
}

impl SftpStore {
    pub(crate) fn from_scenario(
        servers: &BTreeMap<String, BTreeMap<String, SftpFileSpec>>,
    ) -> Self {
        let servers = servers
            .iter()
            .map(|(name, files)| {
                let mut server = Server::default();
                for file in files.values() {
                    server.add_ancestors(&file.path);
                    server.files.insert(file.path.clone(), file.body.clone());
                }
                (name.clone(), server)
            })
            .collect();
        Self {
            state: Arc::new(Mutex::new(State {
                servers,
                ..State::default()
            })),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records `operation`, then runs `action` on the server `server` with each path of `paths`
    /// normalized, unless a failure set by [`SftpStore::fail_next`] is pending.
    fn run<T, const N: usize>(
        &self,
        operation: SftpOperation,
        server: &str,
        paths: [&str; N],
        action: impl FnOnce(&mut Server, [String; N]) -> Result<T, SftpError>,
    ) -> Result<T, SftpError> {
        let mut state = self.state();
        state.operations.push(operation);
        if let Some(failure) = state.next_failures.pop_front() {
            return Err(failure);
        }
        let mut normalized = [const { String::new() }; N];
        for (slot, path) in normalized.iter_mut().zip(paths) {
            *slot = normalize_path(path).ok_or_else(|| SftpError::InvalidPath {
                path: path.to_owned(),
            })?;
        }
        action(
            state.servers.entry(server.to_owned()).or_default(),
            normalized,
        )
    }

    /// Content of the file `path` of `server`.
    pub fn read(&self, server: &str, path: &str) -> Result<Vec<u8>, SftpError> {
        let operation = SftpOperation::Read {
            server: server.to_owned(),
            path: path.to_owned(),
        };
        self.run(operation, server, [path], |files, [path]| {
            if let Some(body) = files.files.get(&path) {
                return Ok(body.clone());
            }
            Err(if files.is_directory(&path) {
                SftpError::IsADirectory {
                    server: server.to_owned(),
                    path,
                }
            } else {
                SftpError::NoSuchFile {
                    server: server.to_owned(),
                    path,
                }
            })
        })
    }

    /// Writes the file `path` of `server`, replacing its content if it exists and creating its
    /// missing parent directories.
    pub fn write(
        &self,
        server: &str,
        path: &str,
        body: impl Into<Vec<u8>>,
    ) -> Result<(), SftpError> {
        let body = body.into();
        let operation = SftpOperation::Write {
            server: server.to_owned(),
            path: path.to_owned(),
            body: body.clone(),
        };
        self.run(operation, server, [path], |files, [path]| {
            if files.is_directory(&path) {
                return Err(SftpError::IsADirectory {
                    server: server.to_owned(),
                    path,
                });
            }
            if let Some(file) = files.file_ancestor(&path) {
                return Err(SftpError::NotADirectory {
                    server: server.to_owned(),
                    path: file.to_owned(),
                });
            }
            files.add_ancestors(&path);
            files.files.insert(path, body);
            Ok(())
        })
    }

    /// Names of the files and directories directly inside the directory `path` of `server`,
    /// in lexicographic order.
    pub fn list(&self, server: &str, path: &str) -> Result<Vec<String>, SftpError> {
        let operation = SftpOperation::List {
            server: server.to_owned(),
            path: path.to_owned(),
        };
        self.run(operation, server, [path], |files, [path]| {
            if !files.is_directory(&path) {
                return Err(if files.files.contains_key(&path) {
                    SftpError::NotADirectory {
                        server: server.to_owned(),
                        path,
                    }
                } else {
                    SftpError::NoSuchFile {
                        server: server.to_owned(),
                        path,
                    }
                });
            }
            let prefix = inside(&path);
            let children = |paths: &mut dyn Iterator<Item = &String>| -> Vec<String> {
                paths
                    .filter_map(|child| child.strip_prefix(prefix.as_str()))
                    .filter(|name| !name.is_empty() && !name.contains('/'))
                    .map(str::to_owned)
                    .collect()
            };
            let mut names: BTreeSet<String> =
                children(&mut files.files.range(prefix.clone()..).map(|(path, _)| path))
                    .into_iter()
                    .collect();
            names.extend(children(&mut files.directories.range(prefix.clone()..)));
            Ok(names.into_iter().collect())
        })
    }

    /// Removes the file `path` of `server` (its directory stays).
    pub fn remove(&self, server: &str, path: &str) -> Result<(), SftpError> {
        let operation = SftpOperation::Remove {
            server: server.to_owned(),
            path: path.to_owned(),
        };
        self.run(operation, server, [path], |files, [path]| {
            if files.files.remove(&path).is_some() {
                return Ok(());
            }
            Err(if files.is_directory(&path) {
                SftpError::IsADirectory {
                    server: server.to_owned(),
                    path,
                }
            } else {
                SftpError::NoSuchFile {
                    server: server.to_owned(),
                    path,
                }
            })
        })
    }

    /// Renames the file or directory `from` of `server` to `to`, which must not exist (as SFTP
    /// version 3 does); the missing parent directories of `to` are created.
    pub fn rename(&self, server: &str, from: &str, to: &str) -> Result<(), SftpError> {
        let operation = SftpOperation::Rename {
            server: server.to_owned(),
            from: from.to_owned(),
            to: to.to_owned(),
        };
        self.run(operation, server, [from, to], |files, [from, to]| {
            if from == "/" || !files.exists(&from) {
                return Err(SftpError::NoSuchFile {
                    server: server.to_owned(),
                    path: from,
                });
            }
            if files.exists(&to) {
                return Err(SftpError::AlreadyExists {
                    server: server.to_owned(),
                    path: to,
                });
            }
            if let Some(file) = files.file_ancestor(&to) {
                return Err(SftpError::NotADirectory {
                    server: server.to_owned(),
                    path: file.to_owned(),
                });
            }
            if to.starts_with(&inside(&from)) {
                return Err(SftpError::InvalidPath { path: to });
            }
            files.add_ancestors(&to);
            if let Some(body) = files.files.remove(&from) {
                files.files.insert(to, body);
                return Ok(());
            }
            let (old, new) = (inside(&from), inside(&to));
            let moved = |path: &String| format!("{new}{}", &path[old.len()..]);
            let inner_files: Vec<String> = files
                .files
                .range(old.clone()..)
                .map(|(path, _)| path.clone())
                .take_while(|path| path.starts_with(&old))
                .collect();
            for path in inner_files {
                if let Some(body) = files.files.remove(&path) {
                    files.files.insert(moved(&path), body);
                }
            }
            let inner_directories: Vec<String> = files
                .directories
                .range(old.clone()..)
                .take_while(|path| path.starts_with(&old))
                .cloned()
                .collect();
            for path in inner_directories {
                files.directories.remove(&path);
                files.directories.insert(moved(&path));
            }
            files.directories.remove(&from);
            files.directories.insert(to);
            Ok(())
        })
    }

    /// Creates the directory `path` of `server` and its missing parents.
    pub fn mkdir(&self, server: &str, path: &str) -> Result<(), SftpError> {
        let operation = SftpOperation::Mkdir {
            server: server.to_owned(),
            path: path.to_owned(),
        };
        self.run(operation, server, [path], |files, [path]| {
            if files.exists(&path) {
                return Err(SftpError::AlreadyExists {
                    server: server.to_owned(),
                    path,
                });
            }
            if let Some(file) = files.file_ancestor(&path) {
                return Err(SftpError::NotADirectory {
                    server: server.to_owned(),
                    path: file.to_owned(),
                });
            }
            files.add_ancestors(&path);
            files.directories.insert(path);
            Ok(())
        })
    }

    /// `true` if `path` is a file or a directory of `server`.
    pub fn exists(&self, server: &str, path: &str) -> Result<bool, SftpError> {
        let operation = SftpOperation::Exists {
            server: server.to_owned(),
            path: path.to_owned(),
        };
        self.run(operation, server, [path], |files, [path]| {
            Ok(files.exists(&path))
        })
    }

    /// The next operation, whatever it is, fails with `failure` (e.g.
    /// `SftpError::Failure { message: "connection refused".into() }`). Successive calls queue
    /// failures for the operations that follow.
    pub fn fail_next(&self, failure: SftpError) {
        self.state().next_failures.push_back(failure);
    }

    /// Operations requested so far, in order, whether they succeeded or not.
    pub fn operations(&self) -> Vec<SftpOperation> {
        self.state().operations.clone()
    }

    /// Content of the file `path` of `server`, without recording an operation.
    pub fn peek(&self, server: &str, path: &str) -> Option<Vec<u8>> {
        let path = normalize_path(path)?;
        self.state()
            .servers
            .get(server)
            .and_then(|files| files.files.get(&path))
            .cloned()
    }

    /// Paths of all the files of `server`, in lexicographic order, without recording an
    /// operation.
    pub fn peek_paths(&self, server: &str) -> Vec<String> {
        self.state()
            .servers
            .get(server)
            .map(|files| files.files.keys().cloned().collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn paths_are_normalized_or_rejected() {
        assert_eq!(normalize_path("/"), Some("/".to_owned()));
        assert_eq!(normalize_path("/in/"), Some("/in".to_owned()));
        assert_eq!(normalize_path("/in/a.csv"), Some("/in/a.csv".to_owned()));
        for invalid in ["", "in/a.csv", "//", "/in//a", "/in/./a", "/in/../a", "/.."] {
            assert_eq!(normalize_path(invalid), None, "{invalid}");
        }
        assert_eq!(ancestors("/a/b/c").collect::<Vec<_>>(), ["/", "/a", "/a/b"]);
        assert_eq!(ancestors("/").count(), 0);
    }

    #[test]
    fn files_are_written_listed_renamed_and_removed() -> TestResult {
        let store = SftpStore::default();
        let shared = store.clone();
        store.write("partner", "/in/a.csv", "a")?;
        store.write("partner", "/in/sub/b.csv", "b")?;
        store.mkdir("partner", "/archive")?;
        assert_eq!(shared.list("partner", "/")?, ["archive", "in"]);
        assert_eq!(shared.list("partner", "/in/")?, ["a.csv", "sub"]);
        assert_eq!(shared.list("other", "/")?, Vec::<String>::new());
        store.rename("partner", "/in/a.csv", "/archive/2026/a.csv")?;
        store.rename("partner", "/in/sub", "/done")?;
        assert_eq!(
            shared.peek_paths("partner"),
            ["/archive/2026/a.csv", "/done/b.csv"]
        );
        assert_eq!(shared.list("partner", "/in")?, Vec::<String>::new());
        assert_eq!(shared.list("partner", "/")?, ["archive", "done", "in"]);
        store.remove("partner", "/done/b.csv")?;
        assert!(shared.exists("partner", "/done")?);
        assert!(!shared.exists("partner", "/done/b.csv")?);
        assert_eq!(shared.read("partner", "/archive/2026/a.csv")?, b"a");
        Ok(())
    }

    #[test]
    fn invalid_operations_are_refused() -> TestResult {
        let store = SftpStore::default();
        store.write("s", "/in/a.csv", "a")?;
        let error = |result: Result<(), SftpError>| result.err().map(|error| error.to_string());
        assert_eq!(
            store.read("s", "/in/missing").err(),
            Some(SftpError::NoSuchFile {
                server: "s".to_owned(),
                path: "/in/missing".to_owned(),
            })
        );
        assert_eq!(
            error(store.read("s", "/in").map(|_| ())).as_deref(),
            Some("`/in` is a directory on SFTP server `s`")
        );
        assert_eq!(
            error(store.write("s", "/in/a.csv/x", "x")).as_deref(),
            Some("`/in/a.csv` is not a directory on SFTP server `s`")
        );
        assert_eq!(
            error(store.write("s", "in/b.csv", "x")).as_deref(),
            Some(
                "invalid SFTP path `in/b.csv`: expected an absolute path without empty, `.` or `..` segments"
            )
        );
        assert_eq!(
            error(store.mkdir("s", "/in")).as_deref(),
            Some("`/in` already exists on SFTP server `s`")
        );
        store.write("s", "/in/b.csv", "b")?;
        assert!(matches!(
            store.rename("s", "/in/a.csv", "/in/b.csv"),
            Err(SftpError::AlreadyExists { .. })
        ));
        assert!(matches!(
            store.rename("s", "/in", "/in/sub"),
            Err(SftpError::InvalidPath { .. })
        ));
        assert!(matches!(
            store.list("s", "/in/a.csv"),
            Err(SftpError::NotADirectory { .. })
        ));
        assert!(matches!(
            store.remove("s", "/in"),
            Err(SftpError::IsADirectory { .. })
        ));
        store.fail_next(SftpError::Failure {
            message: "connection refused".to_owned(),
        });
        assert_eq!(
            error(store.remove("s", "/in/a.csv")).as_deref(),
            Some("SFTP failure: connection refused")
        );
        assert_eq!(store.peek("s", "/in/a.csv"), Some(b"a".to_vec()));
        assert_eq!(store.operations().len(), 12);
        Ok(())
    }
}
