use std::fmt;
use std::path::PathBuf;

/// "Did you mean ...?" suggestion appended to unknown-name errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion(pub Option<String>);

impl Suggestion {
    /// Candidate closest to `name` (Jaro-Winkler distance), if similar enough.
    pub fn closest<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Self {
        let best = candidates
            .into_iter()
            .map(|candidate| (strsim::jaro_winkler(name, candidate), candidate))
            .filter(|(score, _)| *score >= 0.75)
            .max_by(|a, b| a.0.total_cmp(&b.0));
        Self(best.map(|(_, candidate)| candidate.to_owned()))
    }
}

impl fmt::Display for Suggestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(candidate) => write!(f, " (did you mean `{candidate}`?)"),
            None => Ok(()),
        }
    }
}

/// JSON → rows mapping errors (independent of the database).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MappingError {
    #[error("a scenario must evaluate to an object of tables, got {found}")]
    ScenarioNotAnObject { found: &'static str },
    #[error(
        "unknown table `{table}`{suggestion} (only the tables of the `public` schema are known)"
    )]
    UnknownTable {
        table: String,
        suggestion: Suggestion,
    },
    #[error("table `{table}` must be an object of named rows, got {found}")]
    TableNotAnObject { table: String, found: &'static str },
    #[error("row `{table}.{key}` must be an object, got {found}")]
    RowNotAnObject {
        table: String,
        key: String,
        found: &'static str,
    },
    #[error("row key `{key}` in table `{table}` is invalid: a key is a non-empty string")]
    InvalidKey { table: String, key: String },
    #[error("row `{table}.{key}` is defined twice")]
    DuplicateRow { table: String, key: String },
    #[error("unknown field `{field}` in row `{table}.{key}`{suggestion}")]
    UnknownField {
        table: String,
        key: String,
        field: String,
        suggestion: Suggestion,
    },
    #[error(
        "`{child_table}` has no foreign key to `{parent_table}`: rows of `{child_table}` cannot be nested in `{parent_table}.{key}`"
    )]
    NoLinkForeignKey {
        parent_table: String,
        key: String,
        child_table: String,
    },
    #[error(
        "`{child_table}` has several foreign keys to `{parent_table}` ({columns}): write `'{child_table}.<column>': [...]` in `{parent_table}.{key}`"
    )]
    AmbiguousLinkForeignKey {
        parent_table: String,
        key: String,
        child_table: String,
        columns: String,
    },
    #[error(
        "`{child_table}.{column}` is not a foreign key to `{parent_table}` (nested in `{parent_table}.{key}`)"
    )]
    NotALinkForeignKey {
        parent_table: String,
        key: String,
        child_table: String,
        column: String,
    },
    #[error(
        "nested rows `{child_table}` of `{parent_table}.{key}` must be a list or an object of named rows, got {found}"
    )]
    InvalidChildren {
        parent_table: String,
        key: String,
        child_table: String,
        found: &'static str,
    },
    #[error(
        "column `{column}` of nested row `{table}.{key}` is already set by its parent: remove it"
    )]
    LinkColumnSetTwice {
        table: String,
        key: String,
        column: String,
    },
    #[error(
        "relation alias `{alias}` in row `{table}.{key}` expects a list of references `'@pg.{target}.<key>'`"
    )]
    InvalidAliasValue {
        table: String,
        key: String,
        alias: String,
        target: String,
    },
    #[error(
        "relation alias `{alias}` in row `{table}.{key}` references `{reference}`, which is not a row of `{target}`"
    )]
    AliasTargetMismatch {
        table: String,
        key: String,
        alias: String,
        reference: String,
        target: String,
    },
    #[error("invalid relation alias `{alias}`: {reason}")]
    InvalidRelation { alias: String, reason: String },
    #[error(transparent)]
    Reference(#[from] ReferenceError),
    #[error("invalid reference `{reference}`: unknown table{suggestion}")]
    ReferenceUnknownTable {
        reference: String,
        suggestion: Suggestion,
    },
    #[error("invalid reference `{reference}`: no row `{key}` in `{table}`{suggestion}")]
    ReferenceUnknownRow {
        reference: String,
        table: String,
        key: String,
        suggestion: Suggestion,
    },
    #[error("`{table}.{column}` references `{expected}` but `{reference}` is a row of `{found}`")]
    ReferenceWrongTable {
        table: String,
        column: String,
        reference: String,
        expected: String,
        found: String,
    },
    #[error(
        "`{table}.{column}` is a foreign key to a column of `{referenced_table}` that is not its primary key: write the value explicitly"
    )]
    ForeignKeyNotOnPrimaryKey {
        table: String,
        column: String,
        referenced_table: String,
    },
    #[error("`{reference}` cannot be referenced: table `{table}` has no single-column primary key")]
    NotReferenceable { reference: String, table: String },
    #[error("`{reference}` cannot be written into `{table}.{column}` of type {sql_type}")]
    ReferenceTypeMismatch {
        reference: String,
        table: String,
        column: String,
        sql_type: String,
    },
    #[error("invalid value for `{table}.{column}` ({sql_type}) in row `{key}`: {reason}")]
    InvalidValue {
        table: String,
        key: String,
        column: String,
        sql_type: String,
        reason: String,
    },
    #[error("`{table}.{column}` is generated by the database and cannot be written (row `{key}`)")]
    GeneratedColumn {
        table: String,
        key: String,
        column: String,
    },
    #[error(
        "cannot generate a value for `{table}.{column}` ({sql_type}, NOT NULL, no default) in row `{key}`: set it explicitly"
    )]
    CannotGenerate {
        table: String,
        key: String,
        column: String,
        sql_type: String,
    },
    #[error("primary keys of `{table}` reference each other in a cycle ({keys})")]
    CyclicPrimaryKeys { table: String, keys: String },
    #[error("rows `{table}.{first}` and `{table}.{second}` have the same primary key {value}")]
    DuplicatePrimaryKey {
        table: String,
        first: String,
        second: String,
        value: String,
    },
}

/// Framework errors.
#[derive(Debug, thiserror::Error)]
pub enum ScenarioError {
    #[error("sptesting.toml not found in {start} or any parent directory")]
    ConfigNotFound { start: PathBuf },
    #[error("cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid {path}: {source}")]
    ConfigParse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("invalid {path}: `{key}` is \"{value}\", expected {expected}")]
    InvalidSetting {
        path: PathBuf,
        key: &'static str,
        value: String,
        expected: &'static str,
    },
    #[error(
        "invalid {path}: `retention` and its deprecated spelling `retention_days` are both set"
    )]
    ConflictingRetention { path: PathBuf },
    #[error("invalid {path}: `build_concurrency` must be at least 1")]
    InvalidBuildConcurrency { path: PathBuf },
    #[error(
        "DATABASE_URL is not set: it must point to the Postgres server of the tests, as a superuser; sptesting creates its own databases next to the one it names (e.g. postgres://user:password@localhost:5432/postgres)"
    )]
    MissingDatabaseUrl,
    #[error("invalid DATABASE_URL: {0}")]
    InvalidDatabaseUrl(#[source] sqlx::Error),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("schema file {path} failed to apply: {source}")]
    SchemaApply {
        path: PathBuf,
        #[source]
        source: sqlx::Error,
    },
    #[error("jsonnet evaluation of {path} failed: {message}")]
    Jsonnet { path: PathBuf, message: String },
    #[error("{path} does not manifest as JSON: {source}")]
    JsonnetManifest {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("scenario {path} must evaluate to an object, not {kind}")]
    ScenarioRootNotObject { path: PathBuf, kind: &'static str },
    #[error(
        "scenario {path} has the top-level key `{key}`: the root of a scenario only holds the namespaces `pg`, `s3` and `redis`; put the tables under `pg: {{ … }}`"
    )]
    UnknownNamespace { path: PathBuf, key: String },
    #[error(
        "scenario {path} uses the `{namespace}` namespace, which this version of sptesting does not support yet"
    )]
    UnsupportedNamespace { path: PathBuf, namespace: String },
    #[error("the `pg` namespace of scenario {path} must be an object of tables, not {kind}")]
    PgNotObject { path: PathBuf, kind: &'static str },
    #[error("the introspected schema of the root template is missing: prepare a scenario first")]
    MissingSchemaCache,
    #[error("cannot serialize the introspected schema: {0}")]
    SchemaCache(#[source] serde_json::Error),
    #[error("unknown scenario `{id}`{suggestion}")]
    UnknownScenario { id: String, suggestion: Suggestion },
    #[error("scenario `{id}` ({path}) has no parent scenario file {expected}")]
    MissingParentScenario {
        id: String,
        path: PathBuf,
        expected: PathBuf,
    },
    #[error("scenario `{scenario}`: {source}")]
    Mapping {
        scenario: String,
        #[source]
        source: Box<MappingError>,
    },
    #[error("relations file {path}: {source}")]
    Relations {
        path: PathBuf,
        #[source]
        source: Box<MappingError>,
    },
    #[error(
        "foreign key `{constraint}` of `{table}` is violated by {count} row(s) after loading scenario `{scenario}`"
    )]
    ForeignKeyViolation {
        scenario: String,
        table: String,
        constraint: String,
        count: i64,
    },
    #[error(transparent)]
    Reference(#[from] ReferenceError),
    #[error(
        "unknown reference \"{reference}\": expected \"@pg.<table>.<key>\" naming a row of the scenario"
    )]
    UnknownReference { reference: String },
    #[error("`{reference}` has id {id} which does not convert to {target}")]
    UnconvertibleReference {
        reference: String,
        id: String,
        target: &'static str,
    },
    #[error("field `{field}`: {source}")]
    ScenarioRefField {
        field: String,
        #[source]
        source: Box<ScenarioError>,
    },
}

/// A reference string (`@pg.<table>.<key>`) that cannot be resolved because of its form.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReferenceError {
    #[error("invalid reference \"{reference}\": expected \"@pg.<table>.<key>\"")]
    Invalid { reference: String },
    #[error(
        "unknown reference \"{reference}\": references are namespaced, did you mean \"{suggestion}\"?"
    )]
    NotNamespaced {
        reference: String,
        suggestion: String,
    },
    #[error("unknown reference \"{reference}\": namespace \"{namespace}\" not supported yet")]
    UnsupportedNamespace {
        reference: String,
        namespace: String,
    },
}

impl MappingError {
    /// Converts a reference parsing error, replacing a malformed reference by `invalid`.
    pub(crate) fn from_reference(error: ReferenceError, invalid: impl FnOnce() -> Self) -> Self {
        match error {
            ReferenceError::Invalid { .. } => invalid(),
            other => Self::Reference(other),
        }
    }
}

pub type Result<T, E = ScenarioError> = std::result::Result<T, E>;
