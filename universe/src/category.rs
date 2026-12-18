//! Conservative original-material categories, shared by records and SQL selection.
use crate::{Error, Result};

const TYPES: &[(&str, &[&str])] = &[
    (
        "papers",
        &[
            "paper",
            "papers",
            "article",
            "journal-article",
            "proceedings-article",
            "conference-paper",
            "preprint",
            "posted-content",
            "thesis",
            "dissertation",
            "review",
        ],
    ),
    (
        "books",
        &[
            "book",
            "books",
            "book-chapter",
            "book-part",
            "monograph",
            "reference-book",
            "edited-book",
        ],
    ),
    (
        "data",
        &["data", "dataset", "datasets", "dataset-collection"],
    ),
    (
        "code",
        &[
            "code",
            "software",
            "repository",
            "package",
            "computational-notebook",
        ],
    ),
    (
        "web",
        &["web", "webpage", "web-page", "website", "blog", "blog-post"],
    ),
    (
        "documents",
        &["document", "documents", "report", "manual", "specification", "standard",
          "presentation", "patent", "technical-document", "technical-report"],
    ),
    ("media", &["media", "image", "audio", "video", "photograph", "recording"]),
    ("notes", &["note", "notes", "research-note", "memo"]),
    ("topics", &["topic", "topics", "knowledge-synthesis"]),
    ("references", &["reference", "bibliographic-record"]),
    ("materials", &["material", "materials", "collection"]),
];

pub(crate) fn selector(value: Option<&str>) -> Result<Option<&str>> {
    match value {
        Some("all") => Ok(Some("%")),
        Some(value) if TYPES.iter().any(|(category, _)| *category == value) => Ok(Some(value)),
        None => Ok(None),
        _ => Err(Error::Invalid(
            "category must be all, papers, books, documents, media, notes, topics, data, code, web or materials".into(),
        )),
    }
}

fn values(items: &[&str]) -> String {
    items
        .iter()
        .map(|item| format!("'{item}'"))
        .collect::<Vec<_>>()
        .join(",")
}

fn normalized(value: &str) -> String {
    format!("replace(replace(lower(trim({value})),'_','-'),' ','-')")
}

fn declared(value: &str) -> String {
    let mut result = format!("CASE {}", normalized(value));
    for (category, aliases) in TYPES {
        for alias in *aliases {
            result.push_str(&format!(" WHEN '{alias}' THEN '{category}'"));
        }
    }
    result.push_str(" END");
    result
}

pub(crate) fn json(column: &str, path: &[&str], pg: bool) -> String {
    if pg {
        match path {
            [field] if field.parse::<i64>().is_err() => format!("({column})::jsonb->>'{field}'"),
            _ => format!("({column})::jsonb#>>'{{{}}}'", path.join(",")),
        }
    } else {
        let path = path
            .iter()
            .map(|part| {
                if part.parse::<usize>().is_ok() {
                    format!("[{part}]")
                } else {
                    format!(".{part}")
                }
            })
            .collect::<String>();
        format!("json_extract({column},'${path}')")
    }
}

fn before(value: &str, delimiter: &str, pg: bool) -> String {
    if pg {
        format!("split_part({value},'{delimiter}',1)")
    } else {
        format!("substr({value},1,instr({value}||'{delimiter}','{delimiter}')-1)")
    }
}

fn source_rows(column: &str, pg: bool) -> (String, String, String) {
    if pg {
        (
            format!("jsonb_array_elements(({column})::jsonb) WITH ORDINALITY AS s(value,ordinal)"),
            "s.value".into(),
            "s.ordinal".into(),
        )
    } else {
        (
            format!("json_each({column}) s"),
            "CASE WHEN s.type='object' THEN s.value ELSE '{}' END".into(),
            "s.key".into(),
        )
    }
}

fn url_category(pg: bool) -> String {
    let clean = before(&before("address", "?", pg), "#", pg);
    let authority = before("address", "/", pg);
    let host = before("authority", ":", pg);
    let route = if pg {
        "trim(both '/' from path)"
    } else {
        "trim(path,'/')"
    };
    let first = before("route", "/", pg);
    let second_rest = format!("substr(route,length({first})+2)");
    let second = before(&second_rest, "/", pg);
    let third = before(
        &format!("substr({second_rest},length({second})+2)"),
        "/",
        pg,
    );
    let digits = if pg {
        "first ~ '^[0-9]+$'"
    } else {
        "first<>'' AND first NOT GLOB '*[^0-9]*'"
    };
    format!("(WITH url_address(address) AS (
        SELECT CASE WHEN raw_url LIKE 'https://%' THEN substr(raw_url,9)
                    WHEN raw_url LIKE 'http://%' THEN substr(raw_url,8) END),
      clean_url(address) AS (SELECT {clean} FROM url_address),
      authority_path(authority,path) AS (SELECT {authority},substr(address,length({authority})+1) FROM clean_url),
      route_parts(host,route) AS (SELECT {host},{route} FROM authority_path),
      segments(host,route,first,second,third) AS (SELECT host,route,{first},{second},{third} FROM route_parts)
      SELECT CASE
        WHEN host IN ('arxiv.org','export.arxiv.org') AND first IN ('abs','pdf','html') AND second<>'' THEN 'papers'
        WHEN host IN ('biorxiv.org','www.biorxiv.org','medrxiv.org','www.medrxiv.org') AND route LIKE 'content/_%' THEN 'papers'
        WHEN (host='pubmed.ncbi.nlm.nih.gov' AND ({digits}))
          OR (host='pmc.ncbi.nlm.nih.gov' AND route LIKE 'articles/_%')
          OR (host='europepmc.org' AND route LIKE 'article/_%') THEN 'papers'
        WHEN host='openlibrary.org' AND first IN ('works','books') AND second<>'' THEN 'books'
        WHEN host IN ('github.com','gitlab.com') AND first<>'' AND second<>''
          AND (route NOT LIKE '%/%/%' OR third IN ('tree','blob','raw','archive','releases')) THEN 'code'
        WHEN (host='raw.githubusercontent.com' AND first<>'' AND second<>'' AND third<>'')
          OR (host IN ('npmjs.com','www.npmjs.com') AND route LIKE 'package/_%')
          OR (host='pypi.org' AND route LIKE 'project/_%') THEN 'code'
        WHEN host IN ('huggingface.co','kaggle.com','www.kaggle.com') AND route LIKE 'datasets/_%' THEN 'data'
      END FROM segments)")
}

/// The aliases are SQL identifiers supplied by this repository, never request text.
pub(crate) fn expression(pg: bool, owner: &str, version: &str, identity: &str) -> String {
    let kind = declared(&format!("{owner}.kind"));
    let metadata = format!("{version}.metadata");
    let sources = format!("{version}.sources");
    let mut candidates = ["material_type", "source_type", "object_type", "category"]
        .iter()
        .map(|field| declared(&json(&metadata, &[field], pg)))
        .collect::<Vec<_>>();
    candidates.push(format!("NULLIF({kind},'materials')"));
    let (source_rows, source, ordinal) = source_rows(&sources, pg);
    let declared_source = ["material_type", "source_type", "object_type", "kind"]
        .iter()
        .map(|field| {
            format!(
                "NULLIF({},'materials')",
                declared(&json(&source, &[field], pg))
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    candidates.push(format!("(SELECT category FROM (SELECT {ordinal} AS ordinal,COALESCE({declared_source}) AS category FROM {source_rows}) declared_sources WHERE category IS NOT NULL ORDER BY ordinal LIMIT 1)"));
    let source_url = json(&source, &["url"], pg);
    let final_url = json(&metadata, &["retrieval", "final_url"], pg);
    let original_url = json(&metadata, &["retrieval", "url"], pg);
    let url = url_category(pg);
    candidates.push(format!(
        "(SELECT category FROM (SELECT ordinal,{url} AS category FROM (
        SELECT {ordinal} AS ordinal,lower(trim({source_url})) AS raw_url FROM {source_rows}
        UNION ALL SELECT 2147483647,lower(trim({final_url}))
        UNION ALL SELECT 2147483648,lower(trim({original_url}))
        ) urls) classified_urls WHERE category IS NOT NULL ORDER BY ordinal LIMIT 1)"
    ));
    candidates.push(declared(&json(&format!("{identity}.metadata"), &["material_identity", "material_type"], pg)));
    let media = format!(
        "lower(trim({}))",
        before(&format!("{version}.media_type"), ";", pg)
    );
    let formats: &[(&str, &[&str], &[&str])] = &[
        (
            "books",
            &["application/epub+zip", "application/x-mobipocket-ebook"],
            &["epub", "mobi", "azw", "azw3"],
        ),
        (
            "data",
            &[
                "text/csv",
                "text/tab-separated-values",
                "application/vnd.apache.parquet",
            ],
            &[
                "csv", "tsv", "parquet", "arrow", "feather", "h5", "hdf5", "nc", "npy", "npz",
                "sqlite", "sqlite3", "xls", "xlsx", "ods",
            ],
        ),
        (
            "code",
            &[
                "application/javascript",
                "text/javascript",
                "text/x-python",
                "application/x-ipynb+json",
            ],
            &[
                "py", "rs", "c", "cpp", "cc", "h", "hpp", "java", "js", "jsx", "ts", "tsx", "go",
                "jl", "r", "sh", "ipynb", "sql", "kt", "swift", "scala", "f", "f90",
            ],
        ),
        (
            "web",
            &["text/html", "application/xhtml+xml"],
            &["html", "htm"],
        ),
        (
            "documents",
            &["application/msword", "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
              "application/vnd.oasis.opendocument.text", "application/vnd.ms-powerpoint",
              "application/vnd.openxmlformats-officedocument.presentationml.presentation",
              "application/vnd.oasis.opendocument.presentation", "application/rtf", "text/rtf"],
            &["doc", "docx", "odt", "ppt", "pptx", "odp", "rtf"],
        ),
    ];
    let mut format = "CASE".to_string();
    for (category, media_types, suffixes) in formats {
        let suffixes = suffixes
            .iter()
            .map(|suffix| format!("lower({version}.title) LIKE '%.{suffix}'"))
            .collect::<Vec<_>>()
            .join(" OR ");
        format.push_str(&format!(
            " WHEN {media} IN ({}) OR {suffixes} THEN '{category}'",
            values(media_types)
        ));
    }
    format.push_str(&format!(" WHEN {media} LIKE 'image/%' OR {media} LIKE 'audio/%' OR {media} LIKE 'video/%' THEN 'media' ELSE 'materials' END"));
    candidates.push(format);
    // Original kinds are explicit. A synthesis/representation cannot enter the
    // material catalog by mentioning a paper in metadata or using its MIME type.
    format!(
        "CASE WHEN {kind} IS NOT NULL THEN COALESCE({}) END",
        candidates.join(",")
    )
}

pub(crate) fn visible(pg: bool, owner: &str, scope: usize) -> String {
    let scope_param = format!("{}{scope}{}", if pg { "$" } else { "?" }, if pg { "::text" } else { "" });
    let reader = |field| json(&scope_param, &[field], pg);
    let source_owner = |field| json(&format!("{owner}.scope"), &[field], pg);
    let user = format!("{}={}", source_owner("user_id"), reader("user_id"));
    let workspace = format!(
        "{}={}",
        source_owner("workspace_id"),
        reader("workspace_id")
    );
    let project = source_owner("project_id");
    let reader_project = reader("project_id");
    let exact = if pg {
        format!("{}='true'", reader("exact_scope"))
    } else {
        format!("{}=1", reader("exact_scope"))
    };
    let equal = if pg { "IS NOT DISTINCT FROM" } else { "IS" };
    format!("{user} AND {workspace} AND (CASE WHEN {exact} THEN {project} {equal} {reader_project} ELSE ({reader_project} IS NULL OR {project} IS NULL OR {project}={reader_project}) END)")
}

fn original_match(pg: bool) -> String {
    original_match_scoped(pg, 1)
}

fn original_match_scoped(pg: bool, scope: usize) -> String {
    let source = |field| {
        let part = json("v.metadata", &["material_ref", field], pg);
        let parsed = json("v.sources", &["0", "ref", field], pg);
        format!("CASE WHEN o.kind='representation_part' THEN {part} ELSE {parsed} END")
    };
    let array_length = if pg {
        "jsonb_array_length(v.sources::jsonb)"
    } else {
        "json_array_length(v.sources)"
    };
    let visible = visible(pg, "mo", scope);
    format!(
        "mv.origin={} AND mv.object_id={} AND mv.version_id={}
        AND (o.kind='representation_part' OR {array_length}=1) AND {visible}",
        source("origin"),
        source("object_id"),
        source("version_id")
    )
}

/// Explicit parsed-source searches select by their pinned original's category.
pub(crate) fn is_original(owner: &str) -> String {
    let kinds: Vec<_> = TYPES.iter().flat_map(|(_, aliases)| aliases.iter().copied()).collect();
    format!("{} IN ({})", normalized(&format!("{owner}.kind")), values(&kinds))
}

pub(crate) fn selection(pg: bool, through: usize) -> String {
    let kind_param = if pg { "$2::text" } else { "?2" };
    let identity = crate::material_identity::join(pg, "mo", "mv", "ms", 1, through);
    let cut = format!("{}{through}", if pg { "$" } else { "?" });
    format!("CASE WHEN {kind_param} IN ('representation_part','representation') AND o.kind={kind_param}
        THEN (SELECT {} FROM versions mv JOIN objects mo ON mo.origin=mv.origin AND mo.object_id=mv.object_id
          {identity} WHERE {} AND mv.seq<={cut}) ELSE {} END", expression(pg, "mo", "mv", "ms"), original_match(pg), expression(pg, "o", "v", "mi"))
}

/// The reader's watermark, not today's mutable head, decides which source is current.
pub(crate) fn current_source(pg: bool, through: usize) -> String {
    current_source_scoped(pg, through, 1)
}

pub(crate) fn current_source_scoped(pg: bool, through: usize, scope: usize) -> String {
    source_at(pg, through, scope, "1=0")
}

pub(crate) fn source_at(pg: bool, through: usize, scope: usize, history: &str) -> String {
    let member = crate::collections::visible_member(pg, "mv", scope, through, history);
    let archive = crate::collections::archive_source_at(pg, "mo", "mv", scope, through, history);
    let through = format!("{}{through}", if pg { "$" } else { "?" });
    format!("o.kind IN ('representation_part','representation') AND EXISTS (
        SELECT 1 FROM versions mv JOIN objects mo ON mo.origin=mv.origin AND mo.object_id=mv.object_id
        WHERE {} AND mv.seq<={through} AND ({history} OR mo.kind='collection_member' OR mv.revision=(SELECT MAX(w.revision) FROM versions w
            WHERE w.origin=mv.origin AND w.object_id=mv.object_id AND w.seq<={through}))
        AND (mo.kind!='collection_member' OR {member}) AND {archive})", original_match_scoped(pg, scope))
}
