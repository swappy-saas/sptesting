//! The `s3`, `redis`, `sftp` and `pennylane` namespaces of a scenario: objects of in-memory
//! buckets, entries of Redis databases, files of in-memory SFTP servers and resources of the
//! in-memory Pennylane API (pure, no server).
//!
//! ```jsonnet
//! {
//!   s3: {
//!     covers: {                                   // bucket
//!       earthsea: { key: 'covers/earthsea.txt', body: 'A wizard', content_type: 'text/plain' },
//!       logo: { key: 'logo.png', body_base64: 'iVBORw0KGgo=' },
//!     },
//!   },
//!   redis: {
//!     cache: {                                    // database
//!       greeting: { key: 'greeting', value: 'hello', ttl: 60 },
//!       alice: { key: 'member:alice', hash: { name: 'Alice', visits: 3 } },
//!       queue: { key: 'jobs', list: ['a', 'b'] },
//!       tags: { key: 'tags', set: ['x', 'y'] },
//!     },
//!   },
//!   sftp: {
//!     partner: {                                  // server
//!       orders: { path: '/in/orders.csv', body: 'id;qty' },
//!     },
//!   },
//!   pennylane: {
//!     customers: {                                // collection
//!       central: { id: 42, name: 'Central' },
//!     },
//!     invoices: {
//!       first: { customer_id: '@pennylane.customers.central', amount: '10.00' },
//!     },
//!   },
//! }
//! ```

use std::collections::BTreeMap;

use base64::Engine as _;
use serde_json::{Map, Value};

use crate::dataset::{Reference, is_identifier, json_kind, parse_reference};
use crate::error::{StoreError, Suggestion};
use crate::jsonnet::{PENNYLANE, REDIS, S3, SFTP};
use crate::sftp::normalize_path;

const S3_FIELDS: [&str; 4] = ["key", "body", "body_base64", "content_type"];
const S3_EXPECTED: &str = "`key`, `body`, `body_base64` or `content_type`";
const REDIS_FIELDS: [&str; 6] = ["key", "value", "hash", "list", "set", "ttl"];
const REDIS_EXPECTED: &str = "`key`, `value`, `hash`, `list`, `set` or `ttl`";
const SFTP_FIELDS: [&str; 3] = ["path", "body", "body_base64"];
const SFTP_EXPECTED: &str = "`path`, `body` or `body_base64`";
/// Field holding the id of a Pennylane resource.
const PENNYLANE_ID: &str = "id";

/// The store namespaces of an evaluated scenario, as written (absent namespaces are `None`).
#[derive(Debug, Clone, Default)]
pub struct StoreNamespaces {
    pub s3: Option<Value>,
    pub redis: Option<Value>,
    pub sftp: Option<Value>,
    pub pennylane: Option<Value>,
}

/// Object of a bucket, as written in a scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3ObjectSpec {
    pub key: String,
    pub body: Vec<u8>,
    pub content_type: Option<String>,
}

/// Value of a Redis entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedisValue {
    String(String),
    Hash(BTreeMap<String, String>),
    List(Vec<String>),
    Set(Vec<String>),
}

/// Entry of a Redis database, as written in a scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisEntry {
    pub key: String,
    pub value: RedisValue,
    /// Seconds before the key expires.
    pub ttl: Option<u64>,
}

/// File of an SFTP server, as written in a scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpFileSpec {
    /// Normalized absolute path.
    pub path: String,
    pub body: Vec<u8>,
}

/// Resource of a Pennylane collection, as written in a scenario: its id (given or assigned)
/// and its other fields, references resolved to ids.
#[derive(Debug, Clone, PartialEq)]
pub struct PennylaneEntry {
    pub id: i64,
    pub fields: Map<String, Value>,
}

/// The `s3`, `redis`, `sftp` and `pennylane` namespaces of a scenario.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stores {
    /// Bucket → object name → object.
    pub s3: BTreeMap<String, BTreeMap<String, S3ObjectSpec>>,
    /// Database → entry name → entry.
    pub redis: BTreeMap<String, BTreeMap<String, RedisEntry>>,
    /// Server → file name → file.
    pub sftp: BTreeMap<String, BTreeMap<String, SftpFileSpec>>,
    /// Collection → entry name → resource.
    pub pennylane: BTreeMap<String, BTreeMap<String, PennylaneEntry>>,
}

impl Stores {
    /// Reads the store namespaces (absent namespaces are empty).
    pub fn parse(namespaces: &StoreNamespaces) -> Result<Self, StoreError> {
        let mut stores = Self::default();
        if let Some(s3) = &namespaces.s3 {
            let buckets = namespace(s3, S3, "buckets")?;
            for (bucket, objects) in buckets {
                let objects = container(objects, "bucket", bucket)?;
                let mut parsed = BTreeMap::new();
                for (name, object) in objects {
                    check_name(name, "object", "bucket", bucket)?;
                    let reference = format!("@{S3}.{bucket}.{name}");
                    parsed.insert(name.clone(), s3_object(&reference, object)?);
                }
                check_unique_keys(S3, bucket, parsed.iter().map(|(n, o)| (n, &o.key)))?;
                stores.s3.insert(bucket.clone(), parsed);
            }
            check_unambiguous(&stores.s3)?;
        }
        if let Some(redis) = &namespaces.redis {
            let databases = namespace(redis, REDIS, "databases")?;
            for (database, entries) in databases {
                if !is_identifier(database) {
                    return Err(StoreError::InvalidDatabaseName {
                        name: database.clone(),
                    });
                }
                let entries = container(entries, "Redis database", database)?;
                let mut parsed = BTreeMap::new();
                for (name, entry) in entries {
                    check_name(name, "entry", "Redis database", database)?;
                    let reference = format!("@{REDIS}.{database}.{name}");
                    parsed.insert(name.clone(), redis_entry(&reference, entry)?);
                }
                check_unique_keys(REDIS, database, parsed.iter().map(|(n, e)| (n, &e.key)))?;
                stores.redis.insert(database.clone(), parsed);
            }
        }
        if let Some(sftp) = &namespaces.sftp {
            let servers = namespace(sftp, SFTP, "servers")?;
            for (server, files) in servers {
                check_container_name(server, "SFTP server")?;
                let files = container(files, "SFTP server", server)?;
                let mut parsed = BTreeMap::new();
                for (name, file) in files {
                    check_name(name, "file", "SFTP server", server)?;
                    let reference = format!("@{SFTP}.{server}.{name}");
                    parsed.insert(name.clone(), sftp_file(&reference, file)?);
                }
                check_paths(server, &parsed)?;
                stores.sftp.insert(server.clone(), parsed);
            }
        }
        if let Some(pennylane) = &namespaces.pennylane {
            stores.pennylane = pennylane_collections(pennylane)?;
        }
        Ok(stores)
    }

    /// Key of the object named by `@s3.<path>`, where `<path>` is `<bucket>.<object>`.
    pub fn s3_key(&self, path: &str) -> Option<&str> {
        path.match_indices('.').find_map(|(index, _)| {
            self.s3
                .get(&path[..index])
                .and_then(|objects| objects.get(&path[index + 1..]))
                .map(|object| object.key.as_str())
        })
    }

    /// Key of the entry `@redis.<database>.<entry>`.
    pub fn redis_key(&self, database: &str, entry: &str) -> Option<&str> {
        self.redis
            .get(database)
            .and_then(|entries| entries.get(entry))
            .map(|entry| entry.key.as_str())
    }

    /// Path of the file `@sftp.<server>.<file>`.
    pub fn sftp_path(&self, server: &str, file: &str) -> Option<&str> {
        self.sftp
            .get(server)
            .and_then(|files| files.get(file))
            .map(|file| file.path.as_str())
    }

    /// Id of the resource `@pennylane.<collection>.<entry>`.
    pub fn pennylane_id(&self, collection: &str, entry: &str) -> Option<i64> {
        self.pennylane
            .get(collection)
            .and_then(|entries| entries.get(entry))
            .map(|entry| entry.id)
    }
}

fn namespace<'a>(
    value: &'a Value,
    namespace: &'static str,
    content: &'static str,
) -> Result<&'a Map<String, Value>, StoreError> {
    value
        .as_object()
        .ok_or_else(|| StoreError::NamespaceNotObject {
            namespace,
            content,
            found: json_kind(value),
        })
}

fn container<'a>(
    value: &'a Value,
    container: &'static str,
    name: &str,
) -> Result<&'a Map<String, Value>, StoreError> {
    value
        .as_object()
        .ok_or_else(|| StoreError::ContainerNotObject {
            container,
            name: name.to_owned(),
            found: json_kind(value),
        })
}

fn check_container_name(name: &str, container: &'static str) -> Result<(), StoreError> {
    if is_identifier(name) {
        Ok(())
    } else {
        Err(StoreError::InvalidContainerName {
            container,
            name: name.to_owned(),
        })
    }
}

fn check_name(
    name: &str,
    what: &'static str,
    container: &'static str,
    parent: &str,
) -> Result<(), StoreError> {
    if name.is_empty() {
        return Err(StoreError::InvalidName {
            what,
            container,
            parent: parent.to_owned(),
            name: name.to_owned(),
        });
    }
    Ok(())
}

/// Fields of an object or entry, after checking that each one is known.
fn fields<'a>(
    reference: &str,
    value: &'a Value,
    known: &[&str],
    expected: &'static str,
) -> Result<&'a Map<String, Value>, StoreError> {
    let fields = value
        .as_object()
        .ok_or_else(|| StoreError::EntryNotObject {
            reference: reference.to_owned(),
            found: json_kind(value),
        })?;
    if let Some(field) = fields.keys().find(|field| !known.contains(&field.as_str())) {
        return Err(StoreError::UnknownField {
            reference: reference.to_owned(),
            field: field.clone(),
            suggestion: Suggestion::closest(field, known.iter().copied()),
            expected,
        });
    }
    Ok(fields)
}

fn string_field<'a>(
    reference: &str,
    fields: &'a Map<String, Value>,
    field: &'static str,
) -> Result<Option<&'a str>, StoreError> {
    match fields.get(field) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(other) => Err(StoreError::InvalidField {
            reference: reference.to_owned(),
            field,
            expected: "a string",
            found: json_kind(other),
        }),
    }
}

fn key(
    reference: &str,
    fields: &Map<String, Value>,
    what: &'static str,
) -> Result<String, StoreError> {
    match string_field(reference, fields, "key")? {
        Some(key) if !key.is_empty() => Ok(key.to_owned()),
        _ => Err(StoreError::MissingKey {
            reference: reference.to_owned(),
            what,
        }),
    }
}

/// Content of an S3 object or of an SFTP file: exactly one of `body` (text) and `body_base64`.
fn body(reference: &str, fields: &Map<String, Value>) -> Result<Vec<u8>, StoreError> {
    match (
        string_field(reference, fields, "body")?,
        string_field(reference, fields, "body_base64")?,
    ) {
        (Some(text), None) => Ok(text.as_bytes().to_vec()),
        (None, Some(encoded)) => base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|error| StoreError::InvalidBase64 {
                reference: reference.to_owned(),
                reason: error.to_string(),
            }),
        _ => Err(StoreError::BodyChoice {
            reference: reference.to_owned(),
        }),
    }
}

fn s3_object(reference: &str, value: &Value) -> Result<S3ObjectSpec, StoreError> {
    let fields = fields(reference, value, &S3_FIELDS, S3_EXPECTED)?;
    Ok(S3ObjectSpec {
        key: key(reference, fields, "object")?,
        body: body(reference, fields)?,
        content_type: string_field(reference, fields, "content_type")?.map(str::to_owned),
    })
}

fn redis_entry(reference: &str, value: &Value) -> Result<RedisEntry, StoreError> {
    let fields = fields(reference, value, &REDIS_FIELDS, REDIS_EXPECTED)?;
    let key = key(reference, fields, "entry")?;
    let mut values = ["value", "hash", "list", "set"]
        .into_iter()
        .filter_map(|field| fields.get(field).map(|value| (field, value)));
    let (Some((field, value)), None) = (values.next(), values.next()) else {
        return Err(StoreError::ValueChoice {
            reference: reference.to_owned(),
        });
    };
    let invalid = |expected: &'static str, found: &Value| StoreError::InvalidField {
        reference: reference.to_owned(),
        field,
        expected,
        found: json_kind(found),
    };
    let empty = || StoreError::EmptyValue {
        reference: reference.to_owned(),
        field,
    };
    let value = match field {
        "value" => RedisValue::String(
            scalar_text(value).ok_or_else(|| invalid("a string or a number", value))?,
        ),
        "hash" => {
            let object = value
                .as_object()
                .ok_or_else(|| invalid("an object of strings or numbers", value))?;
            if object.is_empty() {
                return Err(empty());
            }
            let mut hash = BTreeMap::new();
            for (name, item) in object {
                let text = scalar_text(item)
                    .ok_or_else(|| invalid("an object of strings or numbers", item))?;
                hash.insert(name.clone(), text);
            }
            RedisValue::Hash(hash)
        }
        _ => {
            let items = value
                .as_array()
                .ok_or_else(|| invalid("a list of strings or numbers", value))?;
            if items.is_empty() {
                return Err(empty());
            }
            let items = items
                .iter()
                .map(|item| {
                    scalar_text(item).ok_or_else(|| invalid("a list of strings or numbers", item))
                })
                .collect::<Result<Vec<_>, _>>()?;
            if field == "list" {
                RedisValue::List(items)
            } else {
                RedisValue::Set(items)
            }
        }
    };
    let ttl = match fields.get("ttl") {
        None => None,
        Some(ttl) => Some(
            whole_number(ttl)
                .filter(|seconds| *seconds > 0)
                .ok_or_else(|| StoreError::InvalidTtl {
                    reference: reference.to_owned(),
                })?,
        ),
    };
    Ok(RedisEntry { key, value, ttl })
}

fn sftp_file(reference: &str, value: &Value) -> Result<SftpFileSpec, StoreError> {
    let fields = fields(reference, value, &SFTP_FIELDS, SFTP_EXPECTED)?;
    let path = string_field(reference, fields, "path")?.ok_or_else(|| StoreError::MissingPath {
        reference: reference.to_owned(),
    })?;
    let path = normalize_path(path).ok_or_else(|| StoreError::InvalidPath {
        reference: reference.to_owned(),
        path: path.to_owned(),
    })?;
    if path == "/" {
        return Err(StoreError::InvalidPath {
            reference: reference.to_owned(),
            path,
        });
    }
    Ok(SftpFileSpec {
        path,
        body: body(reference, fields)?,
    })
}

/// Two files of a server cannot have the same path, nor be one inside the other.
fn check_paths(server: &str, files: &BTreeMap<String, SftpFileSpec>) -> Result<(), StoreError> {
    let reference = |name: &str| format!("@{SFTP}.{server}.{name}");
    let mut names: BTreeMap<&str, &str> = BTreeMap::new();
    for (name, file) in files {
        if let Some(first) = names.insert(&file.path, name) {
            return Err(StoreError::DuplicatePath {
                first: reference(first),
                second: reference(name),
                path: file.path.clone(),
            });
        }
    }
    for (name, file) in files {
        let outer = file
            .path
            .match_indices('/')
            .find_map(|(index, _)| names.get(&file.path[..index]).map(|outer| (index, outer)));
        if let Some((index, outer)) = outer {
            return Err(StoreError::PathConflict {
                file: reference(outer),
                file_path: file.path[..index].to_owned(),
                inner: reference(name),
                inner_path: file.path.clone(),
            });
        }
    }
    Ok(())
}

/// Collections of the `pennylane` namespace: ids given or assigned, references resolved.
///
/// The entries without an `id` get, in the order of their names, the smallest positive ids
/// that no entry of their collection has.
fn pennylane_collections(
    value: &Value,
) -> Result<BTreeMap<String, BTreeMap<String, PennylaneEntry>>, StoreError> {
    let collections = namespace(value, PENNYLANE, "collections")?;
    let mut parsed = BTreeMap::new();
    for (collection, entries) in collections {
        check_container_name(collection, "Pennylane collection")?;
        let entries = container(entries, "Pennylane collection", collection)?;
        let mut given: BTreeMap<i64, &str> = BTreeMap::new();
        let mut pending = Vec::new();
        let mut resolved = BTreeMap::new();
        for (name, entry) in entries {
            check_name(name, "entry", "Pennylane collection", collection)?;
            let reference = format!("@{PENNYLANE}.{collection}.{name}");
            let Value::Object(fields) = entry else {
                return Err(StoreError::EntryNotObject {
                    reference,
                    found: json_kind(entry),
                });
            };
            let mut fields = fields.clone();
            let Some(id) = fields.remove(PENNYLANE_ID) else {
                pending.push((name, fields));
                continue;
            };
            let id = whole_number(&id)
                .filter(|id| *id > 0)
                .and_then(|id| i64::try_from(id).ok())
                .ok_or_else(|| StoreError::InvalidId {
                    reference: reference.clone(),
                })?;
            if let Some(first) = given.insert(id, name) {
                return Err(StoreError::DuplicateId {
                    first: format!("@{PENNYLANE}.{collection}.{first}"),
                    second: reference,
                    id,
                });
            }
            resolved.insert(name.clone(), PennylaneEntry { id, fields });
        }
        let mut next = 1;
        for (name, fields) in pending {
            while given.contains_key(&next) {
                next += 1;
            }
            given.insert(next, name);
            resolved.insert(name.clone(), PennylaneEntry { id: next, fields });
        }
        parsed.insert(collection.clone(), resolved);
    }
    let ids: PennylaneIds = parsed
        .iter()
        .map(|(collection, entries)| {
            let entries = entries
                .iter()
                .map(|(name, entry)| (name.clone(), entry.id))
                .collect();
            (collection.clone(), entries)
        })
        .collect();
    for (collection, entries) in &mut parsed {
        for (name, entry) in entries.iter_mut() {
            let from = format!("@{PENNYLANE}.{collection}.{name}");
            for value in entry.fields.values_mut() {
                resolve_pennylane_value(&from, value, &ids)?;
            }
        }
    }
    Ok(parsed)
}

/// Ids of the Pennylane resources of a scenario: collection → entry name → id.
type PennylaneIds = BTreeMap<String, BTreeMap<String, i64>>;

/// Replaces the references `@pennylane.<collection>.<entry>` of `value` by their ids, and the
/// whole numbers that Jsonnet manifests as floats by integers.
fn resolve_pennylane_value(
    from: &str,
    value: &mut Value,
    ids: &PennylaneIds,
) -> Result<(), StoreError> {
    match value {
        Value::String(text) if text.starts_with(&format!("@{PENNYLANE}.")) => {
            let (id, suggestion) = match parse_reference(text) {
                Ok(Reference::Pennylane { collection, entry }) => match ids.get(collection) {
                    Some(entries) => (
                        entries.get(entry).copied(),
                        Suggestion::closest(entry, entries.keys().map(String::as_str))
                            .0
                            .map(|name| format!("@{PENNYLANE}.{collection}.{name}")),
                    ),
                    None => (
                        None,
                        Suggestion::closest(collection, ids.keys().map(String::as_str))
                            .0
                            .map(|name| format!("@{PENNYLANE}.{name}.{entry}")),
                    ),
                },
                _ => (None, None),
            };
            let Some(id) = id else {
                return Err(StoreError::UnresolvedReference {
                    from: from.to_owned(),
                    reference: text.clone(),
                    suggestion: Suggestion(suggestion),
                });
            };
            *value = Value::from(id);
        }
        Value::Number(number) => {
            if let Some(float) = number
                .as_f64()
                .filter(|_| !number.is_i64() && !number.is_u64())
                && float.fract() == 0.0
                && float.abs() < MAX_EXACT_FLOAT
            {
                *value = Value::from(float as i64);
            }
        }
        Value::Array(items) => {
            for item in items {
                resolve_pennylane_value(from, item, ids)?;
            }
        }
        Value::Object(fields) => {
            for item in fields.values_mut() {
                resolve_pennylane_value(from, item, ids)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
    Ok(())
}

/// Text stored for a string or a number (a whole number is written without decimals).
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(match (number.as_i64(), number.as_f64()) {
            (Some(whole), _) => whole.to_string(),
            (None, Some(float)) if float.fract() == 0.0 && float.abs() < MAX_EXACT_FLOAT => {
                (float as i64).to_string()
            }
            _ => number.to_string(),
        }),
        _ => None,
    }
}

/// A non-negative whole number (Jsonnet numbers are manifested as floats).
fn whole_number(value: &Value) -> Option<u64> {
    let number = value.as_number()?;
    if let Some(whole) = number.as_u64() {
        return Some(whole);
    }
    let float = number.as_f64()?;
    (float.fract() == 0.0 && (0.0..MAX_EXACT_FLOAT).contains(&float)).then_some(float as u64)
}

/// Floats below this bound hold whole numbers exactly (2^53).
const MAX_EXACT_FLOAT: f64 = 9_007_199_254_740_992.0;

/// Two objects (or entries) of the same bucket (or database) cannot share a key.
fn check_unique_keys<'a>(
    namespace: &str,
    container: &str,
    items: impl Iterator<Item = (&'a String, &'a String)>,
) -> Result<(), StoreError> {
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for (name, key) in items {
        if let Some(first) = seen.insert(key, name) {
            return Err(StoreError::DuplicateKey {
                first: format!("@{namespace}.{container}.{first}"),
                second: format!("@{namespace}.{container}.{name}"),
                key: key.clone(),
            });
        }
    }
    Ok(())
}

/// Bucket names may contain dots: `@s3.a.b.c` must not name both object `c` of bucket `a.b`
/// and object `b.c` of bucket `a`.
fn check_unambiguous(
    buckets: &BTreeMap<String, BTreeMap<String, S3ObjectSpec>>,
) -> Result<(), StoreError> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for (bucket, objects) in buckets {
        for name in objects.keys() {
            let path = format!("{bucket}.{name}");
            if let Some(first) = seen.insert(path.clone(), bucket) {
                return Err(StoreError::AmbiguousReference {
                    reference: format!("@{S3}.{path}"),
                    first: first.to_owned(),
                    second: bucket.clone(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn s3_redis(s3: Value, redis: Value) -> StoreNamespaces {
        StoreNamespaces {
            s3: Some(s3),
            redis: Some(redis),
            ..StoreNamespaces::default()
        }
    }

    fn parse_error(s3: Value, redis: Value) -> StoreError {
        namespace_error(s3_redis(s3, redis))
    }

    fn namespace_error(namespaces: StoreNamespaces) -> StoreError {
        match Stores::parse(&namespaces) {
            Err(error) => error,
            Ok(stores) => panic!("expected an error, got {stores:?}"),
        }
    }

    #[test]
    fn objects_and_entries_are_read_with_their_types() -> TestResult {
        let stores = Stores::parse(&s3_redis(
            json!({
                "covers": {
                    "earthsea": { "key": "covers/earthsea.txt", "body": "A wizard", "content_type": "text/plain" },
                    "logo": { "key": "logo.png", "body_base64": "AAEC/w==" },
                },
            }),
            json!({
                "cache": {
                    "greeting": { "key": "greeting", "value": "hello", "ttl": 60.0 },
                    "alice": { "key": "member:alice", "hash": { "name": "Alice", "visits": 3.0, "ratio": 0.5 } },
                    "queue": { "key": "jobs", "list": ["b", "a"] },
                    "tags": { "key": "tags", "set": ["x", 1] },
                },
            }),
        ))?;
        let covers = stores.s3.get("covers").ok_or("bucket")?;
        assert_eq!(
            covers.get("earthsea"),
            Some(&S3ObjectSpec {
                key: "covers/earthsea.txt".to_owned(),
                body: b"A wizard".to_vec(),
                content_type: Some("text/plain".to_owned()),
            })
        );
        assert_eq!(
            covers.get("logo").map(|object| object.body.clone()),
            Some(vec![0, 1, 2, 255])
        );
        let cache = stores.redis.get("cache").ok_or("database")?;
        assert_eq!(
            cache.get("greeting"),
            Some(&RedisEntry {
                key: "greeting".to_owned(),
                value: RedisValue::String("hello".to_owned()),
                ttl: Some(60),
            })
        );
        assert_eq!(
            cache.get("alice").map(|entry| entry.value.clone()),
            Some(RedisValue::Hash(BTreeMap::from([
                ("name".to_owned(), "Alice".to_owned()),
                ("ratio".to_owned(), "0.5".to_owned()),
                ("visits".to_owned(), "3".to_owned()),
            ])))
        );
        assert_eq!(
            cache.get("queue").map(|entry| entry.value.clone()),
            Some(RedisValue::List(vec!["b".to_owned(), "a".to_owned()]))
        );
        assert_eq!(
            cache.get("tags").map(|entry| entry.value.clone()),
            Some(RedisValue::Set(vec!["x".to_owned(), "1".to_owned()]))
        );
        Ok(())
    }

    #[test]
    fn references_resolve_to_keys_even_with_dotted_bucket_names() -> TestResult {
        let stores = Stores::parse(&s3_redis(
            json!({ "assets.example": { "cover": { "key": "a/cover.txt", "body": "" } } }),
            json!({ "cache": { "greeting": { "key": "greeting:1", "value": "hi" } } }),
        ))?;
        assert_eq!(stores.s3_key("assets.example.cover"), Some("a/cover.txt"));
        assert_eq!(stores.s3_key("assets.cover"), None);
        assert_eq!(stores.redis_key("cache", "greeting"), Some("greeting:1"));
        assert_eq!(stores.redis_key("cache", "other"), None);
        Ok(())
    }

    #[test]
    fn invalid_objects_are_rejected_with_their_reference() {
        let cases = [
            (
                json!({ "covers": { "earthsea": { "body": "x" } } }),
                "`@s3.covers.earthsea` has no `key`",
            ),
            (
                json!({ "covers": { "earthsea": { "key": "k", "body": "x", "body_base64": "eA==" } } }),
                "exactly one of `body` and `body_base64`",
            ),
            (
                json!({ "covers": { "earthsea": { "key": "k", "bodi": "x" } } }),
                "unknown field `bodi` in `@s3.covers.earthsea` (did you mean `body`?)",
            ),
            (
                json!({ "covers": { "earthsea": { "key": "k", "body_base64": "%%" } } }),
                "`body_base64` of `@s3.covers.earthsea` is not valid base64",
            ),
            (
                json!({ "covers": { "a": { "key": "k", "body": "" }, "b": { "key": "k", "body": "" } } }),
                "`@s3.covers.a` and `@s3.covers.b` have the same key `k`",
            ),
            (
                json!({ "a.b": { "c": { "key": "1", "body": "" } }, "a": { "b.c": { "key": "2", "body": "" } } }),
                "`@s3.a.b.c` names two objects",
            ),
            (json!({ "covers": [] }), "bucket `covers` must be an object"),
            (json!([]), "the `s3` namespace must be an object of buckets"),
        ];
        for (s3, expected) in cases {
            let message = parse_error(s3, json!({})).to_string();
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn invalid_entries_are_rejected_with_their_reference() {
        let cases = [
            (
                json!({ "cache": { "e": { "key": "k", "value": "x", "list": ["y"] } } }),
                "`@redis.cache.e` must have exactly one of `value`, `hash`, `list` and `set`",
            ),
            (
                json!({ "cache": { "e": { "key": "k" } } }),
                "exactly one of `value`, `hash`, `list` and `set`",
            ),
            (
                json!({ "cache": { "e": { "key": "k", "set": [] } } }),
                "`set` of `@redis.cache.e` is empty",
            ),
            (
                json!({ "cache": { "e": { "key": "k", "list": [true] } } }),
                "`list` of `@redis.cache.e` must be a list of strings or numbers, not a boolean",
            ),
            (
                json!({ "cache": { "e": { "key": "k", "value": "x", "ttl": 0 } } }),
                "`ttl` of `@redis.cache.e` must be a positive whole number",
            ),
            (
                json!({ "cache": { "e": { "key": "k", "value": "x", "ttl": 1.5 } } }),
                "`ttl` of `@redis.cache.e` must be a positive whole number",
            ),
            (
                json!({ "my-cache": {} }),
                "invalid Redis database name `my-cache`",
            ),
            (
                json!({ "cache": { "e": { "value": "x" } } }),
                "`@redis.cache.e` has no `key`",
            ),
        ];
        for (redis, expected) in cases {
            let message = parse_error(json!({}), redis).to_string();
            assert!(message.contains(expected), "{message}");
        }
    }

    fn sftp(sftp: Value) -> StoreNamespaces {
        StoreNamespaces {
            sftp: Some(sftp),
            ..StoreNamespaces::default()
        }
    }

    fn pennylane(pennylane: Value) -> StoreNamespaces {
        StoreNamespaces {
            pennylane: Some(pennylane),
            ..StoreNamespaces::default()
        }
    }

    #[test]
    fn sftp_files_are_read_with_normalized_paths() -> TestResult {
        let stores = Stores::parse(&sftp(json!({
            "partner": {
                "orders": { "path": "/in/orders.csv/", "body": "id;qty" },
                "logo": { "path": "/in/logo.bin", "body_base64": "AAEC/w==" },
            },
            "empty": {},
        })))?;
        let partner = stores.sftp.get("partner").ok_or("server")?;
        assert_eq!(
            partner.get("orders"),
            Some(&SftpFileSpec {
                path: "/in/orders.csv".to_owned(),
                body: b"id;qty".to_vec(),
            })
        );
        assert_eq!(
            partner.get("logo").map(|file| file.body.clone()),
            Some(vec![0, 1, 2, 255])
        );
        assert!(stores.sftp.get("empty").is_some_and(BTreeMap::is_empty));
        assert_eq!(
            stores.sftp_path("partner", "orders"),
            Some("/in/orders.csv")
        );
        assert_eq!(stores.sftp_path("partner", "other"), None);
        Ok(())
    }

    #[test]
    fn invalid_sftp_files_are_rejected_with_their_reference() {
        let cases = [
            (
                json!({ "partner": { "a": { "body": "x" } } }),
                "`@sftp.partner.a` has no `path`: set the path of the file, e.g. path: '/in/a.csv'",
            ),
            (
                json!({ "partner": { "a": { "path": "in/a.csv", "body": "x" } } }),
                "`path` of `@sftp.partner.a` must be an absolute path without empty, `.` or `..` segments (and not `/`), not `in/a.csv`",
            ),
            (
                json!({ "partner": { "a": { "path": "/", "body": "x" } } }),
                "not `/`",
            ),
            (
                json!({ "partner": { "a": { "path": "/a", "bodi": "x" } } }),
                "unknown field `bodi` in `@sftp.partner.a` (did you mean `body`?) (expected `path`, `body` or `body_base64`)",
            ),
            (
                json!({ "partner": { "a": { "path": "/a" } } }),
                "`@sftp.partner.a` must have exactly one of `body` and `body_base64`",
            ),
            (
                json!({ "partner": { "a": { "path": "/a", "body": "" }, "b": { "path": "/a/", "body": "" } } }),
                "`@sftp.partner.a` and `@sftp.partner.b` have the same path `/a`",
            ),
            (
                json!({ "partner": { "a": { "path": "/in", "body": "" }, "b": { "path": "/in/b.csv", "body": "" } } }),
                "`@sftp.partner.a` is the file `/in`: `@sftp.partner.b` (`/in/b.csv`) cannot be inside it",
            ),
            (
                json!({ "partner.example": {} }),
                "invalid SFTP server name `partner.example`",
            ),
            (
                json!({ "partner": [] }),
                "SFTP server `partner` must be an object",
            ),
        ];
        for (namespace, expected) in cases {
            let message = namespace_error(sftp(namespace)).to_string();
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn pennylane_ids_are_given_or_assigned_and_references_resolved() -> TestResult {
        let stores = Stores::parse(&pennylane(json!({
            "customers": {
                "central": { "id": 2.0, "name": "Central" },
                "beta": { "name": "Beta", "tags": [1.0, 2.5] },
                "gamma": { "name": "Gamma" },
            },
            "invoices": {
                "first": {
                    "customer_id": "@pennylane.customers.central",
                    "lines": [{ "product_id": "@pennylane.products.book", "quantity": 3.0 }],
                    "label": "@pennylane is a mention",
                },
            },
            "products": { "book": { "id": 7 } },
        })))?;
        assert_eq!(stores.pennylane_id("customers", "central"), Some(2));
        assert_eq!(stores.pennylane_id("customers", "beta"), Some(1));
        assert_eq!(stores.pennylane_id("customers", "gamma"), Some(3));
        assert_eq!(stores.pennylane_id("invoices", "first"), Some(1));
        assert_eq!(stores.pennylane_id("products", "other"), None);
        let invoice = stores
            .pennylane
            .get("invoices")
            .and_then(|entries| entries.get("first"))
            .ok_or("invoice")?;
        assert_eq!(
            Value::Object(invoice.fields.clone()),
            json!({
                "customer_id": 2,
                "lines": [{ "product_id": 7, "quantity": 3 }],
                "label": "@pennylane is a mention",
            })
        );
        let beta = stores
            .pennylane
            .get("customers")
            .and_then(|entries| entries.get("beta"))
            .ok_or("beta")?;
        assert_eq!(beta.fields.get("tags"), Some(&json!([1, 2.5])));
        Ok(())
    }

    #[test]
    fn invalid_pennylane_entries_are_rejected_with_their_reference() {
        let cases = [
            (
                json!({ "customers": { "central": { "id": 0 } } }),
                "`id` of `@pennylane.customers.central` must be a positive whole number",
            ),
            (
                json!({ "customers": { "central": { "id": "7" } } }),
                "`id` of `@pennylane.customers.central` must be a positive whole number",
            ),
            (
                json!({ "customers": { "a": { "id": 3 }, "b": { "id": 3.0 } } }),
                "`@pennylane.customers.a` and `@pennylane.customers.b` have the same id 3",
            ),
            (
                json!({ "customers": { "central": {} }, "invoices": { "i": { "customer_id": "@pennylane.customers.centr" } } }),
                "`@pennylane.invoices.i` references `@pennylane.customers.centr`, which is not an entry of the `pennylane` namespace (did you mean `@pennylane.customers.central`?)",
            ),
            (
                json!({ "invoices": { "i": { "customer_id": "@pennylane.customers" } } }),
                "`@pennylane.invoices.i` references `@pennylane.customers`, which is not an entry",
            ),
            (
                json!({ "customers": { "central": {} }, "invoices": { "i": { "customer_id": "@pennylane.customer.central" } } }),
                "(did you mean `@pennylane.customers.central`?)",
            ),
            (
                json!({ "customers": { "central": [] } }),
                "`@pennylane.customers.central` must be an object, not a list",
            ),
            (
                json!({ "customer-list": {} }),
                "invalid Pennylane collection name `customer-list`",
            ),
            (
                json!([]),
                "the `pennylane` namespace must be an object of collections",
            ),
        ];
        for (namespace, expected) in cases {
            let message = namespace_error(pennylane(namespace)).to_string();
            assert!(message.contains(expected), "{message}");
        }
    }
}
