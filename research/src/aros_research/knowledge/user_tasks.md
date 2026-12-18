# User Knowledge Tasks

Interface for user-owned Knowledge work. All routes are below `/v1/research`.
POST requests include `scope` and the existing `command_id`. GET requests bind
scope through `user_id`, `workspace_id` and optional `project_id` query fields.

## Configuration

`GET /knowledge/configuration` reads the user/workspace configuration, even
when requested from a project. `POST /knowledge/configuration` accepts `model`,
`fallback_models`, `budget`, `max_total_tokens`, `acquisition` and
`expected_revision`.
Models use the existing ModelConfig with connection identities, not credentials.

The response contains `scope`, `revision`, `configured`, `model`,
`fallback_models`, `budget`, `max_total_tokens`, `acquisition`, `budget_group_id`
and `usage`.
An absent model is represented by `model: null` and `configured: false`.
The user Knowledge budget group belongs to the shared Harness; the research
domain does not implement another usage counter or borrow a Session allowance.
New configuration applies to tasks that have not selected their model yet.
`budget` is the shared `RunBudget` type. `usage` is the Harness
`UsageSummary` (the group's `usage` field), or null before a group exists.
Omitted configuration fields retain their previous values; explicit
`max_total_tokens: null` clears the cumulative limit, and `model: null` removes
the model for future admissions without changing already admitted Runs.

`acquisition` contains `max_bytes`, `transfer_timeout` and `network_timeout`.
Defaults are `null`, `null` and `30`: capture streams the complete original
without a total byte or transfer-time ceiling, while each network wait has a
30-second timeout. A supplied object replaces all three choices; omit it to
retain them or set it to null to restore defaults. This configuration is usable
without a model. New captures and reader plans freeze these choices; replay
retains the accepted limits, including older requests whose `timeout` governed
both transfer duration and network waits. Explicit library `AcquisitionLimits`
remain supported. Parser windows, parse timeout and native process resources
keep their existing owners. TAR seekable staging is disposable acceleration;
exceeding its cache size does not reject an otherwise accepted original.

## Tasks And Imports

Existing `POST /knowledge/overviews` and `/knowledge/syntheses` keep the Session
behavior when `session_id` is supplied. Without it they create a durable user
task. `GET /knowledge/tasks` lists tasks with `before`, `limit`, optional `kind`
and `status`; `GET /knowledge/tasks/{operation_id}` reads one exact task.
`POST /knowledge/tasks/{operation_id}/resume` continues its saved work.

Task responses contain:

```text
operation_id, kind, scope,
owner: {kind: "user_knowledge", scope, budget_group_id},
status, waiting_reason, configuration_revision,
request, result, error, created_at, updated_at
```

Statuses are `awaiting_model`, `pending`, `running`, `waiting`, `paused`, `ready`,
`partial`, `failed`, `cancelled`. Missing configuration gives `awaiting_model`
and `waiting_reason: "model_not_configured"`. Existing Run waits retain their
actual reason. Lists return `items` and `next_before`. A pending task is not an
Overview and has no `overview_ref`; the completed domain result is in `result`.
`created_at` and `updated_at` are ISO timestamp strings.
List items contain only request labels, selection phase/count and state. They
retain the optional `request.title` captured from the imported material. The
display title is not part of a task's command identity; replay keeps the saved
request. Older tasks can have no title. Lists also retain
`selection.input.question` to distinguish a human question from the
default map task. Lists omit source arrays/context and return `result: null`;
GET the selected task for its exact request, sources and result. Listing never
loads full Run specifications or complete material arrays from storage.

Imports retain the existing `interpretation_acquisition` and per-material
`semantic_representation` fields. Without a Session, semantic_representation is
the user task above. Original capture and parsing proceed without a model;
the semantic task remains saved for later configuration. The model selection,
material versions and shared budget are frozen before execution. Completed
parsing and model work are not repeated on resume.

`GET /knowledge/acquisitions/{operation_id}/items?after=-1&limit=50` pages the
saved import without loading every item. `total` and `finished` describe the
whole import; `next_after` and `has_more` describe this item page. Pending items
may be reread later. A collection is one material with one retained-member
reading task; valid source cursors continue long members without copying the
live directory or creating independent tasks for every file. A failed member
range stays visible and does not prevent reading subsequent members.

Each human import also creates one finite `kind: "organize"` task, including
single-material imports. Completed readings enter bounded material batches
while the rest of the import continues. Each batch uses the existing Knowledge
tools to find relevant notes/topics and save or reuse linked documents.
The organization result reports `progress: {total, processed, remaining, active}`;
these counts describe material contributions, not completeness of understanding.
`GET /knowledge/tasks/{operation_id}/batches?before=&limit=50` returns saved
batch task/result references. The main task contains the current or recent
batch, rather than every earlier result. This task uses the user Knowledge configuration and
allowance; it does not borrow a Session's model or budget. A reading originally
requested within a Session retains its original owner. Low-level tool parsing
with interpretation disabled does not start a second organization task.

Already retained materials use that same owner through `POST /knowledge/tasks`
with `kind: "organize"` and `request: {materials: [{material_ref,
representation_ref?, overview_ref?}], title?}`. Selection pins exact versions;
it neither reimports sources nor expands to later library additions. The original
task command replays the saved selection. Without a model it remains
`awaiting_model`; configured work uses the existing batches, contributions and
continuation. Agents classify through library labels and hierarchical collections,
without moving original files or creating a second classification store.

The acquisition response includes `organization` with the ordinary task shape.
Its result can contain `documents: [{ref, title, kind, path?, source_refs}]`
collected from successful Knowledge tool receipts and actual source relations.
An assistant's prose is not a document receipt. Existing linked documents can
be reused without rewriting them. Incomplete integration remains `partial`
with `incomplete_reason` and retained results; the existing resume endpoint
continues it. Parsing and reading coverage retain their own meaning and do not
become complete merely because a document was saved.
For a note or topic revised within a task, its contribution names that task's
last successful save. Earlier read versions remain in the trace and history;
their superseded source links do not complete the revised document's coverage.
Read-only comparisons can still return several exact versions.
An active task advances its own child reading and native stage, so the worker
does not separately queue the same contribution through those lower-level
entry points. Independent work remains discoverable.

Source revisions use the same `organize` task owner. These finite tasks have
`request.topic_ref` and `request.source_updates` instead of an acquisition ID;
they identify an existing document and exact changed source versions. Their
model, allowance, progress, native trace, saved documents and explicit
continuation use the ordinary task interfaces. Multiple pending revisions of
one source coalesce before admission. Later revisions cannot change an already
frozen task or be consumed when its earlier source version finishes.

Existing task result events also register late contributions: if an older
reading finishes after a source update was observed, its exact saved document's
retained links are checked against current source versions. These bounded
checks resume without new model calls. Topic revisions produced by maintenance
and source versions already assigned to its tasks do not schedule themselves
again. Preserving a historical account can remain a partial contribution; it
does not create an automatic retry loop.

For an overview, synthesis or map with a failed reading stage, explicit resume
continues that stage from its retained native context, completed tool results
and remaining allowance. Successful stages and their published results remain
in place. The command identifies the stage it actually continued; replay does
not start another Run or release a later pause. There is no automatic model
retry loop. A source acquisition or parsing gap remains a source gap and is
not cleared by continuing a semantic stage.

## Pause, Stop And Resume

`POST /knowledge/acquisitions/{operation_id}/pause|cancel|resume` controls the
original import and returns its small Summary: `cursor`, `operation_id`, `scope`,
`status`, `total` and `finished`. Read saved materials through the existing item
page. `POST /knowledge/tasks/{operation_id}/pause|cancel|resume` returns the Task;
for an import's reading or organization task, it controls that same whole import.
Independent tasks retain their own controls. Requests contain only `scope` and
`command_id`; replay keeps the original command and does not release a later pause.

An import owns one control state. Pause or stop holds subsequent acquisition,
reading and organization work; the worker does not bypass it through a child.
Already-admitted work can reach its existing save boundary. A reading Run still
shared with an unfinished caller outside the import remains available to that
caller. Original bytes and completed results remain readable while work is held.
Unfinished tasks report `paused` or `cancelled` with `user_paused` or `user_cancelled`;
ready tasks remain ready. Configuring a model does not release a human hold.

Resume continues the original task and unfinished stages with retained results
and allowance. A paused Run resumes in place; a cancelled Run remains cancelled,
and its unfinished stage continues through the existing retained-context path.
It does not require another import or repeat completed readings.

## Library And Topic Maps

`POST /knowledge/maps` accepts `topic`, `question` and either exact `materials`
or a library selection using optional `query` and `category`. Empty selection
uses the current whole library. Explicit materials use the existing
`KnowledgeSynthesisSelection[]`: each item contains both `material_ref` and
`representation_ref`; `overview_ref` is optional. Notes and topic pages use the
same exact text reference for both fields. Their authored text enters synthesis
directly, with its original kind; no preliminary interpretation is required.
`topic` is a user-visible name, not a claim
that a classifier has already established the materials' meaning. Classification
and category filtering belong to the shared catalog.

Creation saves the selection inputs and source cut; the background worker
collects exact material/representation versions without reading source bodies.
Originals are expanded through existing `derived_from` links at the same native
`source_cut` as the catalog selection. Each advance processes one catalog or
relation page. Later parsing does not silently enter an already frozen map.
During selection the task is `pending`, `selection.phase` is `collecting`, and
the materials list may be empty or partial. `selection.selected_count` reports
readable selected versions. `unread_source_count` and `unread_sources` retain
matched originals without a text representation at this cut; each entry has
its exact ref, title, kind, scope and `reason: "no_text_representation"`.
They are not included in the synthesis's completed-reading count.
After selection, a missing model gives `awaiting_model`. Later imports
do not expand the recorded cut. Repeating a creation command retains its input
and saved progress. The persisted task has
`kind: "map"`; it uses the same original-source synthesis and Harness as other
Knowledge work. Without a model the selection is retained in `awaiting_model`.
`GET /knowledge/maps` and `/knowledge/maps/{operation_id}` read these tasks;
the final result contains the existing exact `synthesis_ref` and source coverage.
Map creation does not accept `session_id`: it always uses the user Knowledge
model and budget. Map listing accepts `before`, `limit` and `status`; `topic`
and `query` describe each saved selection, not a supported list filter.
The existing singular `GET /knowledge/map` remains the per-material reading view.
Browsing maps reads saved tasks and results, not a fresh full-library scan.

## Harness Integration

User Knowledge keeps one allowance for the user/workspace while each task keeps
its actual project scope. The Harness can bind project Runs to their parent
user/workspace group; a project-owned group covers only its own project.
Knowledge does not create a synthetic Session or replace the Run's project
scope to share an allowance. Unlimited groups may omit `max_total_tokens` in
the native response; the configuration interface represents this as null.

`research/tests/test_knowledge_user_runtime.py` exercises the API through a
local Rust Host and Universe with a deterministic model endpoint. It covers
capture without a Session, recovery between parsing and semantic admission,
budget waits followed by continuation of the same Runs, and saved map sources
under a shared user allowance. This establishes the execution contracts, not
the quality of a model's interpretation or an installed product's state.

## Integration Results

On 2026-10-30 the local Rust Host/Universe checks completed: imports remain
recoverable across parser/queue interruption; a task waiting at an 18-token
allowance continues its original Runs after an explicit increase to 72; two
projects complete maps under one user allowance while retaining their project
scope and the sources selected before later imports. The model endpoint was a
local deterministic fixture. The unlimited-allowance case exposed an incorrect
required-field assumption in Python; optional native limits now read as null.

`test_knowledge_user_views.py` passed four checks on SQLite and four on
PostgreSQL 14.24. A task with 1,000 exact source pairs and over 1 MB of context
retains its full detail while the tested list page and SQL result each stay
below 8 KB. The checks cover saved insertion-order pagination, owner identity,
and optional unlimited budgets. After adding material titles, only the two
affected cases were rerun on each database; titles and older untitled tasks
both passed. The source-page helper check covers stored data projection, not
an exposed paginated reading API. Installed browser behavior is verified by
the product integration separately.
