//! The `s3` and `redis` namespaces of a scenario: objects of in-memory buckets and entries of
//! Redis databases (pure, no server).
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
//! }
//! ```

use std::collections::BTreeMap;

use base64::Engine as _;
use serde_json::{Map, Value};

use crate::dataset::{is_identifier, json_kind};
use crate::error::{StoreError, Suggestion};
use crate::jsonnet::{REDIS, S3};

const S3_FIELDS: [&str; 4] = ["key", "body", "body_base64", "content_type"];
const S3_EXPECTED: &str = "`key`, `body`, `body_base64` or `content_type`";
const REDIS_FIELDS: [&str; 6] = ["key", "value", "hash", "list", "set", "ttl"];
const REDIS_EXPECTED: &str = "`key`, `value`, `hash`, `list`, `set` or `ttl`";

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

/// The `s3` and `redis` namespaces of a scenario.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stores {
    /// Bucket → object name → object.
    pub s3: BTreeMap<String, BTreeMap<String, S3ObjectSpec>>,
    /// Database → entry name → entry.
    pub redis: BTreeMap<String, BTreeMap<String, RedisEntry>>,
}

impl Stores {
    /// Reads the `s3` and `redis` namespaces (absent namespaces are empty).
    pub fn parse(s3: Option<&Value>, redis: Option<&Value>) -> Result<Self, StoreError> {
        let mut stores = Self::default();
        if let Some(s3) = s3 {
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
        if let Some(redis) = redis {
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

fn s3_object(reference: &str, value: &Value) -> Result<S3ObjectSpec, StoreError> {
    let fields = fields(reference, value, &S3_FIELDS, S3_EXPECTED)?;
    let key = key(reference, fields, "object")?;
    let body = match (
        string_field(reference, fields, "body")?,
        string_field(reference, fields, "body_base64")?,
    ) {
        (Some(text), None) => text.as_bytes().to_vec(),
        (None, Some(encoded)) => base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|error| StoreError::InvalidBase64 {
                reference: reference.to_owned(),
                reason: error.to_string(),
            })?,
        _ => {
            return Err(StoreError::BodyChoice {
                reference: reference.to_owned(),
            });
        }
    };
    Ok(S3ObjectSpec {
        key,
        body,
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

    fn parse_error(s3: Value, redis: Value) -> StoreError {
        match Stores::parse(Some(&s3), Some(&redis)) {
            Err(error) => error,
            Ok(stores) => panic!("expected an error, got {stores:?}"),
        }
    }

    #[test]
    fn objects_and_entries_are_read_with_their_types() -> TestResult {
        let stores = Stores::parse(
            Some(&json!({
                "covers": {
                    "earthsea": { "key": "covers/earthsea.txt", "body": "A wizard", "content_type": "text/plain" },
                    "logo": { "key": "logo.png", "body_base64": "AAEC/w==" },
                },
            })),
            Some(&json!({
                "cache": {
                    "greeting": { "key": "greeting", "value": "hello", "ttl": 60.0 },
                    "alice": { "key": "member:alice", "hash": { "name": "Alice", "visits": 3.0, "ratio": 0.5 } },
                    "queue": { "key": "jobs", "list": ["b", "a"] },
                    "tags": { "key": "tags", "set": ["x", 1] },
                },
            })),
        )?;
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
        let stores = Stores::parse(
            Some(&json!({ "assets.example": { "cover": { "key": "a/cover.txt", "body": "" } } })),
            Some(&json!({ "cache": { "greeting": { "key": "greeting:1", "value": "hi" } } })),
        )?;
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
}
