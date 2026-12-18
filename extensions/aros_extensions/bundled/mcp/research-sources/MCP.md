# Research sources

Search scholarly records and retrieve citation metadata without an API key.
This server uses Python's standard library and writes no research files.

| Tool | Input | Result |
| --- | --- | --- |
| `crossref_search` | Bibliographic `query`, optional `limit` (1–20, default 5), `cursor` | Registered scholarly works, DOI links and a continuation |
| `crossref_doi` | `doi` or a doi.org URL | One Crossref metadata record |
| `arxiv_search` | arXiv `query`, optional `limit`, `start`, `sort_by` | Preprints with versioned arXiv IDs and available PDF links |

All tools accept `include_abstract` (default false). For arXiv, use its query
syntax, such as `ti:transformer AND cat:cs.CL` or `id:1706.03762`; `sort_by` is
`relevance`, `lastUpdatedDate` or `submittedDate`.

Each result has `source`, `query`, `items`, `total_results` and `next`. If `next`
is non-null, use that object unchanged as arguments to the same tool for the
following page. Search pages describe the live upstream index, not a frozen
local collection. A source error is an MCP `isError` result with an `error`
object; it is not an empty successful search. HTTP failures preserve their
status and any `Retry-After` value. Requests are not automatically retried.

Records contain `source`, `id`, `title`, `authors` and `url`. Available fields
include `published`, `doi`, `arxiv_id`, `abstract`, `container_title`, `volume`,
`issue`, `pages` and `pdf_url`. Authors have `name` and optionally `orcid`.
Publication dates retain the supplied precision, including a year without an
invented month/day. Missing abstracts and citation fields stay absent. Crossref
abstract markup is converted to plain text; arXiv identifiers retain versions.

Use returned metadata with a citation formatter. Use the source URL or PDF URL
with the existing Knowledge acquisition tool when full text or persistent
materials are needed. Searching does not download papers, create a second
material library or establish that a paper supports a research conclusion.

## Connection and execution

Any stdio MCP client can launch `python -B server.py --config /path/to/sources.json`.
The connection file contains `version: 1`, `user_agent`, and `crossref`/`arxiv`
objects with their `base_url`; Crossref also accepts an optional `mailto`.
This launch mode needs only Python and the configuration file.

The host resolves `${RESEARCH_PYTHON}`, `${PACKAGE_ROOT}` and `${WORKSPACE_ROOT}`
in `manifest.json`. The server reads the single connection file
`System/connections/research-sources.json` under that workspace on each call.
Its version-1 fields are `crossref.base_url`, optional `crossref.mailto`,
`arxiv.base_url` and `user_agent`. Change endpoints or contact information there;
the MCP package carries no second set of endpoint settings. Missing or invalid
configuration is reported by the called tool. Initialization and discovery do
not contact a service.

One persistent server serializes its arXiv requests with at least three seconds
between starts. arXiv applies this limit across all machines under a caller's
control; independently running servers do not share this in-process limiter.
Deployments with several callers must coordinate their combined request rate.
Crossref and arXiv tools are independent: one search does not trigger another.

Official interface references:

- [Crossref REST API](https://www.crossref.org/documentation/retrieve-metadata/rest-api/)
- [Crossref queries and pagination](https://www.crossref.org/documentation/retrieve-metadata/rest-api/tips-for-using-the-crossref-rest-api/)
- [arXiv API manual](https://info.arxiv.org/help/api/user-manual.html)
- [arXiv API request limits](https://info.arxiv.org/help/api/tou.html)
