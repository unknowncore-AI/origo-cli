//! Explicit, version-pinned exchange. Archive I/O never holds a catalog writer.
mod closure;
pub(crate) mod reference_pages;
mod spool;
mod stream;
use crate::{content::sync_directory, *};
pub(crate) use spool::Spool;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, Read, Seek, SeekFrom},
};
use tempfile::NamedTempFile;

const FORMAT: &str = "aros-universe-bundle";
const ROOT_LIMIT: usize = 10_000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportRequest {
    pub scope: Scope,
    pub refs: Vec<ObjectRef>,
    pub destination: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportRequest {
    pub command_id: String,
    pub scope: Scope,
    pub source_path: String,
    pub bundle_sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleManifest {
    pub format: String,
    pub format_version: u32,
    pub exported_by: String,
    pub versions: Vec<BundleVersion>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BundleVersion {
    #[serde(rename = "ref")]
    pub reference: ObjectRef,
    pub scope: Scope,
    pub kind: String,
    pub revision: i64,
    pub sha256: String,
    pub size_bytes: u64,
    pub title: String,
    pub media_type: String,
    pub metadata: BTreeMap<String, Value>,
    pub sources: Vec<Value>,
    pub created_at_ms: i64,
    pub relations: Vec<Relation>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CollectionEntry {
    File(CollectionFile),
    Directory,
    Symlink,
}

struct CollectionFile(Option<CollectionMember>);

impl<'de> Deserialize<'de> for CollectionFile {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        // An uncaptured file has only its manifest path/error. Once a reference
        // is supplied, every existing captured-member field remains required.
        if value.get("ref").is_none() {
            return Ok(Self(None));
        }
        serde_json::from_value(value)
            .map(|member| Self(Some(member)))
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Deserialize)]
struct CollectionMember {
    #[serde(rename = "ref")]
    reference: ObjectRef,
    scope: Scope,
    sha256: String,
    size_bytes: u64,
    media_type: String,
}

pub(crate) fn archive_source(version: &BundleVersion) -> Result<Option<ObjectRef>> {
    if version.kind != "material"
        || version
            .metadata
            .get("collection")
            .is_none_or(|value| value["schema_version"] != 1)
    {
        return Ok(None);
    }
    let Some(value) = version.metadata.get("archive_ref") else {
        return Ok(None);
    };
    let reference: ObjectRef = serde_json::from_value(value.clone())?;
    validate_ref(&reference)?;
    if !version
        .relations
        .iter()
        .any(|relation| relation.predicate == "derived_from" && relation.target == reference)
    {
        return Err(Error::Integrity(
            "archive collection has no matching source relation".into(),
        ));
    }
    Ok(Some(reference))
}

impl Store {
    pub fn export_bundle(&self, request: ExportRequest) -> Result<Value> {
        self.check_storage()?;
        request.scope.key()?;
        if request.refs.is_empty() || request.refs.len() > ROOT_LIMIT {
            return Err(Error::Invalid("select 1..10000 exact version refs".into()));
        }
        let cut: i64 = self
            .connection
            .query_row(Q::Watermark.sql(), [], |row| row.get(0))?;
        let mut versions = Spool::new(&self.content, self.origin.clone())?;
        for reference in &request.refs {
            versions.push(
                &self.closure_version(&versions, reference, &request.scope, Some(cut))?,
                &request.scope,
            )?;
        }
        for reference in &request.refs {
            versions.mark(reference)?;
        }
        self.expand_collection_closure(&mut versions, &request.scope, Some(cut))?;
        let mut encoded = self.content.staging_file()?;
        versions.manifest(&mut encoded)?;
        let manifest_size = encoded.as_file().metadata()?.len();
        encoded.seek(SeekFrom::Start(0))?;
        let destination = Path::new(&request.destination);
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut staged = NamedTempFile::new_in(parent)?;
        {
            let mut archive = tar::Builder::new(&mut staged);
            append(&mut archive, "manifest.json", manifest_size, &mut encoded)?;
            versions.blobs(|sha256, size| {
                let mut reader = HashedReader::new(self.content.open_file(sha256, size)?);
                append(&mut archive, &format!("blobs/{sha256}"), size, &mut reader)?;
                if reader.size != size || reader.digest() != sha256 {
                    return Err(Error::Integrity(
                        "export content does not match its recorded SHA-256".into(),
                    ));
                }
                Ok(())
            })?;
            archive.finish()?;
        }
        staged.as_file().sync_all()?;
        staged.seek(SeekFrom::Start(0))?;
        let (digest, size) = digest_reader(&mut staged)?;
        match staged.persist_noclobber(destination) {
            Ok(_) => {}
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(destination)?.is_file()
                    || digest_reader(File::open(destination)?)? != (digest.clone(), size)
                {
                    return Err(Error::Conflict(
                        "destination already holds different bytes".into(),
                    ));
                }
            }
            Err(error) => return Err(error.error.into()),
        }
        sync_directory(parent)?;
        Ok(
            json!({"destination":request.destination,"bundle_sha256":digest,
            "size_bytes":size,"version_count":versions.len(),
            "blob_count":versions.blob_count()?,"refs":request.refs,"format_version":1}),
        )
    }

    /// Dependencies come from the immutable collection itself, never a live
    /// directory or a rebuildable index. Validate every retained member.
    fn collection_dependencies(
        &self,
        version: &BundleVersion,
        mut visit: impl FnMut(&ObjectRef, Option<&CollectionMember>) -> Result<()>,
    ) -> Result<()> {
        if !is_collection(version)? {
            return Ok(());
        }
        if let Some(reference) = archive_source(version)? {
            visit(&reference, None)?;
        }
        self.visit_collection(
            version,
            None,
            &mut |entry| {
                if let CollectionEntry::File(CollectionFile(Some(member))) =
                    serde_json::from_value(entry.clone())?
                {
                    visit(&member.reference, Some(&member))?;
                }
                Ok(())
            },
            None,
        )
    }

    fn visit_collection(
        &self,
        version: &BundleVersion,
        target: Option<&Scope>,
        visit: &mut dyn FnMut(&mut Value) -> Result<()>,
        output: Option<&mut dyn Write>,
    ) -> Result<()> {
        let mut reader = HashedReader::new(
            self.content
                .open_file(&version.sha256, version.size_bytes)?,
        );
        stream::collection(&mut reader, &version.scope, target, visit, output)?;
        if reader.size != version.size_bytes || reader.digest() != version.sha256 {
            return Err(Error::Integrity(
                "collection manifest content changed".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn copied_collection_content(
        &self,
        version: &BundleVersion,
        scope: &Scope,
        references: &Spool,
    ) -> Result<Option<(String, u64)>> {
        if !is_collection(version)? {
            return Ok(None);
        }
        let mut output = self.content.staging_file()?;
        self.visit_collection(
            version,
            Some(scope),
            &mut |entry| {
                if let CollectionEntry::File(CollectionFile(Some(member))) =
                    serde_json::from_value(entry.clone())?
                {
                    entry["ref"] = serde_json::to_value(references.copied(&member.reference)?)?;
                    entry["scope"] = serde_json::to_value(scope)?;
                }
                Ok(())
            },
            Some(&mut output),
        )?;
        output.seek(SeekFrom::Start(0))?;
        let captured = self.content.capture(&mut output, &version.media_type)?;
        let result = (captured.sha256.clone(), captured.size_bytes);
        self.content.publish(captured)?;
        Ok(Some(result))
    }

    pub(crate) fn selected_bundle_versions(
        &self,
        versions: &mut Spool,
        origin: &str,
        reference: &ObjectRef,
        scope: &Scope,
    ) -> Result<BundleVersion> {
        if versions.exported_by != origin {
            return Err(Error::Integrity(
                "peer bundle repository differs from selection".into(),
            ));
        }
        let root = versions
            .get(reference)?
            .ok_or_else(|| Error::Integrity("bundle is missing selected version".into()))?;
        self.index_bundle_parents(versions)?;
        versions.mark(reference)?;
        self.expand_collection_closure(versions, scope, None)?;
        if !versions.all_selected()? {
            return Err(Error::Integrity(
                "peer bundle includes versions outside the selected closure".into(),
            ));
        }
        Ok(root)
    }

    pub fn import_bundle(&mut self, request: ImportRequest) -> Result<Value> {
        self.check_storage()?;
        request.scope.key()?;
        if request.command_id.trim().is_empty() || !valid_digest(&request.bundle_sha256) {
            return Err(Error::Invalid(
                "command_id and a lowercase SHA-256 pin are required".into(),
            ));
        }
        // Transport staging paths are not logical identity. A lost receipt can
        // be recovered after the uploaded file has already been removed.
        let command_hash = hash(
            serde_json::to_vec(&json!([
                "import_bundle",
                request.scope,
                request.bundle_sha256
            ]))?
            .as_slice(),
        );
        self.import_bundle_with_hash(request, &command_hash, None)
    }

    pub(crate) fn import_bundle_with_hash(
        &mut self,
        request: ImportRequest,
        command_hash: &str,
        selected: Option<(&str, &ObjectRef)>,
    ) -> Result<Value> {
        self.check_storage()?;
        if let Some(result) =
            reference_pages::replay(&self.connection, &request.command_id, command_hash)?
        {
            return Ok(result);
        }
        let mut manifest =
            self.capture_bundle(&request.source_path, &request.bundle_sha256, &request.scope)?;
        if let Some((origin, reference)) = selected {
            self.selected_bundle_versions(&mut manifest, origin, reference, &request.scope)?;
        } else {
            self.index_bundle_parents(&manifest)?;
            for ordinal in 0..manifest.len() {
                manifest.mark(&manifest.at(ordinal)?.reference)?;
            }
            self.expand_collection_closure(&mut manifest, &request.scope, None)?;
        }
        self.commit_bundle_versions(&manifest, &request, command_hash, None)
    }

    /// Register a verified batch and its logical command receipt together. Peer
    /// copies use new local refs but share the import transaction and indexing.
    pub(crate) fn commit_bundle_versions(
        &mut self,
        manifest: &Spool,
        request: &ImportRequest,
        command_hash: &str,
        result_ref: Option<&ObjectRef>,
    ) -> Result<Value> {
        // Spool one complete projection at a time before locking. The small
        // header is JSON; raw UTF-8 follows without a second escaped copy.
        let mut indexes = self.content.staging_file()?;
        for ordinal in 0..manifest.len() {
            let version = manifest.at(ordinal)?;
            let index =
                self.content
                    .index(&version.sha256, version.size_bytes,
                        if search_fields::supported(&version.kind, &version.media_type) {
                            "application/octet-stream"
                        } else { &version.media_type })?;
            serde_json::to_writer(&mut indexes, &json!({"length":index.text.len(),"status":index.status,"reason":index.reason}))?;
            indexes.write_all(b"\n")?;
            indexes.write_all(index.text.as_bytes())?;
        }
        indexes.seek(SeekFrom::Start(0))?;
        let mut indexes = std::io::BufReader::new(indexes);
        let reference_pages = if result_ref.is_none() {
            Some(reference_pages::prepare(
                &self.content,
                manifest,
                &request.scope,
                &request.command_id,
            )?)
        } else {
            None
        };
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.query_row(Q::WriterLock.sql(), [], |_| Ok(()))?;
        catalog::check_marker(&self.root, &self.storage, Some(&self.origin))?;
        if let Some(result) =
            reference_pages::replay(&transaction, &request.command_id, command_hash)?
        {
            return Ok(result);
        }
        let mut imported = 0;
        let mut library_collections_changed = false;
        for ordinal in 0..manifest.len() {
            let version = manifest.at(ordinal)?;
            let mut header = String::new();
            indexes.read_line(&mut header)?;
            let index: IndexProjection = serde_json::from_str(&header)?;
            let mut bytes = vec![0; index.length];
            indexes.read_exact(&mut bytes)?;
            let text = String::from_utf8(bytes).map_err(|_| Error::Integrity("invalid staged search UTF-8".into()))?;
            let reference = &version.reference;
            let owner = version.scope.key()?;
            let existing_object: Option<(String, String)> = transaction
                .query_row(
                    Q::ImportOwner.sql(),
                    params![reference.origin, reference.object_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((scope, kind)) = &existing_object {
                if serde_json::from_str::<Scope>(scope)? != version.scope || *kind != version.kind {
                    return Err(Error::Conflict(
                        "import cannot change object owner or kind".into(),
                    ));
                }
            }
            let existing_version: Option<String> = transaction
                .query_row(
                    Q::ImportVersion.sql(),
                    params![reference.origin, reference.version_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(object_id) = existing_version {
                if object_id != reference.object_id
                    || bundle_version(&transaction, reference, &version.scope)? != version
                {
                    return Err(Error::Conflict(
                        "version identity already holds different immutable data".into(),
                    ));
                }
                continue;
            }
            let revision_taken: bool = transaction.query_row(
                Q::RevisionExists.sql(),
                params![reference.origin, reference.object_id, version.revision],
                |r| r.get(0),
            )?;
            if revision_taken {
                return Err(Error::Conflict(
                    "object revision already has another version identity".into(),
                ));
            }
            transaction.execute(
                Q::InsertContent.sql(),
                params![version.sha256, version.size_bytes],
            )?;
            let size: u64 =
                transaction.query_row(Q::ContentSize.sql(), [&version.sha256], |r| r.get(0))?;
            if size != version.size_bytes {
                return Err(Error::Integrity("content catalog size conflict".into()));
            }
            if existing_object.is_none() {
                transaction.execute(
                    Q::InsertObject.sql(),
                    params![
                        reference.origin,
                        reference.object_id,
                        owner,
                        version.kind,
                        reference.version_id
                    ],
                )?;
            }
            let seq: i64 = transaction.query_row(
                Q::InsertVersion.sql(),
                params![
                    reference.origin,
                    reference.version_id,
                    reference.object_id,
                    version.revision,
                    version.sha256,
                    version.title,
                    version.media_type,
                    serde_json::to_string(&version.metadata)?,
                    serde_json::to_string(&version.sources)?,
                    version.created_at_ms,
                    index.status,
                    index.length as u64,
                    index.reason
                ],
                |r| r.get(0),
            )?;
            search::insert(&transaction, seq, &version.title, text, &version.kind, &version.metadata)?;
            collections::index_version(
                &transaction,
                &self.content,
                seq,
                &version.kind,
                &version.metadata,
                &version.scope,
                &version.sha256,
                version.size_bytes,
            )?;
            crate::search_fields::index_version(
                &transaction,
                &self.content,
                seq,
                &version.kind,
                &version.media_type,
                &version.metadata,
                &version.sha256,
                version.size_bytes,
            )?;
            for (ordinal, relation) in version.relations.iter().enumerate() {
                transaction.execute(
                    Q::InsertRelation.sql(),
                    params![
                        reference.origin,
                        reference.version_id,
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
            transaction.execute(
                Q::AdvanceImportedHead.sql(),
                params![reference.origin, reference.object_id],
            )?;
            imported += 1;
            library_collections_changed |= version.kind == library_collections::KIND;
        }
        if library_collections_changed { library_collections::rebuild(&transaction)?; }
        let result = match result_ref {
            Some(reference) => {
                let mut result = record(&transaction, reference, &request.scope)?;
                result["copied_count"] = json!(manifest.len());
                result
            }
            None => {
                let mut result = json!({"bundle_sha256":request.bundle_sha256,"imported_count":imported,
                    "existing_count":manifest.len()-imported});
                reference_pages.as_ref().unwrap().attach(&mut result);
                result
            }
        };
        let saved = reference_pages::stored(
            &transaction,
            result.clone(),
            &request.scope,
            reference_pages.as_ref(),
        )?;
        transaction.execute(
            Q::InsertCommand.sql(),
            params![
                request.command_id,
                command_hash,
                serde_json::to_string(&saved)?
            ],
        )?;
        transaction.commit()?;
        Ok(result)
    }
    pub(crate) fn capture_bundle(
        &self,
        source_path: &str,
        expected_digest: &str,
        scope: &Scope,
    ) -> Result<Spool> {
        let file = File::open(source_path)?;
        if !file.metadata()?.is_file() {
            return Err(Error::Invalid(
                "source_path must name a regular archive file".into(),
            ));
        }
        let mut archive = tar::Archive::new(HashedReader::new(file));
        let mut manifest = Spool::new(&self.content, String::new())?;
        {
            // Raw iteration rejects special records instead of extracting paths
            // or following tar links, sparse files, and extension headers.
            let mut entries = archive.entries()?.raw(true);
            let mut first = entries
                .next()
                .ok_or_else(|| Error::Invalid("missing manifest.json".into()))??;
            if !first.header().entry_type().is_file()
                || first.path_bytes().as_ref() != b"manifest.json"
            {
                return Err(Error::Invalid("first entry must be manifest.json".into()));
            }
            stream::bundle(&mut first, &mut manifest, scope)?;
            for entry in entries {
                let mut entry = entry?;
                let path = entry.path_bytes();
                let path = std::str::from_utf8(&path)
                    .map_err(|_| Error::Invalid("invalid blob path".into()))?;
                let sha256 = path
                    .strip_prefix("blobs/")
                    .filter(|s| valid_digest(s))
                    .ok_or_else(|| Error::Invalid("unexpected archive entry".into()))?
                    .to_owned();
                if !entry.header().entry_type().is_file() {
                    return Err(Error::Integrity(
                        "blob type or size does not match manifest".into(),
                    ));
                }
                let size = entry.size();
                manifest.accept_blob(&sha256, size)?;
                let captured = self
                    .content
                    .capture(&mut entry, "application/octet-stream")?;
                if captured.size_bytes != size || captured.sha256 != sha256 {
                    return Err(Error::Integrity(
                        "blob SHA-256 does not match manifest".into(),
                    ));
                }
                self.content.publish(captured)?;
            }
            manifest.complete_blobs()?;
        }
        let mut reader = archive.into_inner();
        let mut padding = [0u8; CAPTURE_BUFFER_BYTES];
        loop {
            let count = reader.read(&mut padding)?;
            if count == 0 {
                break;
            }
            if padding[..count].iter().any(|byte| *byte != 0) {
                return Err(Error::Invalid(
                    "unexpected data after tar end marker".into(),
                ));
            }
        }
        if reader.digest() != expected_digest {
            return Err(Error::Integrity(
                "archive SHA-256 does not match requested pin".into(),
            ));
        }
        Ok(manifest)
    }
}

#[derive(Deserialize)]
struct IndexProjection {
    length: usize,
    status: String,
    reason: Option<String>,
}

fn bundle_version(
    connection: &Connection,
    reference: &ObjectRef,
    scope: &Scope,
) -> Result<BundleVersion> {
    let mut object = record(connection, reference, scope)?;
    // Organization belongs to this catalog's object owner, not an immutable
    // content bundle or a recipient's scope.
    object.as_object_mut().unwrap().remove("library");
    object.as_object_mut().unwrap().remove("index_coverage");
    // Classification is a catalog projection of the retained source fields.
    object.as_object_mut().unwrap().remove("category");
    object.as_object_mut().unwrap().remove("material_identity");
    object
        .as_object_mut()
        .unwrap()
        .remove("neutral_overview_ref");
    object
        .as_object_mut()
        .unwrap()
        .remove("collection_location");
    object
        .as_object_mut()
        .unwrap()
        .remove("collection_location_count");
    let mut statement = connection.prepare(Q::RelationRows.sql())?;
    let relations = statement
        .query_map(params![reference.origin, reference.version_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .map(|row| {
            let (predicate, origin, object_id, version_id, conditions, sources) = row?;
            Ok(Relation {
                predicate,
                target: ObjectRef {
                    origin,
                    object_id,
                    version_id,
                },
                conditions: serde_json::from_str(&conditions)?,
                sources: serde_json::from_str(&sources)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    object["relations"] = serde_json::to_value(relations)?;
    Ok(serde_json::from_value(object)?)
}

fn is_collection(version: &BundleVersion) -> Result<bool> {
    if version.kind != "material"
        || version.media_type != "application/json"
        || !version.metadata.contains_key("collection")
    {
        return Ok(false);
    }
    if version.metadata["collection"]["schema_version"] != 1 {
        return Err(Error::Invalid("unsupported material collection".into()));
    }
    Ok(true)
}

fn check_dependency(
    reference: &ObjectRef,
    member: Option<&CollectionMember>,
    version: &BundleVersion,
) -> Result<()> {
    validate_ref(reference)?;
    if version.reference != *reference {
        return Err(Error::Integrity(
            "collection dependency differs from pinned reference".into(),
        ));
    }
    if let Some(member) = member {
        member.scope.key()?;
        if version.scope != member.scope
            || version.kind != "collection_member"
            || version.sha256 != member.sha256
            || version.size_bytes != member.size_bytes
            || version.media_type != member.media_type
        {
            return Err(Error::Integrity(
                "collection member differs from its pinned record".into(),
            ));
        }
    } else if !matches!(version.kind.as_str(), "material" | "collection_member") {
        return Err(Error::Integrity(
            "archive collection source differs from its pinned material or member".into(),
        ));
    }
    Ok(())
}

fn validate_ref(reference: &ObjectRef) -> Result<()> {
    if [
        &reference.origin,
        &reference.object_id,
        &reference.version_id,
    ]
    .iter()
    .any(|s| s.trim().is_empty())
    {
        return Err(Error::Invalid(
            "complete version-pinned refs are required".into(),
        ));
    }
    Ok(())
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn append<W: Write>(
    archive: &mut tar::Builder<W>,
    path: &str,
    size: u64,
    reader: impl Read,
) -> Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_size(size);
    header.set_mode(0o600);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_entry_type(tar::EntryType::Regular);
    archive.append_data(&mut header, path, reader)?;
    Ok(())
}

struct HashedReader<R> {
    reader: R,
    hasher: Sha256,
    size: u64,
}
impl<R: Read> HashedReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            hasher: Sha256::new(),
            size: 0,
        }
    }
    fn digest(&self) -> String {
        format!("{:x}", self.hasher.clone().finalize())
    }
}
impl<R: Read> Read for HashedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.hasher.update(&buffer[..count]);
        self.size += count as u64;
        Ok(count)
    }
}
fn digest_reader(reader: impl Read) -> Result<(String, u64)> {
    let mut reader = HashedReader::new(reader);
    std::io::copy(&mut reader, &mut std::io::sink())?;
    Ok((reader.digest(), reader.size))
}
