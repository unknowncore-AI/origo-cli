//! The existing command receipt owns reference-list pages. Their immutable
//! bytes use ContentStore and contents, so backend migration retains them too.
use super::*;
use std::io::{BufRead, BufReader};

const FIRST_PAGE: usize = 100;
const RECEIPT_FORMAT: &str = "aros.universe.exchange-receipt";

#[derive(Serialize, Deserialize)]
struct Blob {
    sha256: String,
    size_bytes: u64,
}
#[derive(Serialize, Deserialize)]
struct Cursor {
    command_id: String,
    scope: Scope,
    source: String,
    offset: u64,
    position: usize,
}

pub(super) struct Prepared {
    refs: Vec<ObjectRef>,
    count: usize,
    blob: Option<Blob>,
    next: Option<String>,
}
impl Prepared {
    pub fn attach(&self, result: &mut Value) {
        result["refs"] = json!(self.refs);
        if self.blob.is_some() {
            result["refs_count"] = json!(self.count);
            result["next_refs_cursor"] = json!(self.next);
        }
    }
}
fn cursor(
    command: &str,
    scope: &Scope,
    source: &str,
    offset: u64,
    position: usize,
) -> Result<String> {
    Ok(STANDARD.encode(serde_json::to_vec(&Cursor {
        command_id: command.into(),
        scope: scope.clone(),
        source: source.into(),
        offset,
        position,
    })?))
}
pub(super) fn prepare(
    content: &ContentStore,
    versions: &Spool,
    scope: &Scope,
    command: &str,
) -> Result<Prepared> {
    let mut first = Vec::with_capacity(FIRST_PAGE.min(versions.len()));
    let mut file = if versions.len() > FIRST_PAGE {
        Some(content.staging_file()?)
    } else {
        None
    };
    let mut offset = 0;
    for ordinal in 0..versions.len() {
        let reference = versions.at(ordinal)?.reference;
        if ordinal < FIRST_PAGE {
            first.push(reference.clone());
        }
        if let Some(file) = file.as_mut() {
            serde_json::to_writer(&mut *file, &reference)?;
            file.write_all(b"\n")?;
            if ordinal + 1 == FIRST_PAGE {
                offset = file.stream_position()?;
            }
        }
    }
    let blob = file
        .map(|mut file| -> Result<Blob> {
            file.seek(SeekFrom::Start(0))?;
            let captured = content.capture(&mut file, "application/octet-stream")?;
            let blob = Blob {
                sha256: captured.sha256.clone(),
                size_bytes: captured.size_bytes,
            };
            content.publish(captured)?;
            Ok(blob)
        })
        .transpose()?;
    let next = blob
        .as_ref()
        .map(|blob| cursor(command, scope, &blob.sha256, offset, FIRST_PAGE))
        .transpose()?;
    Ok(Prepared {
        refs: first,
        count: versions.len(),
        blob,
        next,
    })
}

pub(super) fn stored(
    connection: &Connection,
    receipt: Value,
    scope: &Scope,
    pages: Option<&Prepared>,
) -> Result<Value> {
    let blob = pages.and_then(|pages| pages.blob.as_ref());
    if let Some(blob) = blob {
        connection.execute(
            Q::InsertContent.sql(),
            params![blob.sha256, blob.size_bytes],
        )?;
        let size: u64 =
            connection.query_row(Q::ContentSize.sql(), [&blob.sha256], |row| row.get(0))?;
        if size != blob.size_bytes {
            return Err(Error::Integrity("receipt content size conflict".into()));
        }
    }
    Ok(
        json!({"format":RECEIPT_FORMAT,"format_version":1,"scope":scope,"receipt":receipt,"refs_blob":blob}),
    )
}
pub(crate) fn replay(
    connection: &Connection,
    command: &str,
    fingerprint: &str,
) -> Result<Option<Value>> {
    Ok(
        crate::replay(connection, command, fingerprint)?.map(|saved| {
            if saved["format"] == RECEIPT_FORMAT {
                saved["receipt"].clone()
            } else {
                saved
            }
        }),
    )
}

impl Store {
    pub fn bundle_refs(
        &self,
        scope: &Scope,
        command_id: &str,
        value: Option<&str>,
        limit: usize,
    ) -> Result<Value> {
        self.check_storage()?;
        scope.key()?;
        if command_id.trim().is_empty() || !(1..=200).contains(&limit) {
            return Err(Error::Invalid(
                "a command_id and page limit 1..200 are required".into(),
            ));
        }
        let saved: Option<String> = self
            .connection
            .query_row(Q::Replay.sql(), [command_id], |row| row.get(1))
            .optional()?;
        let saved: Value = serde_json::from_str(&saved.ok_or(Error::NotFound)?)?;
        let wrapped = saved["format"] == RECEIPT_FORMAT;
        if wrapped && serde_json::from_value::<Scope>(saved["scope"].clone())? != *scope {
            return Err(Error::NotFound);
        }
        let receipt = if wrapped { &saved["receipt"] } else { &saved };
        let blob: Option<Blob> = if wrapped {
            serde_json::from_value(saved["refs_blob"].clone())?
        } else {
            None
        };
        let refs = match receipt.get("refs").and_then(Value::as_array) {
            Some(refs) if receipt.get("bundle_sha256").is_some() => refs.clone(),
            None if receipt.get("copied_count").is_some() => vec![receipt["ref"].clone()],
            _ => return Err(Error::NotFound),
        };
        // Older successful commands retain their original complete receipt.
        // Check their references through the catalog owner before exposing it.
        if !wrapped {
            for reference in &refs {
                record(
                    &self.connection,
                    &serde_json::from_value::<ObjectRef>(reference.clone())?,
                    scope,
                )?;
            }
        }
        let total = if blob.is_some() {
            receipt["refs_count"]
                .as_u64()
                .ok_or_else(|| Error::Integrity("receipt omitted reference count".into()))?
                as usize
        } else {
            refs.len()
        };
        let source = blob
            .as_ref()
            .map(|blob| blob.sha256.clone())
            .unwrap_or_else(|| hash(&serde_json::to_vec(receipt).unwrap()));
        let position = match value {
            Some(value) => {
                let decoded = STANDARD
                    .decode(value)
                    .map_err(|_| Error::Invalid("invalid reference cursor".into()))?;
                let cursor: Cursor = serde_json::from_slice(&decoded)?;
                if cursor.command_id != command_id
                    || cursor.scope != *scope
                    || cursor.source != source
                    || cursor.position > total
                {
                    return Err(Error::Invalid(
                        "reference cursor belongs to another command or scope".into(),
                    ));
                }
                cursor
            }
            None => Cursor {
                command_id: command_id.into(),
                scope: scope.clone(),
                source: source.clone(),
                offset: 0,
                position: 0,
            },
        };
        let (page, offset) = if let Some(blob) = blob {
            if position.offset > blob.size_bytes {
                return Err(Error::Invalid("invalid reference cursor offset".into()));
            }
            let mut file = self.content.open_file(&blob.sha256, blob.size_bytes)?;
            if position.offset > 0 {
                file.seek(SeekFrom::Start(position.offset - 1))?;
                let mut previous = [0];
                file.read_exact(&mut previous)?;
                if previous != [b'\n'] {
                    return Err(Error::Invalid(
                        "reference cursor is not at a record boundary".into(),
                    ));
                }
            }
            file.seek(SeekFrom::Start(position.offset))?;
            let mut reader = BufReader::new(file);
            let mut page = Vec::with_capacity(limit);
            for _ in 0..limit.min(total - position.position) {
                let mut line = String::new();
                if reader.read_line(&mut line)? == 0 {
                    return Err(Error::Integrity(
                        "receipt reference bytes are incomplete".into(),
                    ));
                }
                page.push(serde_json::from_str::<ObjectRef>(&line)?);
            }
            (json!(page), reader.stream_position()?)
        } else {
            let end = (position.position + limit).min(total);
            (json!(&refs[position.position..end]), end as u64)
        };
        let end = position.position + page.as_array().unwrap().len();
        let next = if end < total {
            Some(cursor(command_id, scope, &source, offset, end)?)
        } else {
            None
        };
        Ok(json!({"refs":page,"refs_count":total,"next_refs_cursor":next}))
    }
}
