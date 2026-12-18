//! Domain-owned objects and immutable content. This library never advances a Run or Step.
mod catalog;
mod category;
mod citations;
mod content;
mod collections;
mod discovery;
mod exchange;
mod library;
mod library_collections;
mod migration;
mod material_identity;
mod queries;
mod receipts;
mod records;
mod search;
mod search_fields;
mod transfer;
pub use content::{CAPTURE_BUFFER_BYTES, TEXT_INDEX_LIMIT_BYTES};
pub use exchange::{BundleManifest, BundleVersion, ExportRequest, ImportRequest};
pub use migration::MigrationReceipt;
pub use library::LibraryUpdateRequest;
pub use library_collections::{CollectionSaveRequest, CollectionListRequest, CollectionMemberUpdateRequest};
pub use transfer::{TransferMode, TransferRequest};

pub use aros_protocol::UniverseRelationDirection;
pub use aros_protocol::{KnowledgeLibrary, KnowledgeLibraryFilter, KnowledgeLibraryState};
pub use aros_storage::StoreConfig;
use aros_storage::{params, Connection, OptionalExtension, TransactionBehavior};
use base64::{engine::general_purpose::STANDARD, Engine};
use content::ContentStore;
use queries::QueryId as Q;
use records::record;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    #[error("object or version not found in the requested scope")]
    NotFound,
    #[error("{0}")]
    Integrity(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Database(#[from] rusqlite::Error),
    #[error("{0}")]
    Storage(aros_storage::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}

impl From<aros_storage::Error> for Error {
    fn from(error: aros_storage::Error) -> Self {
        match error {
            aros_storage::Error::Sqlite(error) => Self::Database(error),
            error => Self::Storage(error),
        }
    }
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) | Self::Json(_) => "invalid_request",
            Self::Conflict(_) => "conflict",
            Self::NotFound => "not_found",
            Self::Integrity(_) => "integrity_error",
            Self::Io(_) => "io_error",
            Self::Storage(aros_storage::Error::Unavailable(_)) => "unavailable",
            Self::Storage(aros_storage::Error::Timeout(_)) => "timeout",
            Self::Storage(aros_storage::Error::Postgres { code, .. }) if code == "57014" => "timeout",
            Self::Database(_) | Self::Storage(_) => "database_error",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub user_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

impl Scope {
    fn key(&self) -> Result<String> {
        if self.user_id.trim().is_empty()
            || self.workspace_id.trim().is_empty()
            || self
                .project_id
                .as_ref()
                .is_some_and(|v| v.trim().is_empty())
        {
            return Err(Error::Invalid("scope identifiers must not be empty".into()));
        }
        Ok(serde_json::to_string(self)?)
    }
}

/// Selection for reading a scope. Personal research inherits user-wide material;
/// shared-project readers select the project's own material explicitly.
#[derive(Clone, Copy, Serialize)]
pub struct ReadScope<'a> {
    #[serde(flatten)]
    scope: &'a Scope,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    exact_scope: bool,
}

impl Scope {
    pub fn read_scope(&self, exact_scope: bool) -> ReadScope<'_> {
        ReadScope {
            scope: self,
            exact_scope,
        }
    }
}

impl<'a> From<&'a Scope> for ReadScope<'a> {
    fn from(scope: &'a Scope) -> Self {
        scope.read_scope(false)
    }
}

impl ReadScope<'_> {
    fn key(self) -> Result<String> {
        self.scope.key()?;
        Ok(serde_json::to_string(&self)?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ObjectRef {
    pub origin: String,
    pub object_id: String,
    pub version_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadRange {
    #[serde(rename = "ref")]
    pub reference: ObjectRef,
    pub offset: u64,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Relation {
    pub predicate: String,
    pub target: ObjectRef,
    #[serde(default)]
    pub conditions: BTreeMap<String, Value>,
    #[serde(default)]
    pub sources: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishRequest {
    pub command_id: String,
    pub scope: Scope,
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub source_path: Option<String>,
    #[serde(default)]
    pub media_type: Option<String>,
    #[serde(default)]
    pub object_id: Option<String>,
    #[serde(default)]
    pub expected_version: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
    #[serde(default)]
    pub sources: Vec<Value>,
    #[serde(default)]
    pub relations: Vec<Relation>,
}

fn page_limit() -> usize {
    20
}
fn bundle_refs_limit() -> usize {
    100
}
fn read_limit() -> usize {
    65536
}
fn excerpt_limit() -> usize {
    1000
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    CitationStyles {},
    CitationRender(citations::RenderRequest),
    Publish(PublishRequest),
    LibraryRead {
        scope: Scope,
        #[serde(rename = "ref")]
        reference: ObjectRef,
        #[serde(default)]
        exact_scope: bool,
    },
    LibraryUpdate(LibraryUpdateRequest),
    LibraryCollectionRead {
        scope: Scope,
        #[serde(rename = "ref")]
        reference: ObjectRef,
        #[serde(default)]
        exact_scope: bool,
    },
    LibraryCollectionSave(CollectionSaveRequest),
    LibraryCollectionList(CollectionListRequest),
    LibraryMemberUpdate(CollectionMemberUpdateRequest),
    PublicationReceipt {
        command_id: String,
        scope: Scope,
    },
    ExportBundle(ExportRequest),
    ImportBundle(ImportRequest),
    BundleRefs {
        scope: Scope,
        command_id: String,
        cursor: Option<String>,
        #[serde(default = "bundle_refs_limit")]
        limit: usize,
    },
    Discover(discovery::DiscoverRequest),
    SearchExcerpts {
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        locations: Vec<search_fields::Location>,
        #[serde(default = "excerpt_limit")]
        limit: usize,
    },
    SearchField {
        #[serde(rename = "ref")]
        reference: ObjectRef,
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        ordinal: usize,
        #[serde(default)]
        offset: u64,
        #[serde(default = "read_limit")]
        limit: usize,
    },
    Changes {
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        after: u64,
        #[serde(default = "page_limit")]
        limit: usize,
        #[serde(default)]
        searchable_only: bool,
        #[serde(default)]
        include_structured: bool,
        #[serde(default = "default_true")]
        include_count: bool,
    },
    Select {
        refs: Vec<ObjectRef>,
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        through: Option<u64>,
        #[serde(default)]
        include_history: bool,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        category: Option<String>,
        #[serde(default)]
        library_filter: Option<KnowledgeLibraryFilter>,
    },
    Read {
        #[serde(rename = "ref")]
        reference: ObjectRef,
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        offset: u64,
        #[serde(default = "read_limit")]
        limit: usize,
        #[serde(default = "default_true")]
        include_object: bool,
    },
    ReadBatch {
        #[serde(rename = "refs")]
        references: Option<Vec<ObjectRef>>,
        ranges: Option<Vec<ReadRange>>,
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        offset: Option<u64>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default = "default_true")]
        include_object: bool,
    },
    Find {
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        query: String,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        category: Option<String>,
        #[serde(default)]
        current_sources_only: bool,
        #[serde(default)]
        library_filter: Option<KnowledgeLibraryFilter>,
        #[serde(default)]
        object_id_prefix: Option<String>,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default = "page_limit")]
        limit: usize,
    },
    History {
        object_id: String,
        #[serde(default)]
        origin: Option<String>,
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default = "page_limit")]
        limit: usize,
    },
    CollectionMembers {
        #[serde(rename = "ref")]
        reference: ObjectRef,
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        through: Option<u64>,
        #[serde(default)]
        previous_version: bool,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default = "page_limit")]
        limit: usize,
    },
    Related {
        #[serde(rename = "ref")]
        reference: ObjectRef,
        scope: Scope,
        #[serde(default)]
        reference_scope: Option<Scope>,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        predicate: Option<String>,
        #[serde(default)]
        direction: UniverseRelationDirection,
        #[serde(default)]
        through: Option<u64>,
        #[serde(default)]
        target_history: bool,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default = "page_limit")]
        limit: usize,
    },
    RelatedBatch {
        refs: Vec<ObjectRef>,
        scope: Scope,
        #[serde(default)]
        exact_scope: bool,
        #[serde(default)]
        predicate: Option<String>,
        #[serde(default)]
        direction: UniverseRelationDirection,
        #[serde(default)]
        through: Option<u64>,
        #[serde(default)]
        target_history: bool,
        #[serde(default = "page_limit")]
        limit: usize,
    },
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    fingerprint: String,
    after: i64,
    through: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relation_ordinal: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    search_score: Option<i64>,
}

pub struct Store {
    connection: Connection,
    origin: String,
    content: ContentStore,
    root: PathBuf,
    storage: StoreConfig,
}

impl Store {
    pub fn open(root: impl AsRef<Path>, origin: Option<&str>) -> Result<Self> {
        Self::open_with_storage(root, origin, &StoreConfig::default())
    }

    pub fn open_with_storage(
        root: impl AsRef<Path>,
        origin: Option<&str>,
        storage: &StoreConfig,
    ) -> Result<Self> {
        catalog::open(root.as_ref(), origin, storage.clone())
    }

    /// Offline catalog migration. Immutable content stays in the same root.
    pub fn migrate_sqlite_to_postgres(
        root: impl AsRef<Path>,
        config: &StoreConfig,
    ) -> Result<MigrationReceipt> {
        migration::migrate(root.as_ref(), config)
    }

    fn check_storage(&self) -> Result<()> {
        catalog::check_marker(&self.root, &self.storage, Some(&self.origin))
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn execute(&mut self, request: Request) -> Result<Value> {
        self.check_storage()?;
        match request {
            Request::CitationStyles {} => Ok(citations::styles()),
            Request::CitationRender(request) => citations::render(request),
            Request::Publish(request) => self.publish(request),
            Request::LibraryRead { scope, reference, exact_scope } =>
                self.library_read(&reference, scope.read_scope(exact_scope)),
            Request::LibraryUpdate(request) => self.library_update(request),
            Request::LibraryCollectionRead { scope, reference, exact_scope } =>
                self.library_collection_read(&reference,scope.read_scope(exact_scope)),
            Request::LibraryCollectionSave(request) => self.library_collection_save(request),
            Request::LibraryCollectionList(request) => self.library_collection_list(request),
            Request::LibraryMemberUpdate(request) => self.library_member_update(request),
            Request::PublicationReceipt { command_id, scope } => self
                .publication_receipt(&command_id, &scope)
                .map(|receipt| receipt.unwrap_or(Value::Null)),
            Request::ExportBundle(request) => self.export_bundle(request),
            Request::ImportBundle(request) => self.import_bundle(request),
            Request::BundleRefs { scope, command_id, cursor, limit } =>
                self.bundle_refs(&scope, &command_id, cursor.as_deref(), limit),
            Request::Discover(request) => self.discover(request),
            Request::SearchExcerpts { scope, exact_scope, locations, limit } =>
                self.search_excerpts(&locations, scope.read_scope(exact_scope), limit),
            Request::SearchField { reference, scope, exact_scope, ordinal, offset, limit } =>
                self.search_field(&reference, scope.read_scope(exact_scope), ordinal, offset, limit),
            Request::Changes { scope, exact_scope, after, limit, searchable_only, include_structured, include_count } =>
                self.changes(scope.read_scope(exact_scope), after, limit, searchable_only, include_structured, include_count),
            Request::Select { refs, scope, exact_scope, through, include_history, kind, category, library_filter } =>
                self.select_filtered(&refs, scope.read_scope(exact_scope), through, include_history, kind.as_deref(), category.as_deref(), library_filter.as_ref()),
            Request::Read {
                reference,
                scope,
                exact_scope,
                offset,
                limit,
                include_object,
            } => self.read_projection(&reference, scope.read_scope(exact_scope), offset, limit, include_object),
            Request::ReadBatch { references, ranges, scope, exact_scope, offset, limit, include_object } => {
                let scope = scope.read_scope(exact_scope);
                match (references, ranges) {
                    (Some(refs), None) => {
                        let ranges: Vec<_> = refs.into_iter().map(|reference| ReadRange {
                            reference, offset: offset.unwrap_or(0), limit: limit.unwrap_or_else(read_limit),
                        }).collect();
                        self.read_ranges_projection(&ranges, scope, include_object)
                    },
                    (None, Some(ranges)) if offset.is_none() && limit.is_none() =>
                        self.read_ranges_projection(&ranges, scope, include_object),
                    (None, Some(_)) => Err(Error::Invalid(
                        "ranges require per-item offset and limit, not a common range".into(),
                    )),
                    _ => Err(Error::Invalid("provide exactly one of refs or ranges".into())),
                }
            },
            Request::Find {
                scope,
                exact_scope,
                query,
                kind,
                category,
                current_sources_only,
                library_filter,
                object_id_prefix,
                cursor,
                limit,
            } => self.find_category_prefixed(
                scope.read_scope(exact_scope),
                &query,
                kind.as_deref(),
                category.as_deref(),
                current_sources_only,
                cursor.as_deref(),
                limit,
                library_filter.as_ref(),
                object_id_prefix.as_deref(),
            ),
            Request::History {
                object_id,
                origin,
                scope,
                exact_scope,
                cursor,
                limit,
            } => self.history_from(
                origin.as_deref().unwrap_or(&self.origin),
                &object_id,
                scope.read_scope(exact_scope),
                cursor.as_deref(),
                limit,
            ),
            Request::CollectionMembers { reference, scope, exact_scope, through, previous_version, cursor, limit }
                => self.collection_members(&reference, scope.read_scope(exact_scope), through, previous_version, cursor.as_deref(), limit),
            Request::Related {
                reference,
                scope,
                reference_scope,
                exact_scope,
                predicate,
                direction,
                through,
                target_history,
                cursor,
                limit,
            } => self.related_scoped(
                &reference,
                scope.read_scope(exact_scope),
                reference_scope.as_ref().map(|scope| scope.read_scope(exact_scope)),
                predicate.as_deref(),
                cursor.as_deref(),
                limit,
                direction,
                through,
                target_history,
            ),
            Request::RelatedBatch { refs, scope, exact_scope, predicate, direction, through, target_history, limit }
                => self.related_many(&refs, scope.read_scope(exact_scope), predicate.as_deref(), limit,
                    direction, through, target_history),
        }
    }

    pub fn publish(&mut self, request: PublishRequest) -> Result<Value> {
        let encoded = request_hash(&request)?;
        self.publish_with_hash(request, &encoded)
    }

    pub(crate) fn publish_with_hash(
        &mut self,
        request: PublishRequest,
        encoded: &str,
    ) -> Result<Value> {
        self.publish_with_projection(request,encoded,|_,object|Ok(object))
    }

    pub(crate) fn publish_with_projection(
        &mut self,
        mut request: PublishRequest,
        encoded: &str,
        project: impl FnOnce(&Connection,Value) -> Result<Value>,
    ) -> Result<Value> {
        self.check_storage()?;
        let scope = request.scope.key()?;
        if request.command_id.trim().is_empty()
            || request.kind.trim().is_empty()
            || request.title.trim().is_empty()
            || request
                .object_id
                .as_ref()
                .is_some_and(|v| v.trim().is_empty())
        {
            return Err(Error::Invalid(
                "command_id, kind, title and object_id must not be empty".into(),
            ));
        }
        if request.text.is_some() == request.source_path.is_some() {
            return Err(Error::Invalid(
                "provide exactly one of text or source_path".into(),
            ));
        }
        for relation in &request.relations {
            if relation.predicate.trim().is_empty()
                || relation.target.origin.trim().is_empty()
                || relation.target.object_id.trim().is_empty()
                || relation.target.version_id.trim().is_empty()
            {
                return Err(Error::Invalid(
                    "relations require a predicate and a complete target ref".into(),
                ));
            }
        }
        if let Some(result) = replay(&self.connection, &request.command_id, &encoded)? {
            return Ok(result);
        }
        let media_type = request
            .media_type
            .as_deref()
            .unwrap_or(if request.text.is_some() {
                "text/plain; charset=utf-8"
            } else {
                "application/octet-stream"
            });
        let object_id = request
            .object_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        object_revision(
            &self.connection,
            &self.origin,
            &object_id,
            &scope,
            &request.kind,
            request.expected_version.as_deref(),
        )?;
        // Structured owner records are indexed from their selected scientific
        // fields below, never from a second full copy of canonical JSON.
        let index_media = if search_fields::supported(&request.kind, media_type) {
            "application/octet-stream"
        } else { media_type };
        let captured = match (request.text.take(), &request.source_path) {
            (Some(text), None) => self.content.capture_owned_text(text, index_media)?,
            (None, Some(path)) => self.content.capture_file(Path::new(path), index_media)?,
            _ => unreachable!(),
        };
        let digest = captured.sha256.clone();
        let size_bytes = captured.size_bytes;
        let index = self.content.publish(captured)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.query_row(Q::WriterLock.sql(), [], |_| Ok(()))?;
        catalog::check_marker(&self.root, &self.storage, Some(&self.origin))?;
        if let Some(result) = replay(&transaction, &request.command_id, &encoded)? {
            return Ok(result);
        }
        let revision = object_revision(
            &transaction,
            &self.origin,
            &object_id,
            &scope,
            &request.kind,
            request.expected_version.as_deref(),
        )?;
        let version_id = Uuid::new_v4().to_string();
        transaction.execute(Q::InsertContent.sql(), params![digest, size_bytes])?;
        transaction.execute(
            Q::UpsertHead.sql(),
            params![self.origin, object_id, scope, request.kind, version_id],
        )?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let seq: i64 = transaction.query_row(
            Q::InsertVersion.sql(),
            params![
                self.origin,
                version_id,
                object_id,
                revision,
                digest,
                request.title,
                media_type,
                serde_json::to_string(&request.metadata)?,
                serde_json::to_string(&request.sources)?,
                now,
                index.status,
                index.text.len() as u64,
                index.reason
            ],
            |r| r.get(0),
        )?;
        search::insert(&transaction, seq, &request.title, index.text, &request.kind, &request.metadata)?;
        collections::index_version(&transaction, &self.content, seq, &request.kind,
            &request.metadata, &request.scope, &digest, size_bytes)?;
        search_fields::index_version(&transaction, &self.content, seq, &request.kind,
            media_type, &request.metadata, &digest, size_bytes)?;
        for (ordinal, relation) in request.relations.iter().enumerate() {
            transaction.execute(
                Q::InsertRelation.sql(),
                params![
                    self.origin,
                    version_id,
                    ordinal as i64,
                    relation.predicate,
                    relation.target.origin,
                    relation.target.object_id,
                    relation.target.version_id,
                    serde_json::to_string(&relation.conditions)?,
                    serde_json::to_string(&relation.sources)?
                ],
            )?;
        }
        let reference = ObjectRef {
            origin: self.origin.clone(),
            object_id,
            version_id,
        };
        library_collections::index_publication(&transaction,&reference,&request.kind,&request.scope,&request.relations)?;
        let result = project(&transaction,record(&transaction, &reference, &request.scope)?)?;
        transaction.execute(
            Q::InsertCommand.sql(),
            params![request.command_id, encoded, serde_json::to_string(&result)?],
        )?;
        transaction.commit()?;
        Ok(result)
    }

    /// Open one immutable version for streaming, after applying the caller's
    /// read selection. No workspace path or later object head is substituted.
    pub fn open_content<'a>(
        &self,
        reference: &ObjectRef,
        scope: impl Into<ReadScope<'a>>,
    ) -> Result<(Value, fs::File)> {
        self.check_storage()?;
        let object = record(&self.connection, reference, scope)?;
        let file = self.content.open_file(
            object["sha256"].as_str().unwrap(),
            object["size_bytes"].as_u64().unwrap(),
        )?;
        Ok((object, file))
    }

    pub fn content_path<'a>(
        &self,
        reference: &ObjectRef,
        scope: impl Into<ReadScope<'a>>,
    ) -> Result<(Value, PathBuf)> {
        let (object, _file) = self.open_content(reference, scope)?;
        let path = self.content.path(object["sha256"].as_str().unwrap())?;
        Ok((object, path))
    }

    pub fn read<'a>(
        &self,
        reference: &ObjectRef,
        scope: impl Into<ReadScope<'a>>,
        offset: u64,
        limit: usize,
    ) -> Result<Value> {
        self.read_projection(reference, scope.into(), offset, limit, true)
    }

    fn read_projection(
        &self, reference: &ObjectRef, scope: ReadScope<'_>,
        offset: u64, limit: usize, include_object: bool,
    ) -> Result<Value> {
        self.check_storage()?;
        if !(1..=1_048_576).contains(&limit) {
            return Err(Error::Invalid("read limit must be 1..1048576 bytes".into()));
        }
        let object = if include_object { Some(record(&self.connection, reference, scope)?) } else { None };
        let (sha256, total) = match &object {
            Some(object) => (object["sha256"].as_str().unwrap().to_owned(), object["size_bytes"].as_u64().unwrap()),
            None => records::content_page(&self.connection, std::slice::from_ref(reference), scope)?.remove(0),
        };
        if offset > total {
            return Err(Error::Invalid("offset exceeds content size".into()));
        }
        let bytes = self.content.read(&sha256, total, offset, limit)?;
        let end = offset + bytes.len() as u64;
        let mut result = json!({"ref":reference,"offset":offset,"total_bytes":total,
            "next_offset":if end < total { Some(end) } else { None },
            "text":std::str::from_utf8(&bytes).ok(),"data_base64":STANDARD.encode(&bytes)});
        if let Some(object) = object {
            result["object"] = object;
        }
        Ok(result)
    }

    /// Read prefixes of exact versions with one catalog query and one process.
    /// Each result retains the ordinary read cursor for longer source bodies.
    pub fn read_batch<'a>(
        &self,
        references: &[ObjectRef],
        scope: impl Into<ReadScope<'a>>,
        limit: usize,
    ) -> Result<Value> {
        self.read_batch_at(references, scope, 0, limit)
    }

    pub fn read_batch_at<'a>(
        &self,
        references: &[ObjectRef],
        scope: impl Into<ReadScope<'a>>,
        offset: u64,
        limit: usize,
    ) -> Result<Value> {
        check_limit(references.len())?;
        let ranges: Vec<_> = references.iter().map(|reference| ReadRange {
            reference: reference.clone(), offset, limit,
        }).collect();
        self.read_ranges(&ranges, scope)
    }

    /// Read independently located byte ranges, retaining request order and duplicates.
    pub fn read_ranges<'a>(
        &self,
        ranges: &[ReadRange],
        scope: impl Into<ReadScope<'a>>,
    ) -> Result<Value> {
        self.read_ranges_projection(ranges, scope.into(), true)
    }

    fn read_ranges_projection(
        &self, ranges: &[ReadRange], scope: ReadScope<'_>, include_object: bool,
    ) -> Result<Value> {
        self.check_storage()?;
        check_limit(ranges.len())?;
        if ranges.iter().any(|range| !(1..=65_536).contains(&range.limit)) {
            return Err(Error::Invalid("batch read limit must be 1..65536 bytes per object".into()));
        }
        let references: Vec<_> = ranges.iter().map(|range| range.reference.clone()).collect();
        let objects = if include_object {
            records::page(&self.connection, &references, scope, i64::MAX)?
        } else { Vec::new() };
        let contents = if include_object {
            objects.iter().map(|object| (object["sha256"].as_str().unwrap().to_owned(),
                object["size_bytes"].as_u64().unwrap())).collect()
        } else {
            records::content_page(&self.connection, &references, scope)?
        };
        let mut items = Vec::with_capacity(ranges.len());
        for (range, (sha256, total)) in ranges.iter().zip(contents) {
            let ReadRange { reference, offset, limit } = range;
            let (offset, limit) = (*offset, *limit);
            if offset > total {
                return Err(Error::Invalid("batch read offset exceeds a source's size".into()));
            }
            let bytes = self.content.read(&sha256, total, offset, limit)?;
            let end = offset + bytes.len() as u64;
            items.push(json!({"ref":reference,"offset":offset,"total_bytes":total,
                "next_offset":if end < total {Some(end)} else {None},"data_base64":STANDARD.encode(bytes)}));
        }
        for (item, object) in items.iter_mut().zip(objects) {
            item["object"] = object;
        }
        Ok(json!({"items":items}))
    }

    pub fn find<'a>(
        &self,
        scope: impl Into<ReadScope<'a>>,
        query: &str,
        kind: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Value> {
        self.find_category(scope, query, kind, None, false, cursor, limit)
    }

    /// Filter before pagination. Explicit parsed kinds use their pinned original;
    /// current_sources_only selects the original's latest version at the cursor's cut.
    pub fn find_category<'a>(
        &self,
        scope: impl Into<ReadScope<'a>>,
        query: &str,
        kind: Option<&str>,
        category: Option<&str>,
        current_sources_only: bool,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Value> {
        self.find_category_filtered(scope, query, kind, category, current_sources_only, cursor, limit, None)
    }

    pub fn find_category_filtered<'a>(
        &self,
        scope: impl Into<ReadScope<'a>>,
        query: &str,
        kind: Option<&str>,
        category: Option<&str>,
        current_sources_only: bool,
        cursor: Option<&str>,
        limit: usize,
        library_filter: Option<&KnowledgeLibraryFilter>,
    ) -> Result<Value> {
        self.find_category_prefixed(scope, query, kind, category, current_sources_only, cursor, limit, library_filter, None)
    }

    fn find_category_prefixed<'a>(
        &self,
        scope: impl Into<ReadScope<'a>>,
        query: &str,
        kind: Option<&str>,
        category: Option<&str>,
        current_sources_only: bool,
        cursor: Option<&str>,
        limit: usize,
        library_filter: Option<&KnowledgeLibraryFilter>,
        object_id_prefix: Option<&str>,
    ) -> Result<Value> {
        let scope = scope.into();
        self.check_storage()?;
        check_limit(limit)?;
        let selected = category::selector(category)?;
        let library_filter = library::filter_json(library_filter)?;
        if current_sources_only && !matches!(kind, Some("representation" | "representation_part")) {
            return Err(Error::Invalid(
                "current_sources_only requires representation or representation_part kind".into(),
            ));
        }
        let key = scope.key()?;
        let mut selection = if let Some(category) = category {
            json!(["find", key, query, kind, category])
        } else {
            json!(["find", key, query, kind])
        };
        if current_sources_only {
            selection
                .as_array_mut()
                .unwrap()
                .push(json!({"current_sources_only":true}));
        }
        // Preserve ordinary saved cursors while binding non-default filters.
        if library_filter != "{}" {
            selection.as_array_mut().unwrap().push(json!({"library_filter":library_filter}));
        }
        if let Some(prefix) = object_id_prefix {
            selection.as_array_mut().unwrap().push(json!({"object_id_prefix":prefix}));
        }
        let fingerprint = hash(serde_json::to_string(&selection)?.as_bytes());
        let mut page = self.cursor(cursor, fingerprint)?;
        let mut rows = Vec::new();
        if query.trim().is_empty() {
            let mut statement = self
                .connection
                .prepare(Q::Find.category_sql(category.is_some(), current_sources_only))?;
            for row in statement.query_map(
                params![
                    key,
                    kind,
                    page.after,
                    page.through,
                    limit as i64 + 1,
                    selected,
                    current_sources_only,
                    library_filter,
                    object_id_prefix
                ],
                row_identity,
            )? {
                rows.push(row?);
            }
        } else {
            // Old sequence cursors keep their order. New searches use stable
            // document relevance with the sequence as a deterministic tie-break.
            let ranked = cursor.is_none() || page.search_score.is_some();
            let sql = Q::FindText.category_sql(category.is_some(), current_sources_only);
            let (query, pg_sql) = if self.connection.is_postgres() {
                let compiled = search::postgres_query(query)?;
                let scores = compiled.eligible_scores();
                (
                    compiled.parameter,
                    sql.postgres.replace("{search_scores}", &scores),
                )
            } else {
                (search::sqlite_query(query), String::new())
            };
            let mut statement = self.connection.prepare(aros_storage::Sql::new(
                "Universe full-text search",
                sql.sqlite,
                &pg_sql,
            ))?;
            let matches = statement.query_map(
                params![
                    key,
                    kind,
                    page.after,
                    page.through,
                    query,
                    limit as i64 + 1,
                    selected,
                    current_sources_only,
                    page.search_score,
                    ranked,
                    library_filter,
                    object_id_prefix
                ],
                |row| Ok((row_identity(row)?, row.get::<_, i64>(4)?)),
            ).map_err(search::query_error)?;
            for matched in matches {
                let (row, score) = matched?;
                if ranked && rows.len() < limit {
                    page.search_score = Some(score);
                }
                rows.push(row);
            }
        }
        let coverage = self.connection.query_row(
            Q::IndexCoverage.category_sql(category.is_some(), current_sources_only),
            params![key, kind, page.through, selected, current_sources_only, library_filter, object_id_prefix],
            |r| {
                Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, u64>(1)?,
                    r.get::<_, u64>(2)?,
                    r.get::<_, u64>(3)?,
                ))
            },
        )?;
        let mut result = self.object_page_selected(rows, scope, page, limit, selected, !current_sources_only)?;
        result["index_coverage"] = json!({"objects":coverage.0,"complete_bodies":coverage.1,"prefix_bodies":coverage.2,"unindexed_bodies":coverage.3,"body_complete":coverage.0 == coverage.1,"title_complete":true});
        Ok(result)
    }

    pub fn history<'a>(
        &self,
        object_id: &str,
        scope: impl Into<ReadScope<'a>>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Value> {
        let scope = scope.into();
        self.history_from(&self.origin, object_id, scope, cursor, limit)
    }

    pub fn history_from<'a>(
        &self,
        origin: &str,
        object_id: &str,
        scope: impl Into<ReadScope<'a>>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Value> {
        let scope = scope.into();
        self.check_storage()?;
        check_limit(limit)?;
        let key = scope.key()?;
        let exists: bool = self.connection.query_row(
            Q::ObjectVisible.sql(),
            params![object_id, key, origin],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(Error::NotFound);
        }
        let fingerprint =
            hash(serde_json::to_string(&json!(["history", key, origin, object_id]))?.as_bytes());
        let page = self.cursor(cursor, fingerprint)?;
        let mut statement = self.connection.prepare(Q::History.sql())?;
        let rows = statement
            .query_map(
                params![
                    object_id,
                    page.after,
                    page.through,
                    limit as i64 + 1,
                    origin
                ],
                row_identity,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.object_page(rows, scope, page, limit)
    }

    pub fn related<'a>(
        &self,
        reference: &ObjectRef,
        scope: impl Into<ReadScope<'a>>,
        predicate: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Value> {
        self.related_out(reference, scope.into(), predicate, cursor, limit, None)
    }

    fn related_out(
        &self,
        reference: &ObjectRef,
        scope: ReadScope<'_>,
        predicate: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        through: Option<u64>,
    ) -> Result<Value> {
        self.check_storage()?;
        check_limit(limit)?;
        let fingerprint = hash(
            serde_json::to_string(&json!(["related", scope, reference, predicate]))?.as_bytes(),
        );
        let page = self.cursor_at(cursor, fingerprint, through)?;
        self.related_reference(reference, scope, page.through)?;
        let mut statement = self.connection.prepare(Q::Related.sql())?;
        let rows = statement
            .query_map(
                params![
                    reference.version_id,
                    page.after,
                    predicate,
                    limit as i64 + 1,
                    reference.origin
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let more = rows.len() > limit;
        let mut items = Vec::new();
        let mut after = page.after;
        for (ordinal, predicate, origin, object_id, version_id, conditions, sources) in
            rows.into_iter().take(limit)
        {
            after = ordinal + 1;
            items.push(json!({"subject":reference,"predicate":predicate,"target":ObjectRef{origin,object_id,version_id},"conditions":serde_json::from_str::<Value>(&conditions)?,"sources":serde_json::from_str::<Value>(&sources)?}));
        }
        let source_cut = page.through;
        Ok(json!({"items":items,"next_cursor":next_cursor(page,after,more)?,"source_cut":source_cut}))
    }

    /// Read incident edges without changing their subject/target orientation.
    /// Incoming edges retain every visible historical subject version at the
    /// pinned watermark. Later revisions cannot erase earlier lineage.
    pub fn related_with_direction<'a>(
        &self,
        reference: &ObjectRef,
        scope: impl Into<ReadScope<'a>>,
        predicate: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        direction: UniverseRelationDirection,
    ) -> Result<Value> {
        self.related_at(reference, scope, predicate, cursor, limit, direction, None, false)
    }

    /// Open relation pages for several exact refs at one catalog cut. Each page
    /// retains the ordinary related cursor, including its scope and selection.
    pub fn related_many<'a>(
        &self,
        references: &[ObjectRef],
        scope: impl Into<ReadScope<'a>>,
        predicate: Option<&str>,
        limit: usize,
        direction: UniverseRelationDirection,
        through: Option<u64>,
        target_history: bool,
    ) -> Result<Value> {
        self.check_storage()?;
        check_limit(references.len())?;
        check_limit(limit)?;
        let scope = scope.into();
        let through = self.cursor_at(None, String::new(), through)?.through as u64;
        let mut items = Vec::with_capacity(references.len());
        for reference in references {
            let mut page = self.related_at(reference, scope, predicate, None, limit,
                direction, Some(through), target_history)?;
            page.as_object_mut().unwrap().remove("source_cut");
            page["ref"] = json!(reference);
            items.push(page);
        }
        Ok(json!({"items":items,"source_cut":through}))
    }

    pub fn related_at<'a>(
        &self,
        reference: &ObjectRef,
        scope: impl Into<ReadScope<'a>>,
        predicate: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        direction: UniverseRelationDirection,
        through: Option<u64>,
        target_history: bool,
    ) -> Result<Value> {
        self.related_scoped(reference, scope.into(), None, predicate, cursor, limit,
            direction, through, target_history)
    }

    fn related_scoped(
        &self,
        reference: &ObjectRef,
        scope: ReadScope<'_>,
        reference_scope: Option<ReadScope<'_>>,
        predicate: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        direction: UniverseRelationDirection,
        through: Option<u64>,
        target_history: bool,
    ) -> Result<Value> {
        if reference_scope.is_some() && direction != UniverseRelationDirection::In {
            return Err(Error::Invalid("reference_scope requires incoming relations".into()));
        }
        if direction == UniverseRelationDirection::Out {
            if target_history {
                return Err(Error::Invalid("target_history requires incoming relations".into()));
            }
            return self.related_out(reference, scope, predicate, cursor, limit, through);
        }
        self.check_storage()?;
        check_limit(limit)?;
        let scope_json = scope.key()?;
        let mut selection = json!(["related", scope, reference, predicate, direction]);
        if let Some(reference_scope) = reference_scope {
            selection.as_array_mut().unwrap().push(json!({"reference_scope":reference_scope}));
        }
        if target_history {
            selection.as_array_mut().unwrap().push(json!({"target_history":true}));
        }
        let fingerprint = hash(serde_json::to_string(&selection)?.as_bytes());
        let mut page = self.cursor_at(cursor, fingerprint, through)?;
        // A retained exact source can belong to an older workspace. Its read
        // scope validates that source only; edge subjects still use `scope`.
        let revision = self.related_reference(reference, reference_scope.unwrap_or(scope), page.through)?;
        let raw = Q::RelatedIncident.sql();
        let sql = |pg: bool, raw: &str| {
            let outgoing = if pg { "$10::text='both' AND r.origin=$1 AND r.version_id=$3" }
                           else { "?10='both' AND r.origin=?1 AND r.version_id=?3" };
            raw.replace(" ORDER BY v.seq,r.ordinal", &format!(" AND (({outgoing}) OR {}) ORDER BY v.seq,r.ordinal", library::NOT_TRASHED_SUBJECT))
        };
        let sqlite = sql(false, raw.sqlite);
        let postgres = sql(true, raw.postgres);
        let mut statement = self.connection.prepare(aros_storage::Sql::new("Visible library backlinks", &sqlite, &postgres))?;
        let rows = statement
            .query_map(
                params![
                    reference.origin,
                    reference.object_id,
                    reference.version_id,
                    page.after,
                    page.relation_ordinal.unwrap_or(0),
                    page.through,
                    predicate,
                    scope_json,
                    limit as i64 + 1,
                    direction.as_str(),
                    target_history.then_some(revision)
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        ObjectRef {
                            origin: r.get(2)?,
                            object_id: r.get(3)?,
                            version_id: r.get(4)?,
                        },
                        r.get::<_, String>(5)?,
                        ObjectRef {
                            origin: r.get(6)?,
                            object_id: r.get(7)?,
                            version_id: r.get(8)?,
                        },
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let more = rows.len() > limit;
        let mut after = page.after;
        let mut items = Vec::new();
        for (seq, ordinal, subject, predicate, target, conditions, sources) in
            rows.into_iter().take(limit)
        {
            after = seq;
            page.relation_ordinal = Some(ordinal + 1);
            items.push(
                json!({"subject":subject,"predicate":predicate,"target":target,
                "conditions":serde_json::from_str::<Value>(&conditions)?,
                "sources":serde_json::from_str::<Value>(&sources)?}),
            );
        }
        let source_cut = page.through;
        Ok(json!({"items":items,"next_cursor":next_cursor(page,after,more)?,"source_cut":source_cut}))
    }

    fn related_reference(&self, reference: &ObjectRef, scope: ReadScope<'_>, through: i64) -> Result<i64> {
        // Exact reads check ownership and the catalog cut, not search eligibility
        // (a captured member may precede its collection's publication).
        let query = |pg| {
            let p = if pg { "$" } else { "?" };
            format!("SELECT v.revision FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id
                WHERE v.origin={p}1 AND v.object_id={p}2 AND v.version_id={p}3 AND v.seq<={p}4 AND {}", category::visible(pg, "o", 5))
        };
        self.connection.query_row(aros_storage::Sql::new("Exact related source", &query(false), &query(true)),
            params![reference.origin,reference.object_id,reference.version_id,through,scope.key()?], |row| row.get(0)).optional()?
            .ok_or(Error::NotFound)

    }

    fn cursor_at(&self, value: Option<&str>, fingerprint: String, through: Option<u64>) -> Result<Cursor> {
        let mut page = self.cursor(value, fingerprint)?;
        if let Some(through) = through {
            if through > page.through as u64 || (value.is_some() && through != page.through as u64) {
                return Err(Error::Invalid("catalog cut does not match this query".into()));
            }
            page.through = through as i64;
        }
        Ok(page)
    }

    fn cursor(&self, value: Option<&str>, fingerprint: String) -> Result<Cursor> {
        if let Some(value) = value {
            let bytes = STANDARD
                .decode(value)
                .map_err(|_| Error::Invalid("invalid cursor encoding".into()))?;
            let page: Cursor = serde_json::from_slice(&bytes)?;
            if page.fingerprint != fingerprint
                || page.after < 0
                || page.through < 0
                || page.relation_ordinal.is_some_and(|ordinal| ordinal < 0)
                || page.search_score.is_some_and(|score| score < 0)
            {
                return Err(Error::Invalid(
                    "cursor does not belong to this query".into(),
                ));
            }
            Ok(page)
        } else {
            let through = self
                .connection
                .query_row(Q::Watermark.sql(), [], |r| r.get(0))?;
            Ok(Cursor {
                fingerprint,
                after: 0,
                through,
                relation_ordinal: None,
                search_score: None,
            })
        }
    }

    fn object_page(
        &self,
        rows: Vec<(i64, String, String, String)>,
        scope: ReadScope<'_>,
        page: Cursor,
        limit: usize,
    ) -> Result<Value> {
        self.object_page_selected(rows, scope, page, limit, None, true)
    }

    fn object_page_selected(&self, rows: Vec<(i64, String, String, String)>, scope: ReadScope<'_>,
                            page: Cursor, limit: usize, selected: Option<&str>, include_history: bool) -> Result<Value> {
        let more = rows.len() > limit;
        let mut references = Vec::with_capacity(rows.len().min(limit));
        let mut after = page.after;
        for (seq, origin, object_id, version_id) in rows.into_iter().take(limit) {
            after = seq;
            references.push(ObjectRef { origin, object_id, version_id });
        }
        let items = records::page_selected(&self.connection, &references, scope, page.through, selected, include_history)?;
        let source_cut = page.through;
        Ok(json!({"items":items,"next_cursor":next_cursor(page,after,more)?,"source_cut":source_cut}))
    }
}

fn row_identity(row: &aros_storage::Row) -> aros_storage::Result<(i64, String, String, String)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}
fn check_schema(schema: i64) -> Result<()> {
    if !matches!(schema, 0 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10) {
        return Err(Error::Invalid(
            "unsupported Universe schema; supported file-object schemas are 2 through 10".into(),
        ));
    }
    Ok(())
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct DigestWriter(Sha256);
impl Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn request_hash(request: &PublishRequest) -> Result<String> {
    let mut writer = DigestWriter(Sha256::new());
    serde_json::to_writer(&mut writer, request)?;
    Ok(format!("{:x}", writer.0.finalize()))
}

fn object_revision(
    connection: &Connection,
    origin: &str,
    object_id: &str,
    scope: &str,
    kind: &str,
    expected_version: Option<&str>,
) -> Result<i64> {
    let existing: Option<(String, String, String, i64)> = connection
        .query_row(Q::ObjectRevision.sql(), params![object_id, origin], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    match existing {
        Some((owner_scope, current_kind, version, revision)) => {
            if owner_scope != scope {
                return Err(Error::NotFound);
            }
            if current_kind != kind {
                return Err(Error::Conflict("object kind cannot change".into()));
            }
            if expected_version != Some(version.as_str()) {
                return Err(Error::Conflict(
                    "expected_version does not match current object version".into(),
                ));
            }
            Ok(revision + 1)
        }
        None => {
            if expected_version.is_some() {
                return Err(Error::Conflict("cannot revise an absent object".into()));
            }
            Ok(1)
        }
    }
}
fn check_limit(limit: usize) -> Result<()> {
    if !(1..=100).contains(&limit) {
        return Err(Error::Invalid("page limit must be 1..100".into()));
    }
    Ok(())
}
fn next_cursor(mut page: Cursor, after: i64, more: bool) -> Result<Option<String>> {
    page.after = after;
    Ok(if more {
        Some(STANDARD.encode(serde_json::to_vec(&page)?))
    } else {
        None
    })
}
fn replay(connection: &Connection, command_id: &str, request: &str) -> Result<Option<Value>> {
    let stored: Option<(String, String)> = connection
        .query_row(Q::Replay.sql(), [command_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    match stored {
        Some((original, response)) if original == request => {
            Ok(Some(serde_json::from_str(&response)?))
        }
        Some(_) => Err(Error::Conflict(
            "command_id already belongs to a different publication".into(),
        )),
        None => Ok(None),
    }
}
