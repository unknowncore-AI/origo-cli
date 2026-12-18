---
name: data-analysis
description: Analyze local SQLite, CSV and TSV research data using read-only queries and computations that respect measurement units, observation levels, joins and group/time structure.
descriptions:
  zh-CN: "用只读查询与计算分析本地的 SQLite、CSV 与 TSV 研究数据，并遵循计量单位、观测层级、表连接与分组/时间结构。"
---

# Data analysis

Keep source files and databases unchanged. Write transformations and computed
results to separate files in the assigned working area; retain the selection,
unit conversions and missing-value treatment needed to interpret those results.

## Read the relevant data

Read `server_id` from MCP discovery for the `research-data` plugin's `local`
server. Use that returned ID with the short tool names `tables`, `query` and
`rows`; do not derive a server identity from the plugin name or package version.

- `tables(path)` reads SQLite structure when table names and columns are unknown.
- `query(path, sql, parameters=None, limit=200)` runs read-only SQL. Bind values
  through `parameters` and SQL placeholders, rather than formatting them into SQL.
  Placeholders cannot substitute table or column identifiers; select those from
  the actual schema.
- `rows(path, offset=0, limit=200, delimiter=None, encoding='utf-8-sig')` reads
  CSV/TSV cell text. Set a known delimiter or encoding explicitly when needed;
  choose types and missing-value codes from the data's meaning, not its appearance.

Use the full result in `structuredContent`, which the MCP consumer automatically
includes in model context; `text` is only a brief summary.

A bounded result is neither a random sample nor the whole dataset. Compute
population aggregates over the relevant full selection in SQL or a program,
not over the first page. SQL pagination needs an explicit order with a unique
tie-breaker; a result-row limit does not bound the cost of a scan or join.

## Preserve measurement meaning

- Identify what one row represents and the keys for subjects, experiments,
  samples or events. Repeated readings of one specimen are not additional
  independent specimens.
- Keep units, calibration and normalization attached to values. Convert before
  combining quantities; a per-subject mean and a mean over all recorded readings
  weight subjects differently when their reading counts differ.
- Separate missing, not applicable, below detection, invalid and measured zero
  when the source distinguishes them. Imputing zero changes both the estimate
  and its denominator. SQL `COUNT(*)` counts rows, `COUNT(x)` counts non-NULL
  values and `AVG(x)` skips NULL; report the denominator that actually applies.
- Preserve identifier text such as leading zeros. Parse decimal conventions,
  sentinel codes and dates deliberately. SQLite casting can turn malformed
  numeric text into zero; conversion is not evidence that a value was numeric.

## Combine observations without changing their weight

For a join, establish the intended relationship at the chosen observation level.
If a key has two measurements on one side and three events on the other, the
join produces six rows: sums, counts and apparent sample size can all change.
Aggregate each side to the needed level, use a fuller key or preserve the
one-to-many relationship according to the question. `DISTINCT` cannot repair an
undefined relationship and may discard legitimate repeated observations.

Retain unmatched cases when they belong in the target population. A filter on
the right-hand table in `WHERE` can discard unmatched rows from a `LEFT JOIN`.
Distinguish a ratio of totals from an average of individual ratios: they answer
exposure-weighted and equal-unit questions respectively. A zero denominator is
undefined, not a zero rate.

## Match the computation to the question

- For paired or repeated measurements, retain subject identity and the relevant
  within-subject contrasts. Uncertainty calculations or resampling should follow
  the independent sampling or assignment unit, not automatically the row count.
- For time-dependent data, preserve time order, timezone and interval boundaries.
  Irregular sampling makes a row mean different from a time-weighted mean;
  resampling or validation may need time blocks rather than shuffled rows.
- For group comparisons, distinguish within-group differences from changing group
  composition. A pooled trend can reverse within groups. Choose weighting and
  adjustment for the requested comparison, not whichever gives significance.
- For prediction, hold out entities or future periods when that matches intended
  use. Fit imputation, scaling and feature selection on training data only;
  linked observations and future information otherwise leak into evaluation.

For large transforms, model fits or resampling, use an available Python
environment and `job` rather than sending the full table through model context.
Load `research-operations` only if execution or environment handling is needed.
Keep filtering and aggregation near the data; use numerical/statistical libraries
for the calculation they actually support, without assuming they are installed.

If an interactive numeric-series comparison would help, load `research-artifacts`
on demand through `extensions.read`. Use that guide's `file_path` directory to
locate `scripts/csv_explorer.py` in the selected package. Keep the research
working directory for command inputs and outputs.
The helper is an optional viewer, not a statistical analysis step.
