---
name: library
description: Turn structured source records into a readable material table, BibTeX references or an interactive local HTML library using this plugin's MCP tool.
descriptions:
  zh-CN: "用本插件的 MCP 工具，把结构化的来源记录整理为可读的资料表、BibTeX 引用或可交互的本地 HTML 资料库。"
---

# Research library

Use the plugin's `library_render` tool with source records already obtained from
`research-sources`, Knowledge or the current research. Pass the source search's
`items` as `records`; request one format: `markdown`, `bibtex` or `html`.

Each record needs a title. Preserve available authors, publication date, DOI,
arXiv ID, URL and source identity. Authors may be name strings or objects with
`name`, and optional `family`, `given` and `orcid`. Dates use `published` and
arXiv identifiers use `arxiv_id`. Missing bibliographic details remain absent.
The tool formats supplied metadata; it does not retrieve papers or assess them.

The HTML view supports text/source filters, date/title sorting, source links,
abstract expansion and the original records. It runs locally without network
dependencies; following a source link opens that source. BibTeX uses `ref1`,
`ref2`, ... in the supplied record order, with source URLs and identifiers.

The result contains `content`, `media_type` and a suggested `filename`.
Save `content` with the existing file-writing tool in the caller's actual working
area (for example the Session's deliverables, or the branch's scaling directory).
The MCP server does not write workspace files. Keep the source records alongside
the exported file when they are useful for later updates; the HTML already embeds
them intact. Link the saved result in the research response.
