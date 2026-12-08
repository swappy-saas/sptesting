//! In-memory Pennylane API of a test.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};

use crate::dataset::json_kind;
use crate::stores::PennylaneEntry;

/// Field holding the id of a resource.
const ID: &str = "id";

/// Error of a call to a [`PennylaneStore`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PennylaneError {
    #[error("Pennylane resource {id} of `{collection}` not found")]
    NotFound { collection: String, id: i64 },
    #[error("the body of a Pennylane resource of `{collection}` must be an object, not {found}")]
    NotAnObject {
        collection: String,
        found: &'static str,
    },
    /// Error response of the API, simulated with [`PennylaneStore::fail_next`].
    #[error("Pennylane API error {status}: {message}")]
    Api { status: u16, message: String },
}

/// Call made to a [`PennylaneStore`].
#[derive(Debug, Clone, PartialEq)]
pub enum PennylaneCall {
    Get {
        collection: String,
        id: i64,
    },
    /// `filter` is the field and the value of [`PennylaneStore::list_where`].
    List {
        collection: String,
        filter: Option<(String, Value)>,
    },
    Create {
        collection: String,
        body: Value,
    },
    Update {
        collection: String,
        id: i64,
        patch: Value,
    },
    Delete {
        collection: String,
        id: i64,
    },
}

#[derive(Debug, Default)]
struct Collection {
    resources: BTreeMap<i64, Map<String, Value>>,
    /// Id of the next created resource: ids are never reused, even after a deletion.
    next_id: i64,
}

impl Collection {
    fn insert(&mut self, id: i64, mut fields: Map<String, Value>) -> Map<String, Value> {
        fields.insert(ID.to_owned(), Value::from(id));
        self.next_id = self.next_id.max(id + 1);
        self.resources.insert(id, fields.clone());
        fields
    }
}

#[derive(Debug, Default)]
struct State {
    collections: BTreeMap<String, Collection>,
    calls: Vec<PennylaneCall>,
    next_failures: VecDeque<PennylaneError>,
}

/// In-memory Pennylane API of a test: JSON resources by collection (`customers`, `invoices`…),
/// each with an integer `id`, prefilled from the `pennylane` namespace of the scenario.
///
/// Every test gets its own store (`ctx.pennylane()`): what a test writes is invisible to the
/// others. Clones share the same content, so the code under test can hold a clone (behind the
/// application's own Pennylane client trait) while the test asserts on what it did. Every call
/// is recorded ([`PennylaneStore::calls`]); [`PennylaneStore::peek`] and
/// [`PennylaneStore::peek_all`] read the resources without being recorded.
///
/// A collection named for the first time starts empty.
#[derive(Debug, Clone, Default)]
pub struct PennylaneStore {
    state: Arc<Mutex<State>>,
}

impl PennylaneStore {
    pub(crate) fn from_scenario(
        collections: &BTreeMap<String, BTreeMap<String, PennylaneEntry>>,
    ) -> Self {
        let collections = collections
            .iter()
            .map(|(name, entries)| {
                let mut collection = Collection {
                    next_id: 1,
                    ..Collection::default()
                };
                for entry in entries.values() {
                    collection.insert(entry.id, entry.fields.clone());
                }
                (name.clone(), collection)
            })
            .collect();
        Self {
            state: Arc::new(Mutex::new(State {
                collections,
                ..State::default()
            })),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records `call`, then runs `action` on the collection `collection`, unless a failure set
    /// by [`PennylaneStore::fail_next`] is pending.
    fn run<T>(
        &self,
        call: PennylaneCall,
        collection: &str,
        action: impl FnOnce(&mut Collection) -> Result<T, PennylaneError>,
    ) -> Result<T, PennylaneError> {
        let mut state = self.state();
        state.calls.push(call);
        if let Some(failure) = state.next_failures.pop_front() {
            return Err(failure);
        }
        let collection = state
            .collections
            .entry(collection.to_owned())
            .or_insert_with(|| Collection {
                next_id: 1,
                ..Collection::default()
            });
        action(collection)
    }

    fn not_found(collection: &str, id: i64) -> PennylaneError {
        PennylaneError::NotFound {
            collection: collection.to_owned(),
            id,
        }
    }

    /// Resource `id` of `collection`.
    pub fn get(&self, collection: &str, id: i64) -> Result<Value, PennylaneError> {
        let call = PennylaneCall::Get {
            collection: collection.to_owned(),
            id,
        };
        self.run(call, collection, |resources| {
            resources
                .resources
                .get(&id)
                .map(|fields| Value::Object(fields.clone()))
                .ok_or_else(|| Self::not_found(collection, id))
        })
    }

    /// Resources of `collection`, by increasing id.
    pub fn list(&self, collection: &str) -> Result<Vec<Value>, PennylaneError> {
        let call = PennylaneCall::List {
            collection: collection.to_owned(),
            filter: None,
        };
        self.run(call, collection, |resources| {
            Ok(resources
                .resources
                .values()
                .map(|fields| Value::Object(fields.clone()))
                .collect())
        })
    }

    /// Resources of `collection` whose field `field` equals `value`, by increasing id.
    pub fn list_where(
        &self,
        collection: &str,
        field: &str,
        value: &Value,
    ) -> Result<Vec<Value>, PennylaneError> {
        let call = PennylaneCall::List {
            collection: collection.to_owned(),
            filter: Some((field.to_owned(), value.clone())),
        };
        self.run(call, collection, |resources| {
            Ok(resources
                .resources
                .values()
                .filter(|fields| fields.get(field) == Some(value))
                .map(|fields| Value::Object(fields.clone()))
                .collect())
        })
    }

    /// Creates a resource of `collection` from the object `body`: returns its id, the next one
    /// of the collection (an `id` in `body` is replaced).
    pub fn create(&self, collection: &str, body: Value) -> Result<i64, PennylaneError> {
        let call = PennylaneCall::Create {
            collection: collection.to_owned(),
            body: body.clone(),
        };
        self.run(call, collection, |resources| {
            let Value::Object(fields) = body else {
                return Err(PennylaneError::NotAnObject {
                    collection: collection.to_owned(),
                    found: json_kind(&body),
                });
            };
            let id = resources.next_id;
            resources.insert(id, fields);
            Ok(id)
        })
    }

    /// Sets the fields of the object `patch` on resource `id` of `collection` (the other fields
    /// are kept, and so is the `id`); returns the updated resource.
    pub fn update(&self, collection: &str, id: i64, patch: Value) -> Result<Value, PennylaneError> {
        let call = PennylaneCall::Update {
            collection: collection.to_owned(),
            id,
            patch: patch.clone(),
        };
        self.run(call, collection, |resources| {
            let Value::Object(patch) = patch else {
                return Err(PennylaneError::NotAnObject {
                    collection: collection.to_owned(),
                    found: json_kind(&patch),
                });
            };
            let mut fields = resources
                .resources
                .get(&id)
                .cloned()
                .ok_or_else(|| Self::not_found(collection, id))?;
            fields.extend(patch);
            Ok(Value::Object(resources.insert(id, fields)))
        })
    }

    /// Deletes resource `id` of `collection`.
    pub fn delete(&self, collection: &str, id: i64) -> Result<(), PennylaneError> {
        let call = PennylaneCall::Delete {
            collection: collection.to_owned(),
            id,
        };
        self.run(call, collection, |resources| {
            resources
                .resources
                .remove(&id)
                .map(|_| ())
                .ok_or_else(|| Self::not_found(collection, id))
        })
    }

    /// The next call, whatever it is, fails with `failure` (e.g.
    /// `PennylaneError::Api { status: 429, message: "Too Many Requests".into() }`). Successive
    /// calls queue failures for the calls that follow.
    pub fn fail_next(&self, failure: PennylaneError) {
        self.state().next_failures.push_back(failure);
    }

    /// Calls made so far, in order, whether they succeeded or not.
    pub fn calls(&self) -> Vec<PennylaneCall> {
        self.state().calls.clone()
    }

    /// Resource `id` of `collection`, without recording a call.
    pub fn peek(&self, collection: &str, id: i64) -> Option<Value> {
        self.state()
            .collections
            .get(collection)
            .and_then(|resources| resources.resources.get(&id))
            .map(|fields| Value::Object(fields.clone()))
    }

    /// Resources of `collection`, by increasing id, without recording a call.
    pub fn peek_all(&self, collection: &str) -> Vec<Value> {
        self.state()
            .collections
            .get(collection)
            .map(|resources| {
                resources
                    .resources
                    .values()
                    .map(|fields| Value::Object(fields.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn resources_are_created_read_updated_and_deleted() -> TestResult {
        let store = PennylaneStore::default();
        let shared = store.clone();
        let central = store.create("customers", json!({ "name": "Central", "id": 99 }))?;
        let branch = store.create("customers", json!({ "name": "Branch" }))?;
        assert_eq!((central, branch), (1, 2));
        store.create(
            "invoices",
            json!({ "customer_id": central, "amount": "10.00" }),
        )?;
        store.create(
            "invoices",
            json!({ "customer_id": branch, "amount": "20.00" }),
        )?;
        assert_eq!(
            shared.list_where("invoices", "customer_id", &json!(branch))?,
            [json!({ "id": 2, "customer_id": 2, "amount": "20.00" })]
        );
        assert_eq!(
            store.update(
                "customers",
                central,
                json!({ "name": "Central branch", "id": 7 })
            )?,
            json!({ "id": 1, "name": "Central branch" })
        );
        store.delete("customers", branch)?;
        assert_eq!(
            shared.list("customers")?,
            [json!({ "id": 1, "name": "Central branch" })]
        );
        assert_eq!(store.create("customers", json!({ "name": "Night" }))?, 3);
        assert_eq!(
            shared.get("customers", 3)?,
            json!({ "id": 3, "name": "Night" })
        );
        assert_eq!(shared.peek("customers", 2), None);
        assert_eq!(shared.peek_all("missing"), Vec::<Value>::new());
        assert_eq!(
            shared.calls()[..2],
            [
                PennylaneCall::Create {
                    collection: "customers".to_owned(),
                    body: json!({ "name": "Central", "id": 99 }),
                },
                PennylaneCall::Create {
                    collection: "customers".to_owned(),
                    body: json!({ "name": "Branch" }),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn errors_name_the_resource() {
        let store = PennylaneStore::default();
        let message = |result: Result<(), PennylaneError>| result.err().map(|e| e.to_string());
        assert_eq!(
            message(store.get("customers", 4).map(|_| ())).as_deref(),
            Some("Pennylane resource 4 of `customers` not found")
        );
        assert_eq!(
            message(store.delete("customers", 4)).as_deref(),
            Some("Pennylane resource 4 of `customers` not found")
        );
        assert_eq!(
            message(store.create("customers", json!([1])).map(|_| ())).as_deref(),
            Some("the body of a Pennylane resource of `customers` must be an object, not a list")
        );
        store.fail_next(PennylaneError::Api {
            status: 429,
            message: "Too Many Requests".to_owned(),
        });
        assert_eq!(
            message(store.list("customers").map(|_| ())).as_deref(),
            Some("Pennylane API error 429: Too Many Requests")
        );
        assert_eq!(store.calls().len(), 4);
    }
}
