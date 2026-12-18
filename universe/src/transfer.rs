//! Explicit version transfer, including a collection's fixed file members. The
//! catalog command receipt is committed with the complete import/publication.
use crate::*;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransferMode {
    Import,
    Copy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferRequest {
    pub command_id: String,
    pub peer_id: String,
    pub repository_origin: String,
    pub source_scope: Scope,
    pub target_scope: Scope,
    #[serde(rename = "ref")]
    pub reference: ObjectRef,
    pub mode: TransferMode,
}

impl TransferRequest {
    fn fingerprint(&self) -> Result<String> {
        self.source_scope.key()?;
        self.target_scope.key()?;
        if [
            &self.command_id,
            &self.peer_id,
            &self.repository_origin,
            &self.reference.origin,
            &self.reference.object_id,
            &self.reference.version_id,
        ]
        .iter()
        .any(|v| v.trim().is_empty())
        {
            return Err(Error::Invalid(
                "transfer requires a command, peer and exact version reference".into(),
            ));
        }
        Ok(hash(&serde_json::to_vec(&json!([
            "universe_peer_transfer",
            self
        ]))?))
    }
}

impl Store {
    /// A committed receipt can be recovered even when the peer is now offline.
    pub fn transfer_receipt(&self, request: &TransferRequest) -> Result<Option<Value>> {
        self.check_storage()?;
        exchange::reference_pages::replay(
            &self.connection,
            &request.command_id,
            &request.fingerprint()?,
        )
    }

    /// The caller selects/authenticates the peer. This verifies the bundle and
    /// pinned version; peer endpoints or credentials never enter a catalog record.
    pub fn receive_version(
        &mut self,
        request: &TransferRequest,
        source_path: &str,
        bundle_sha256: &str,
    ) -> Result<Value> {
        let fingerprint = request.fingerprint()?;
        if let Some(receipt) = self.transfer_receipt(request)? {
            return Ok(receipt);
        }
        if request.mode == TransferMode::Import {
            return self.import_bundle_with_hash(
                ImportRequest {
                    command_id: request.command_id.clone(),
                    scope: request.target_scope.clone(),
                    source_path: source_path.into(),
                    bundle_sha256: bundle_sha256.into(),
                },
                &fingerprint,
                Some((&request.repository_origin, &request.reference)),
            );
        }
        let mut manifest =
            self.capture_bundle(source_path, bundle_sha256, &request.source_scope)?;
        let selected = self.selected_bundle_versions(
            &mut manifest,
            &request.repository_origin,
            &request.reference,
            &request.source_scope,
        )?;
        for ordinal in 0..manifest.len() {
            let source = manifest.at(ordinal)?;
            manifest.set_copy(
                &source.reference,
                &ObjectRef {
                    origin: self.origin.clone(),
                    object_id: Uuid::new_v4().to_string(),
                    version_id: Uuid::new_v4().to_string(),
                },
            )?;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let mut copies = exchange::Spool::new(&self.content, self.origin.clone())?;
        // Preserve the selected root as the first copied record even when a
        // peer's valid v1 archive listed its members before the root.
        for ordinal in 0..=manifest.len() {
            let mut source = if ordinal == 0 {
                selected.clone()
            } else {
                manifest.at(ordinal - 1)?
            };
            if ordinal > 0 && source.reference == selected.reference {
                continue;
            }
            let collection_content =
                self.copied_collection_content(&source, &request.target_scope, &manifest)?;
            if let Some(archive) = exchange::archive_source(&source)? {
                let mapped = manifest.copied(&archive)?;
                source
                    .metadata
                    .insert("archive_ref".into(), serde_json::to_value(&mapped)?);
            }
            // References within the copied closure move together. External
            // citations and the original-version provenance remain unchanged.
            for relation in &mut source.relations {
                if let Some(mapped) = manifest.copy_mapping(&relation.target)? {
                    relation.target = mapped;
                }
            }
            source
                .sources
                .push(json!({"kind":"universe_copy", "ref":source.reference,
                "scope":source.scope,"revision":source.revision,"sha256":source.sha256,
                "created_at_ms":source.created_at_ms,"repository_origin":request.repository_origin,
                "peer_id":request.peer_id}));
            let derived = Relation {
                predicate: "derived_from".into(),
                target: source.reference.clone(),
                conditions: BTreeMap::new(),
                sources: Vec::new(),
            };
            if !source.relations.contains(&derived) {
                source.relations.push(derived);
            }
            source.reference = manifest.copied(&source.reference)?;
            source.scope = request.target_scope.clone();
            source.revision = 1;
            source.created_at_ms = now;
            if let Some((digest, size)) = collection_content {
                source.sha256 = digest;
                source.size_bytes = size;
            }
            copies.push(&source, &request.target_scope)?;
        }
        let copied_root = copies.at(0)?.reference;
        // capture_bundle retained all verified blobs. Collection manifests are
        // remapped together; register the closure and retry receipt atomically.
        self.commit_bundle_versions(
            &copies,
            &ImportRequest {
                command_id: request.command_id.clone(),
                scope: request.target_scope.clone(),
                source_path: source_path.into(),
                bundle_sha256: bundle_sha256.into(),
            },
            &fingerprint,
            Some(&copied_root),
        )
    }
}
