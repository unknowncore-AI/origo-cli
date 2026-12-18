//! Rebuildable scientific text from Knowledge-owned JSON records.
//! Exact object bytes remain authoritative; pointers address their decoded strings.
use crate::*;
use aros_storage::Sql;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::{fmt, io::{BufReader, Read}};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Location {
    #[serde(rename = "ref")]
    pub reference: ObjectRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<String>,
    pub offset: usize,
}

struct Field {
    seq: i64,
    ordinal: usize,
    pointer: String,
    total: usize,
}

const CHUNK_BYTES: usize = 65_536;

pub(crate) fn install(connection: &Connection) -> Result<()> {
    const FIELDS: &str = "CREATE TABLE IF NOT EXISTS search_fields(
        seq BIGINT NOT NULL REFERENCES versions(seq),ordinal BIGINT NOT NULL,
        pointer TEXT NOT NULL,total_bytes BIGINT NOT NULL,indexed_bytes BIGINT NOT NULL,
        PRIMARY KEY(seq,ordinal));
        CREATE INDEX IF NOT EXISTS search_fields_pointer ON search_fields(seq,pointer);";
    connection.execute_batch(Sql::new("Scientific search fields", FIELDS, FIELDS))?;
    connection.execute_batch(Sql::new("Scientific field chunks",
        "CREATE TABLE IF NOT EXISTS search_field_chunks(
            seq BIGINT NOT NULL,ordinal BIGINT NOT NULL,part BIGINT NOT NULL,
            chars_before BIGINT NOT NULL,data BLOB NOT NULL,PRIMARY KEY(seq,ordinal,part),
            FOREIGN KEY(seq,ordinal) REFERENCES search_fields(seq,ordinal));",
        "CREATE TABLE IF NOT EXISTS search_field_chunks(
            seq BIGINT NOT NULL,ordinal BIGINT NOT NULL,part BIGINT NOT NULL,
            chars_before BIGINT NOT NULL,data BYTEA NOT NULL,PRIMARY KEY(seq,ordinal,part),
            FOREIGN KEY(seq,ordinal) REFERENCES search_fields(seq,ordinal));"))?;
    Ok(())
}

pub(crate) fn supported(kind: &str, media_type: &str) -> bool {
    let mime = media_type.split(';').next().unwrap_or("").trim();
    matches!(kind, "material_overview" | "knowledge_synthesis") && (mime == "application/json" || mime.ends_with("+json"))
}

// Only documented owner fields are selected. Text inside them is never filtered
// for hashes, JSON, code or technical vocabulary: it is the author's account.
fn paths(kind: &str) -> &'static [&'static [&'static str]] {
    if kind == "material_overview" {
        &[
            &["overview"], &["request_view"],
            &["material_identity", "title"], &["material_identity", "material_type"],
            &["material_identity", "tags", "*"],
            &["sections", "*", "overview"], &["sections", "*", "request_view"],
        ]
    } else {
        &[
            &["question"], &["summary"],
            &["connections", "*", "explanation"], &["connections", "*", "basis"],
            &["disagreements", "*", "explanation"], &["disagreements", "*", "basis"],
            &["open_questions", "*", "explanation"], &["open_questions", "*", "basis"],
            &["revisions", "*", "explanation"], &["revisions", "*", "basis"],
        ]
    }
}

struct Projection<'a> {
    connection: &'a Connection,
    seq: i64,
    ordinal: usize,
    body: String,
    failure: Option<Error>,
}

impl Projection<'_> {
    fn push(&mut self, path: &[String], text: &str) -> Result<()> {
        if text.is_empty() { return Ok(()); }
        let pointer = format!("/{}", path.join("/"));
        self.connection.execute(Sql::new("Save scientific field",
            "INSERT INTO search_fields(seq,ordinal,pointer,total_bytes,indexed_bytes) VALUES(?1,?2,?3,?4,?5)",
            "INSERT INTO search_fields(seq,ordinal,pointer,total_bytes,indexed_bytes) VALUES($1,$2,$3,$4,$5)"),
            params![self.seq,self.ordinal,pointer,text.len(),text.len()])?;
        let mut chars_before = 0usize;
        for (part, bytes) in text.as_bytes().chunks(CHUNK_BYTES).enumerate() {
            self.connection.execute(Sql::new("Save scientific field chunk",
                "INSERT INTO search_field_chunks(seq,ordinal,part,chars_before,data) VALUES(?1,?2,?3,?4,?5)",
                "INSERT INTO search_field_chunks(seq,ordinal,part,chars_before,data) VALUES($1,$2,$3,$4,$5)"),
                params![self.seq,self.ordinal,part,chars_before,bytes])?;
            chars_before += leading_bytes(bytes);
        }
        self.ordinal += 1;
        if !self.body.is_empty() { self.body.push('\n'); }
        search::project_into(&mut self.body, text);
        Ok(())
    }
}

struct Select<'a, 'db> {
    patterns: &'static [&'static [&'static str]],
    path: Vec<String>,
    output: &'a mut Projection<'db>,
}

impl Select<'_, '_> {
    fn matches(&self, complete: bool) -> bool {
        self.patterns.iter().any(|pattern| (!complete || pattern.len() == self.path.len())
            && pattern.len() >= self.path.len()
            && pattern.iter().zip(&self.path).all(|(a, b)| *a == "*" || *a == b))
    }
}

impl<'de> DeserializeSeed<'de> for Select<'_, '_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> std::result::Result<(), D::Error> {
        if !self.matches(false) {
            IgnoredAny::deserialize(deserializer)?;
            Ok(())
        } else {
            deserializer.deserialize_any(self)
        }
    }
}

impl<'de> Visitor<'de> for Select<'_, '_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("Knowledge scientific fields") }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<(), M::Error> {
        while let Some(key) = map.next_key::<String>()? {
            let mut path = self.path.clone();
            path.push(key);
            map.next_value_seed(Select { patterns: self.patterns, path, output: &mut *self.output })?;
        }
        Ok(())
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> std::result::Result<(), S::Error> {
        let mut index = 0;
        loop {
            let mut path = self.path.clone();
            path.push(index.to_string());
            if seq.next_element_seed(Select { patterns: self.patterns, path, output: &mut *self.output })?.is_none() { break; }
            index += 1;
        }
        Ok(())
    }
    fn visit_str<E: serde::de::Error>(self, text: &str) -> std::result::Result<(), E> {
        if self.matches(true) {
            if let Err(error) = self.output.push(&self.path, text) {
                let message = error.to_string();
                self.output.failure = Some(error);
                return Err(E::custom(message));
            }
        }
        Ok(())
    }
    fn visit_string<E: serde::de::Error>(self, text: String) -> std::result::Result<(), E> { self.visit_str(&text) }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> std::result::Result<(), E> { Ok(()) }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> std::result::Result<(), E> { Ok(()) }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> std::result::Result<(), E> { Ok(()) }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> std::result::Result<(), E> { Ok(()) }
    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<(), E> { Ok(()) }
}

pub(crate) fn index_version(connection: &Connection, content: &ContentStore, seq: i64,
    kind: &str, media_type: &str, metadata: &BTreeMap<String, Value>, digest: &str, size: u64) -> Result<()> {
    if !supported(kind, media_type) { return Ok(()); }
    clear_version(connection, seq)?;
    let identity = search::projection(&material_identity::indexed_body("", kind, metadata)).into_owned();
    let mut projection = Projection { connection, seq, ordinal: 0, body: identity.clone(), failure: None };
    let mut reader = serde_json::Deserializer::from_reader(BufReader::new(content.open_file(digest, size)?));
    let result = Select { patterns: paths(kind), path: Vec::new(), output: &mut projection }.deserialize(&mut reader)
        .and_then(|()| reader.end());
    // A malformed historical record remains readable. It cannot reintroduce raw
    // owner JSON into the index or prevent the rest of the catalog upgrading.
    if let Some(error) = projection.failure { return Err(error); }
    if let Err(error) = &result {
        if error.is_io() { return Err(Error::Io(std::io::Error::new(std::io::ErrorKind::Other, error.to_string()))); }
    }
    let reason = if result.is_err() {
        clear_version(connection, seq)?;
        projection.body = identity;
        "invalid_structured_record"
    } else { "structured_fields_only" };
    search::update_body(connection, seq, projection.body)?;
    connection.execute(Sql::new("Scientific field search coverage",
        "UPDATE versions SET body_index_status='not_indexed',body_indexed_bytes=0,body_index_reason=?2 WHERE seq=?1",
        "UPDATE versions SET body_index_status='not_indexed',body_indexed_bytes=0,body_index_reason=$2 WHERE seq=$1"), params![seq, reason])?;
    Ok(())
}

fn clear_version(connection: &Connection, seq: i64) -> Result<()> {
    connection.execute(Sql::new("Clear scientific chunks", "DELETE FROM search_field_chunks WHERE seq=?1", "DELETE FROM search_field_chunks WHERE seq=$1"), [seq])?;
    connection.execute(Sql::new("Clear scientific fields", "DELETE FROM search_fields WHERE seq=?1", "DELETE FROM search_fields WHERE seq=$1"), [seq])?;
    Ok(())
}

pub(crate) fn rebuild(connection: &Connection, content: &ContentStore) -> Result<()> {
    const DROP: &str = "DROP TABLE IF EXISTS search_field_chunks; DROP TABLE IF EXISTS search_fields;";
    connection.execute_batch(Sql::new("Rebuild scientific fields", DROP, DROP))?;
    install(connection)?;
    let mut after = 0i64;
    loop {
        let rows = connection.query(Sql::new("Structured source versions",
            "SELECT v.seq,o.kind,v.metadata,v.sha256,c.size_bytes,v.media_type FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 WHERE v.seq>?1 AND o.kind IN ('material_overview','knowledge_synthesis') ORDER BY v.seq LIMIT 32",
            "SELECT v.seq,o.kind,v.metadata,v.sha256,c.size_bytes,v.media_type FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 WHERE v.seq>$1 AND o.kind IN ('material_overview','knowledge_synthesis') ORDER BY v.seq LIMIT 32"), [after])?;
        if rows.is_empty() { break; }
        for row in rows {
            after = row.get(0)?;
            index_version(connection, content, after, &row.get::<_, String>(1)?,
                &row.get::<_, String>(5)?, &serde_json::from_str(&row.get::<_, String>(2)?)?, &row.get::<_, String>(3)?, row.get(4)?)?;
        }
    }
    Ok(())
}

// Keep byte locations through case/diacritic normalization, rather than treating
// offsets in tokenized CJK text as positions in the original scientific string.
fn folded(text: &str) -> (String, Vec<usize>) {
    let mut result = String::new();
    let mut positions = Vec::new();
    for (at, ch) in text.char_indices() {
        // ASCII is unchanged by NFKD and has one-byte source/output positions.
        // Avoid allocating and decomposing a String for every ordinary letter.
        if ch.is_ascii() {
            let normalized = if ch.is_whitespace() { ' ' } else { ch.to_ascii_lowercase() };
            if normalized != ' ' || !result.ends_with(' ') {
                result.push(normalized);
                positions.push(at);
            }
            continue;
        }
        for normalized in ch.nfkd().filter(|c| !is_combining_mark(*c)).flat_map(char::to_lowercase) {
            let normalized = if normalized.is_whitespace() { ' ' } else { normalized };
            if normalized == ' ' && result.ends_with(' ') { continue; }
            result.push(normalized);
            positions.extend(std::iter::repeat_n(at, normalized.len_utf8()));
        }
    }
    (result, positions)
}

// Each chunk stores the count of Unicode scalar starts preceding it. Chunks
// are byte-aligned, so a scalar split across chunks is counted exactly once.
fn leading_bytes(bytes: &[u8]) -> usize {
    bytes.iter().filter(|byte| (**byte & 0xc0) != 0x80).count()
}

impl Field {
    fn from_row(row: &aros_storage::Row, start: usize) -> aros_storage::Result<Self> {
        Ok(Self { seq: row.get(start)?, ordinal: row.get(start + 1)?,
            pointer: row.get(start + 2)?, total: row.get(start + 3)? })
    }

    fn window(&self, connection: &Connection, offset: usize, limit: usize) -> Result<(Vec<u8>, usize, bool)> {
        if offset > self.total {
            return Err(Error::Invalid("search field offset exceeds field size".into()));
        }
        let end = offset + (self.total - offset).min(limit);
        // At EOF use the final chunk to recover the exact character position.
        let first = offset.min(self.total.saturating_sub(1)) / CHUNK_BYTES;
        let last = end.saturating_sub(1).max(first * CHUNK_BYTES) / CHUNK_BYTES;
        let rows = connection.query(Sql::new("Scientific field byte window",
            "SELECT part,chars_before,data FROM search_field_chunks WHERE seq=?1 AND ordinal=?2 AND part>=?3 AND part<=?4 ORDER BY part",
            "SELECT part,chars_before,data FROM search_field_chunks WHERE seq=$1 AND ordinal=$2 AND part>=$3 AND part<=$4 ORDER BY part"),
            params![self.seq,self.ordinal,first,last])?;
        if rows.len() != last - first + 1 {
            return Err(Error::Integrity("scientific field window is incomplete".into()));
        }
        let mut bytes = Vec::with_capacity(end - offset);
        let mut chars = 0;
        let mut boundary = true;
        for (index, row) in rows.iter().enumerate() {
            let part: usize = row.get(0)?;
            let data: Vec<u8> = row.get(2)?;
            let begin = part * CHUNK_BYTES;
            if part != first + index || data.len() != CHUNK_BYTES.min(self.total - begin) {
                return Err(Error::Integrity("scientific field chunk size differs from its directory".into()));
            }
            let start = offset.saturating_sub(begin);
            let stop = (end - begin).min(data.len());
            if index == 0 {
                chars = row.get::<_, usize>(1)? + leading_bytes(&data[..start]);
                boundary = start == data.len() || data[start] & 0xc0 != 0x80;
            }
            bytes.extend_from_slice(&data[start..stop]);
        }
        Ok((bytes, chars, boundary))
    }

}

fn locate(total: usize, terms: &[search::ExcerptTerm], mut window: impl FnMut(usize, usize) -> Result<Vec<u8>>) -> Result<Option<(usize, usize)>> {
        // Read only a window plus query-sized overlap. Even a multi-megabyte
        // source never becomes a result-page-sized String/offset map.
        let overlap = terms.iter().map(|term| term.text.len()).max().unwrap_or(0).saturating_mul(4) + 600;
        let mut offset = 0;
        let mut chars = 0;
        while offset < total {
            let bytes = window(offset, CHUNK_BYTES + overlap)?;
            let prefix = match std::str::from_utf8(&bytes) {
                Ok(text) => text,
                Err(error) if error.error_len().is_none() => std::str::from_utf8(&bytes[..error.valid_up_to()])
                    .map_err(|_| Error::Integrity("invalid scientific field UTF-8".into()))?,
                Err(_) => return Err(Error::Integrity("invalid scientific field UTF-8".into())),
            };
            let (text, positions) = folded(prefix);
            let word = |c: char| c.is_alphanumeric() || c == '_';
            let anchor = terms.iter().flat_map(|term| text.match_indices(&term.text).filter_map(|(at,_)| {
                if (term.word_start && text[..at].chars().last().is_some_and(word))
                    || (term.word_end && text[at+term.text.len()..].chars().next().is_some_and(word)) { None }
                else { Some(at) }
            })).min();
            if let Some(at) = anchor {
                let anchor = positions[at];
                let context = prefix[..anchor].char_indices().rev().nth(149).map(|(at, _)| at).unwrap_or(0);
                return Ok(Some((offset + context, chars + prefix[..context].chars().count())));
            }
            if offset + prefix.len() == total { break; }
            let mut advance = prefix.len().saturating_sub(overlap).max(1);
            while !prefix.is_char_boundary(advance) { advance += 1; }
            chars += prefix[..advance].chars().count();
            offset += advance;
        }
        Ok(None)
}

fn excerpt(connection: &Connection, field: &Field, location: Location, limit: usize) -> Result<Value> {
    let (bytes, start, boundary) = field.window(connection, location.offset, limit * 4)?;
    if !boundary {
        return Err(Error::Invalid("excerpt offset is not a UTF-8 boundary".into()));
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        // Only the right-hand window boundary may split a scalar.
        Err(error) if error.error_len().is_none() => std::str::from_utf8(&bytes[..error.valid_up_to()])
            .map_err(|_| Error::Integrity("invalid scientific field UTF-8".into()))?,
        Err(_) => return Err(Error::Integrity("invalid scientific field UTF-8".into())),
    };
    Ok(json!({"excerpt":text.chars().take(limit).collect::<String>(),"excerpt_start":start,"excerpt_location":location}))
}

pub(crate) fn annotate(connection: &Connection, content: &ContentStore, items: &mut [Value], matched: &[i64], query: &str) -> Result<()> {
    // Search has already selected exact versions at its catalog cut. Locate
    // their hit in bounded field windows, retaining original UTF-8 byte offsets.
    let rows = connection.query(Sql::new("Matched scientific fields",
        "SELECT DISTINCT v.seq,v.origin,v.object_id,v.version_id,f.ordinal,f.pointer,f.total_bytes,f.indexed_bytes FROM json_each(?1) requested JOIN versions v ON v.seq=requested.value JOIN search_fields f ON f.seq=v.seq AND f.indexed_bytes>0 ORDER BY v.seq,f.ordinal",
        "SELECT DISTINCT v.seq,v.origin,v.object_id,v.version_id,f.ordinal,f.pointer,f.total_bytes,f.indexed_bytes FROM jsonb_array_elements_text(($1::text)::jsonb) requested(value) JOIN versions v ON v.seq=requested.value::bigint JOIN search_fields f ON f.seq=v.seq AND f.indexed_bytes>0 ORDER BY v.seq,f.ordinal"),
        [serde_json::to_string(matched)?])?;
    let mut terms = search::excerpt_terms(query);
    for term in &mut terms { term.text = folded(&term.text).0; }
    terms.retain(|term| !term.text.is_empty());
    let mut selected: BTreeMap<i64, (Field, Location, bool)> = BTreeMap::new();
    for row in rows {
        let seq = row.get(0)?;
        if selected.get(&seq).is_some_and(|(_, _, found)| *found) { continue; }
        let reference = ObjectRef { origin: row.get(1)?, object_id: row.get(2)?, version_id: row.get(3)? };
        let field = Field { seq, ordinal: row.get(4)?, pointer: row.get(5)?, total: row.get(6)? };
        let anchor = locate(field.total, &terms, |offset, limit| field.window(connection, offset, limit).map(|(bytes,_,_)| bytes))?;
        if anchor.is_some() || !selected.contains_key(&seq) {
            let offset = anchor.map(|(offset,_)| offset).unwrap_or(0);
            let location = Location { reference, pointer: Some(field.pointer.clone()), offset };
            selected.insert(seq, (field, location, anchor.is_some()));
        }
    }
    for (seq, (field, location, _)) in selected {
        let value = excerpt(connection, &field, location, 1000)?;
        for (item, at) in items.iter_mut().zip(matched) {
            if *at == seq {
                for name in ["excerpt", "excerpt_start", "excerpt_location"] { item[name] = value[name].clone(); }
            }
        }
    }
    let rows = connection.query(Sql::new("Matched complete bodies",
        "SELECT DISTINCT v.seq,v.origin,v.object_id,v.version_id,v.sha256,c.size_bytes FROM json_each(?1) requested JOIN versions v ON v.seq=requested.value JOIN contents c ON c.sha256=v.sha256 WHERE v.body_index_status='complete' ORDER BY v.seq",
        "SELECT DISTINCT v.seq,v.origin,v.object_id,v.version_id,v.sha256,c.size_bytes FROM jsonb_array_elements_text(($1::text)::jsonb) requested(value) JOIN versions v ON v.seq=requested.value::bigint JOIN contents c ON c.sha256=v.sha256 WHERE v.body_index_status='complete' ORDER BY v.seq"),
        [serde_json::to_string(matched)?])?;
    for row in rows {
        let seq: i64 = row.get(0)?;
        let reference = ObjectRef { origin: row.get(1)?, object_id: row.get(2)?, version_id: row.get(3)? };
        let digest: String = row.get(4)?;
        let size: usize = row.get(5)?;
        // Title/alias (and other metadata-only) matches have no body anchor.
        // Do not present the first bytes as if they were the lexical hit.
        let Some((offset, chars)) = locate(size, &terms, |offset, limit| content.read(&digest, size as u64, offset as u64, limit))? else { continue; };
        let location = Location { reference, pointer: None, offset };
        let value = body_excerpt(content, &digest, size as u64, location, 1000, Some(chars))?;
        for (item, at) in items.iter_mut().zip(matched) {
            if *at == seq {
                for name in ["excerpt", "excerpt_start", "excerpt_location"] { item[name] = value[name].clone(); }
            }
        }
    }
    Ok(())
}

fn body_excerpt(content: &ContentStore, digest: &str, size: u64, location: Location,
                limit: usize, chars: Option<usize>) -> Result<Value> {
    if location.offset as u64 > size { return Err(Error::Invalid("excerpt offset exceeds body size".into())); }
    let bytes = content.read(digest, size, location.offset as u64, limit * 4)?;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) if error.error_len().is_none() => std::str::from_utf8(&bytes[..error.valid_up_to()])
            .map_err(|_| Error::Invalid("excerpt is not UTF-8 text".into()))?,
        Err(_) => return Err(Error::Invalid("excerpt is not on a UTF-8 boundary".into())),
    };
    let start = if let Some(chars) = chars { chars } else {
        let mut reader = content.open_file(digest, size)?.take(location.offset as u64);
        let mut buffer = [0; CAPTURE_BUFFER_BYTES];
        let mut count = 0;
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 { break; }
            count += leading_bytes(&buffer[..read]);
        }
        count
    };
    Ok(json!({"excerpt":text.chars().take(limit).collect::<String>(),"excerpt_start":start,"excerpt_location":location}))
}

impl Store {
    /// Enumerate the retained scientific projection, never canonical JSON.
    /// Byte offsets follow ordinary reads; a split UTF-8 scalar has null text
    /// while data_base64 retains its exact bytes for the incremental consumer.
    pub fn search_field(&self, reference: &ObjectRef, scope: ReadScope<'_>, ordinal: usize,
                        offset: u64, limit: usize) -> Result<Value> {
        self.check_storage()?;
        if !(1..=CHUNK_BYTES).contains(&limit) { return Err(Error::Invalid("search field limit must be 1..65536 bytes".into())); }
        let object = record(&self.connection, reference, scope)?;
        let row = self.connection.query_row(Sql::new("Read one scientific field",
            "SELECT f.seq,f.ordinal,f.pointer,f.total_bytes,EXISTS(SELECT 1 FROM search_fields n WHERE n.seq=f.seq AND n.ordinal=f.ordinal+1) FROM versions v JOIN search_fields f ON f.seq=v.seq WHERE v.origin=?1 AND v.object_id=?2 AND v.version_id=?3 AND f.ordinal=?4",
            "SELECT f.seq,f.ordinal,f.pointer,f.total_bytes,EXISTS(SELECT 1 FROM search_fields n WHERE n.seq=f.seq AND n.ordinal=f.ordinal+1) FROM versions v JOIN search_fields f ON f.seq=v.seq WHERE v.origin=$1 AND v.object_id=$2 AND v.version_id=$3 AND f.ordinal=$4"),
            params![reference.origin,reference.object_id,reference.version_id,ordinal],
            |row| Ok((Field::from_row(row, 0)?, row.get::<_, bool>(4)?))).optional()?;
        let mut result = json!({"ref":reference,"field":null,"next_field":null,"index_coverage":object["index_coverage"]});
        if let Some((field, next)) = row {
            let offset = usize::try_from(offset).map_err(|_| Error::Invalid("field offset exceeds addressable size".into()))?;
            let (bytes, _, _) = field.window(&self.connection, offset, limit)?;
            let end = offset + bytes.len();
            result["field"] = json!({"pointer":field.pointer,"offset":offset,"total_bytes":field.total,
                "next_offset":if end < field.total {Some(end)} else {None},
                "data_base64":STANDARD.encode(&bytes),"text":std::str::from_utf8(&bytes).ok()});
            if next { result["next_field"] = json!(ordinal + 1); }
        }
        Ok(result)
    }

    pub fn search_excerpts(&self, locations: &[Location], scope: ReadScope<'_>, limit: usize) -> Result<Value> {
        self.check_storage()?;
        check_limit(locations.len())?;
        if !(1..=1000).contains(&limit) { return Err(Error::Invalid("excerpt limit must be 1..1000 characters".into())); }
        let refs: Vec<_> = locations.iter().map(|location| location.reference.clone()).collect();
        // Validate the complete request first, retaining ordinary exact-version
        // scope rules even when a location's current object head has changed.
        let objects = records::page(&self.connection, &refs, scope, i64::MAX)?;
        let rows = self.connection.query(Sql::new("Read scientific field locations",
            "SELECT requested.key,f.seq,f.ordinal,f.pointer,f.total_bytes FROM json_each(?1) requested JOIN versions v ON v.origin=json_extract(requested.value,'$.ref.origin') AND v.object_id=json_extract(requested.value,'$.ref.object_id') AND v.version_id=json_extract(requested.value,'$.ref.version_id') JOIN search_fields f ON f.seq=v.seq AND f.pointer=json_extract(requested.value,'$.pointer') ORDER BY requested.key",
            "SELECT requested.ordinal-1,f.seq,f.ordinal,f.pointer,f.total_bytes FROM jsonb_array_elements(($1::text)::jsonb) WITH ORDINALITY requested(value,ordinal) JOIN versions v ON v.origin=requested.value->'ref'->>'origin' AND v.object_id=requested.value->'ref'->>'object_id' AND v.version_id=requested.value->'ref'->>'version_id' JOIN search_fields f ON f.seq=v.seq AND f.pointer=requested.value->>'pointer' ORDER BY requested.ordinal"),
            [serde_json::to_string(locations)?])?;
        if rows.len() != locations.iter().filter(|location| location.pointer.is_some()).count() {
            return Err(Error::Invalid("pointer is not an indexed scientific field".into()));
        }
        let mut items = vec![Value::Null; locations.len()];
        for row in rows {
            let index = row.get::<_, usize>(0)?;
            items[index] = excerpt(&self.connection, &Field::from_row(&row, 1)?, locations[index].clone(), limit)?;
        }
        for (index, (location, object)) in locations.iter().zip(objects).enumerate() {
            if location.pointer.is_none() {
                items[index] = body_excerpt(&self.content, object["sha256"].as_str().unwrap(),
                    object["size_bytes"].as_u64().unwrap(), location.clone(), limit, None)?;
            }
        }
        Ok(json!({"items":items}))
    }
}
