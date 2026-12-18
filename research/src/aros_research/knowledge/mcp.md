# Knowledge from another Agent

`aros-knowledge-mcp` exposes the running product's Knowledge library through
[MCP stdio](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports).
It does not create a Research Session, duplicate the library or run a second
background worker. Install the same `aros-research` package as the product, then
configure any MCP client that accepts a stdio server:

```json
{
  "mcpServers": {
    "knowledge": {
      "command": "aros-knowledge-mcp",
      "args": ["--url", "http://127.0.0.1:8780"]
    }
  }
}
```

Use the actual product address. A source checkout can instead run
`python -m aros_research.knowledge.mcp --url ADDRESS` with its normal Python
dependencies and generated protocol package available.

For an authenticated shared server, provide `AROS_TOKEN` in the client's
environment or pass `--token-file PATH`; the token is never a tool argument.
The default user/workspace scope comes from the authenticated Host capabilities.
`--project-id ID` selects a project in that workspace. To access a project shared
by another account, use `--shared-owner OWNER --project-id ID`; the existing
membership controls apply. Shared-project readers can inspect documents and
references; editors can save them and import bibliographic records. Original-file
acquisition remains at the owner's personal entry.

| Tool | Uses the existing owner to |
| --- | --- |
| `knowledge_find` | Find sources, notes and topics, with categories and paginated references |
| `knowledge_query` | Search acquired full-text fragments and return exact source excerpts |
| `knowledge_read` | Read a retained source page and continue with `next_offset` |
| `knowledge_document_read` | Retrieve the complete Markdown document for editing |
| `knowledge_document_save` | Create or revise the same notes and topics shown in the product |
| `knowledge_bibliography_read` | Read an exact reference's editable CSL fields, citation key and attachment refs |
| `knowledge_bibliography_save` | Save reference metadata with its original version and ownership |
| `knowledge_bibliography_import` | Import bibliographic records in resumable pages |
| `knowledge_bibliography_export` | Export selected exact references as CSL JSON, BibTeX, RIS or EndNote XML |
| `knowledge_bibliography_styles` | List installed citation styles, without querying a user's library |
| `knowledge_bibliography_render` | Format a complete Markdown document's inline citations and ordered bibliography |
| `knowledge_history` | Read earlier immutable versions |
| `knowledge_related` | Follow incoming or outgoing source-backed relations |
| `knowledge_acquire` | Submit URLs, server-side paths or retained refs to the existing import worker |
| `knowledge_acquisition_status` | Read import totals and a page of retained material results |
| `knowledge_task_result` | Page a task's saved contributions by `source_run_id`, `section` and `next_offset`, including after continuation |

Paths in imports refer to the Knowledge server's research space, not the MCP
client's computer. Upload files through the product first when those computers
differ. Import capture/parsing and model interpretation retain separate progress;
configure the Knowledge model in the product for understanding and organization.
The MCP bridge neither supplies credentials to a model nor selects another model.
Status reads default to 20 items. Set `after` to `next_after` while `has_more` is
true, or reread a pending item's page as the import advances. `total` and `finished`
describe the whole import; reaching the last page does not imply that every
material has finished. Completed parsing and its later interpretation retain
their separate status and result references.

Bibliographic imports default to 50 records per call. Send the input `text` once,
then retain `command_id`, format and `next_cursor` to continue or replay a page.
`processed/total` describe the whole import; counts and issues describe the
returned page. Import and save receipts omit duplicate metadata; use the exact
reference read when editing. Importing citations does not fetch or read their
full-text attachments, and no model is called by bibliographic exchange.

Citation rendering takes a saved `document_ref`, or the complete draft `text`
and `citations={style,locale?,bindings:[{key,ref}]}`. Markdown uses `[@key]`,
`[@key, p. 12]` and `[@one; @two]`. Bindings retain exact source versions;
rendering does not rewrite the document or choose newer references. Use the full
document, not a paginated excerpt, so numbering and disambiguation remain consistent.

For edits, read the complete document, then send its exact `base_ref` and a stable
`command_id`. Retry a lost response with the same command ID. An edit conflict
returns the retained and working contents; a resolved edit includes the observed
`working_text` so another person's newer file edit is not silently replaced.
Successful saves return a concise receipt; read the returned ref when needed.
Cancelling an MCP wait does not cancel a durable import or undo a committed save.

The bridge uses the same generated request types and Knowledge model-facing
result projection as the product. It emits one JSON tool result, omitting repeated
base64 when decoded text is available. Saved originals and published history are
unchanged. API failures remain tool errors with their actual code and details.
