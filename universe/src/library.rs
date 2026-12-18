//! Mutable library organization belongs to an object, independently of its
//! immutable content versions. Reads never grant access to another scope.
use crate::*;
use aros_storage::Sql;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryUpdateRequest {
    pub scope: Scope,
    #[serde(rename = "ref")]
    pub reference: ObjectRef,
    pub command_id: String,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub state: Option<KnowledgeLibraryState>,
    #[serde(default)]
    pub favorite: Option<bool>,
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_labels: Option<Vec<String>>,
}

pub(crate) fn install(connection: &Connection) -> Result<()> {
    const DDL: &str = "CREATE TABLE IF NOT EXISTS object_library(
        origin TEXT NOT NULL, object_id TEXT NOT NULL,
        revision BIGINT NOT NULL CHECK(revision>=0),
        state TEXT NOT NULL CHECK(state IN ('active','archived','trashed')),
        favorite BIGINT NOT NULL CHECK(favorite IN (0,1)),
        labels TEXT NOT NULL, updated_at_ms BIGINT NOT NULL CHECK(updated_at_ms>=0),
        PRIMARY KEY(origin,object_id),
        FOREIGN KEY(origin,object_id) REFERENCES objects(origin,object_id));";
    connection.execute_batch(Sql::new("Universe object library", DDL, DDL))?;
    Ok(())
}

fn labels(values: &[String]) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for value in values {
        let value = value.trim();
        if value.is_empty() {
            return Err(Error::Invalid("library labels must not be empty".into()));
        }
        if !result.iter().any(|item| item == value) {
            result.push(value.to_owned());
        }
    }
    Ok(result)
}

/// Bind a validated filter as one JSON parameter in every candidate query.
pub(crate) fn filter_json(filter: Option<&KnowledgeLibraryFilter>) -> Result<String> {
    let mut filter = filter.cloned().unwrap_or_default();
    if filter
        .state
        .as_deref()
        .is_some_and(|state| !matches!(state, "active" | "archived" | "trashed" | "all"))
    {
        return Err(Error::Invalid(
            "library state must be active, archived, trashed or all".into(),
        ));
    }
    if let Some(values) = &filter.labels {
        filter.labels = Some(labels(values)?);
    }
    let mut value = serde_json::to_value(&filter)?;
    if value.get("include_descendants") != Some(&Value::Bool(true)) {
        value.as_object_mut().unwrap().remove("include_descendants");
    }
    if let Some(reference) = value.get("collection_ref") {
        let reference: ObjectRef = serde_json::from_value(reference.clone())?;
        if reference.origin.trim().is_empty() || reference.object_id.trim().is_empty() || reference.version_id.trim().is_empty() {
            return Err(Error::Invalid("collection_filter requires a complete collection reference".into()));
        }
    }
    Ok(serde_json::to_string(&value)?)
}

/// A parsed match represents the original material. A collection member is a
/// material in its own right; membership does not transfer library ownership.
fn identity(pg: bool, owner: &str, version: &str, field: &str) -> String {
    let metadata =
        crate::category::json(&format!("{version}.metadata"), &["material_ref", field], pg);
    let source = crate::category::json(&format!("{version}.sources"), &["0", "ref", field], pg);
    format!(
        "CASE WHEN {owner}.kind='representation_part' THEN COALESCE({metadata},{version}.{field})
        WHEN {owner}.kind='representation' THEN COALESCE({metadata},{source},{version}.{field})
        ELSE {version}.{field} END"
    )
}

/// Apply state/favorite/all-of labels before LIMIT and rank grouping. Resolve
/// source identity under the existing read scope, never through metadata alone.
pub(crate) fn selection(
    pg: bool,
    owner: &str,
    version: &str,
    scope: usize,
    filter: usize,
) -> String {
    let argument = format!(
        "{}{filter}{}",
        if pg { "$" } else { "?" },
        if pg { "::text" } else { "" }
    );
    let state = crate::category::json(&argument, &["state"], pg);
    let favorite = crate::category::json(&argument, &["favorite"], pg);
    let favorite_match = if pg {
        format!("({favorite})::boolean=(COALESCE(library_state.favorite,0)=1)")
    } else {
        format!("{favorite}=COALESCE(library_state.favorite,0)")
    };
    let label_match = if pg {
        format!("NOT EXISTS(SELECT 1 FROM jsonb_array_elements_text(COALESCE(({argument})::jsonb->'labels','[]'::jsonb)) requested_label(label)
            WHERE NOT (COALESCE(library_state.labels,'[]')::jsonb ? requested_label.label))")
    } else {
        format!("NOT EXISTS(SELECT 1 FROM json_each(json_extract({argument},'$.labels')) requested_label
            WHERE NOT EXISTS(SELECT 1 FROM json_each(COALESCE(library_state.labels,'[]')) saved_label WHERE saved_label.value=requested_label.value))")
    };
    let collection_match = library_collections::selection(pg,&argument,scope);
    format!("EXISTS(SELECT 1 FROM objects library_owner
        LEFT JOIN object_library library_state ON library_state.origin=library_owner.origin AND library_state.object_id=library_owner.object_id
        WHERE library_owner.origin=({}) AND library_owner.object_id=({}) AND {}
          AND (CASE WHEN {state} IS NULL THEN COALESCE(library_state.state,'active')!='trashed'
                    WHEN {state}='all' THEN 1=1 ELSE COALESCE(library_state.state,'active')={state} END)
          AND ({favorite} IS NULL OR {favorite_match}) AND {label_match} AND {collection_match})",
        identity(pg, owner, version, "origin"), identity(pg, owner, version, "object_id"),
        crate::category::visible(pg, "library_owner", scope))
}

pub(crate) fn join(owner: &str) -> String {
    format!("LEFT JOIN object_library ol ON ol.origin={owner}.origin AND ol.object_id={owner}.object_id")
}

pub(crate) fn projection(pg: bool) -> &'static str {
    if pg {
        "jsonb_build_object('revision',COALESCE(ol.revision,0),'state',COALESCE(ol.state,'active'),'favorite',COALESCE(ol.favorite,0)=1,'labels',COALESCE(ol.labels,'[]')::jsonb,'updated_at_ms',COALESCE(ol.updated_at_ms,0))::text AS library"
    } else {
        "json_object('revision',COALESCE(ol.revision,0),'state',COALESCE(ol.state,'active'),'favorite',json(CASE WHEN ol.favorite=1 THEN 'true' ELSE 'false' END),'labels',json(COALESCE(ol.labels,'[]')),'updated_at_ms',COALESCE(ol.updated_at_ms,0)) AS library"
    }
}

/// Incoming backlinks suppress a trashed subject. Exact content/relations remain
/// retained, so historical outgoing reads need no library-state restriction.
pub(crate) const NOT_TRASHED_SUBJECT: &str = "NOT EXISTS(SELECT 1 FROM object_library incoming_library WHERE incoming_library.origin=o.origin AND incoming_library.object_id=o.object_id AND incoming_library.state='trashed')";

const UPSERT: Sql<'static> = Sql::new("Update object library",
    "INSERT INTO object_library(origin,object_id,revision,state,favorite,labels,updated_at_ms) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(origin,object_id) DO UPDATE SET revision=excluded.revision,state=excluded.state,favorite=excluded.favorite,labels=excluded.labels,updated_at_ms=excluded.updated_at_ms",
    "INSERT INTO object_library(origin,object_id,revision,state,favorite,labels,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(origin,object_id) DO UPDATE SET revision=excluded.revision,state=excluded.state,favorite=excluded.favorite,labels=excluded.labels,updated_at_ms=excluded.updated_at_ms");

pub(crate) fn current(connection: &Connection, reference: &ObjectRef, scope: ReadScope<'_>) -> Result<Value> {
    // The input must itself be readable. Resolve the same visible library owner
    // as search selection; metadata does not confer access to that source.
    record(connection, reference, scope)?;
    let query = |pg| {
        let p = if pg { "$" } else { "?" };
        format!(
            "SELECT library_owner.origin,library_owner.object_id,library_owner.current_version
            FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id
            JOIN objects library_owner ON library_owner.origin=({}) AND library_owner.object_id=({})
            WHERE v.origin={p}1 AND v.object_id={p}2 AND v.version_id={p}3 AND {}",
            identity(pg, "o", "v", "origin"),
            identity(pg, "o", "v", "object_id"),
            crate::category::visible(pg, "library_owner", 4)
        )
    };
    let resolved = connection
        .query_row(
            Sql::new("Resolve library owner", &query(false), &query(true)),
            params![
                reference.origin,
                reference.object_id,
                reference.version_id,
                scope.key()?
            ],
            |row| {
                Ok(ObjectRef {
                    origin: row.get(0)?,
                    object_id: row.get(1)?,
                    version_id: row.get(2)?,
                })
            },
        )
        .optional()?
        .ok_or(Error::NotFound)?;
    record(connection, &resolved, scope)
}

impl Store {
    pub fn library_read<'a>(
        &self,
        reference: &ObjectRef,
        scope: impl Into<ReadScope<'a>>,
    ) -> Result<Value> {
        self.check_storage()?;
        current(&self.connection, reference, scope.into())
    }

    pub fn library_update(&mut self, request: LibraryUpdateRequest) -> Result<Value> {
        self.check_storage()?;
        request.scope.key()?;
        if request.command_id.trim().is_empty() {
            return Err(Error::Invalid(
                "library command_id must not be empty".into(),
            ));
        }
        if request.state.is_none()
            && request.favorite.is_none()
            && request.labels.is_none()
            && request.add_labels.is_none()
            && request.remove_labels.is_none()
        {
            return Err(Error::Invalid(
                "library update must include state, favorite, labels, add_labels or remove_labels".into(),
            ));
        }
        let next_labels = request.labels.as_deref().map(labels).transpose()?;
        let add_labels = request.add_labels.as_deref().map(labels).transpose()?;
        let remove_labels = request.remove_labels.as_deref().map(labels).transpose()?;
        // Include the operation in the shared command namespace. Idempotency
        // records preserve the original result, even after later updates.
        let encoded = hash(&serde_json::to_vec(
            &json!({"op":"library_update","request":request}),
        )?);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.query_row(Q::WriterLock.sql(), [], |_| Ok(()))?;
        catalog::check_marker(&self.root, &self.storage, Some(&self.origin))?;
        let scope = request.scope.read_scope(false);
        let object = current(&transaction, &request.reference, scope)?;
        // A visible parsed object can belong to another scope. Mutation still
        // belongs exclusively to the resolved original's actual owning scope.
        if serde_json::from_value::<Scope>(object["scope"].clone())? != request.scope {
            return Err(Error::NotFound);
        }
        if let Some(result) = replay(&transaction, &request.command_id, &encoded)? {
            return Ok(result);
        }
        let mut library: KnowledgeLibrary = serde_json::from_value(object["library"].clone())?;
        if request
            .expected_revision
            .is_some_and(|expected| expected != library.revision)
        {
            return Err(Error::Conflict("library revision has changed".into()));
        }
        library.revision += 1;
        if let Some(state) = request.state {
            library.state = state;
        }
        if let Some(favorite) = request.favorite {
            library.favorite = favorite;
        }
        if let Some(labels) = next_labels {
            library.labels = labels;
        }
        // Merge intents with the current labels under the existing writer lock.
        // A replacement, when supplied, is the base; additions win an overlap.
        if let Some(labels) = remove_labels {
            library.labels.retain(|label| !labels.contains(label));
        }
        if let Some(labels) = add_labels {
            for label in labels {
                if !library.labels.contains(&label) {
                    library.labels.push(label);
                }
            }
        }
        library.updated_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        transaction.execute(
            UPSERT,
            params![
                object["ref"]["origin"].as_str().unwrap(),
                object["ref"]["object_id"].as_str().unwrap(),
                library.revision,
                library.state.as_str(),
                i64::from(library.favorite),
                serde_json::to_string(&library.labels)?,
                library.updated_at_ms
            ],
        )?;
        let mut response = object;
        response["library"] = serde_json::to_value(library)?;
        transaction.execute(
            Q::InsertCommand.sql(),
            params![
                request.command_id,
                encoded,
                serde_json::to_string(&response)?
            ],
        )?;
        transaction.commit()?;
        Ok(response)
    }
}
