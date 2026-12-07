//! In-memory S3 store of a test.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::stores::S3ObjectSpec;

/// Object of an [`S3Store`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Object {
    pub body: Vec<u8>,
    pub content_type: Option<String>,
}

/// In-memory S3 store of a test: buckets of objects addressed by key, prefilled from the `s3`
/// namespace of the scenario.
///
/// Every test gets its own store (read-only tests included): what a test writes is invisible to
/// the others. Clones share the same content, so the code under test can hold a clone (behind
/// the application's own S3 client trait) while the test asserts on what it wrote.
#[derive(Debug, Clone, Default)]
pub struct S3Store {
    buckets: Arc<Mutex<BTreeMap<String, BTreeMap<String, S3Object>>>>,
}

impl S3Store {
    pub(crate) fn from_scenario(
        buckets: &BTreeMap<String, BTreeMap<String, S3ObjectSpec>>,
    ) -> Self {
        let buckets = buckets
            .iter()
            .map(|(bucket, objects)| {
                let objects = objects
                    .values()
                    .map(|object| {
                        (
                            object.key.clone(),
                            S3Object {
                                body: object.body.clone(),
                                content_type: object.content_type.clone(),
                            },
                        )
                    })
                    .collect();
                (bucket.clone(), objects)
            })
            .collect();
        Self {
            buckets: Arc::new(Mutex::new(buckets)),
        }
    }

    fn buckets(&self) -> MutexGuard<'_, BTreeMap<String, BTreeMap<String, S3Object>>> {
        self.buckets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Object stored under `key` in `bucket`.
    pub fn get(&self, bucket: &str, key: &str) -> Option<S3Object> {
        self.buckets()
            .get(bucket)
            .and_then(|objects| objects.get(key))
            .cloned()
    }

    /// Stores an object under `key` in `bucket` (created if needed), replacing the previous one.
    pub fn put(
        &self,
        bucket: &str,
        key: &str,
        body: impl Into<Vec<u8>>,
        content_type: Option<&str>,
    ) {
        self.buckets().entry(bucket.to_owned()).or_default().insert(
            key.to_owned(),
            S3Object {
                body: body.into(),
                content_type: content_type.map(str::to_owned),
            },
        );
    }

    /// Removes the object stored under `key` in `bucket`; `true` if there was one.
    pub fn delete(&self, bucket: &str, key: &str) -> bool {
        self.buckets()
            .get_mut(bucket)
            .is_some_and(|objects| objects.remove(key).is_some())
    }

    /// Keys of the objects of `bucket` that start with `prefix`, in lexicographic order (as S3
    /// lists them).
    pub fn list(&self, bucket: &str, prefix: &str) -> Vec<String> {
        self.buckets()
            .get(bucket)
            .map(|objects| {
                objects
                    .range(prefix.to_owned()..)
                    .map(|(key, _)| key)
                    .take_while(|key| key.starts_with(prefix))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_are_written_read_listed_and_deleted() {
        let store = S3Store::default();
        let shared = store.clone();
        store.put("covers", "b/2.txt", "two", Some("text/plain"));
        store.put("covers", "a/1.txt", b"one".to_vec(), None);
        store.put("covers", "b/1.txt", "one", None);
        store.put("other", "b/3.txt", "three", None);
        assert_eq!(
            shared.get("covers", "b/2.txt"),
            Some(S3Object {
                body: b"two".to_vec(),
                content_type: Some("text/plain".to_owned()),
            })
        );
        assert_eq!(shared.list("covers", "b/"), ["b/1.txt", "b/2.txt"]);
        assert_eq!(shared.list("covers", ""), ["a/1.txt", "b/1.txt", "b/2.txt"]);
        assert!(shared.list("missing", "").is_empty());
        assert!(store.delete("covers", "b/1.txt"));
        assert!(!store.delete("covers", "b/1.txt"));
        assert_eq!(shared.get("covers", "b/1.txt"), None);
    }
}
