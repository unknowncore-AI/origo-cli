---
name: research-artifacts
description: Make research questions directly explorable through interactive explanations, parameter controls and data comparisons. Deliver local HTML/SVG and, when useful, carry the user's selected state back into the conversation. Includes an offline CSV explorer.
descriptions:
  zh-CN: "用交互式讲解、参数控件和数据对比，让研究问题可以直接探索；输出本地 HTML/SVG，并可把所选状态带回对话。"
---

# Interactive research artifacts

Make the current question understandable through an interaction the human can use
where the research is discussed. Save the result as HTML/SVG so it remains useful
in the product reader, as a linked deliverable and independently of the conversation.

Choose the interaction that changes understanding: compare series, select a case,
vary a meaningful parameter, inspect a point or reveal a derivation. Connect each
control to the displayed computation, evidence or explanation. For teaching, let
the reader examine how a change affects the mechanism and connect that observation
to the relevant equation or reasoning. Keep measured data, simulations and
explanatory illustrations identified, with units and relevant conditions.

Before choosing a visual, identify what the reader cannot yet see: a causal
relationship, a dependency, a quantitative comparison or the effect of a choice.
Read `references/explanation-design.md` for selecting a representation and building
the explanation around it. Do not use the CSV explorer as the default for unrelated
questions. `assets/sampling-explorer.html` is a complete bilingual example of a
mechanism explanation: equations, curves, sample points and interpretation change
together. It is an illustrative model, not experimental data or a universal template.

Start with a readable result and put optional controls close to what they affect.
Use a restrained palette, legible labels and space between content groups; use
containers for meaningful groups rather than enclosing every sentence in a card.
Keep the page usable in a narrow reader and under keyboard control. Show methods,
source detail and larger data tables on expansion when they would otherwise
overwhelm the main explanation. Do not hide the finding behind setup controls.

When the research object and requested interaction are clear, build that experience
directly. Ask about an unresolved choice only when it changes what should be built.

## Data-series explorer

For numeric CSV curves or comparisons, the included standard-library script builds
a self-contained HTML file with series selection, x-range controls, a data table
and embedded SVG. It requires no network, package install or browser service.
`<skill-dir>` is the parent directory of this guide's `file_path` returned by
`extensions.read`; keep the current research working directory:

```sh
python -B "<skill-dir>/scripts/csv_explorer.py" \
  data/results.csv --x time_s --y measurement --y baseline \
  --title "Response over time" --x-label "Time (s)" --y-label "Response (V)" \
  --description "Measured response and the stated baseline under the recorded setup." \
  --output ../deliverables/response.html
```

This example uses the usual Session `workspace/` and sibling `deliverables/`.
For another layout, use the supplied input and deliverables paths.
Use the existing research Python. If its command is not on PATH, `job` with
`action="environments"` exposes the software/environment catalogs; the installation's
`runtime/research-python.json` under `file_locations.system` provides its interpreter
argv. Run that command through `shell` or `job.start`; this script needs no extra
dependencies.

Choose numeric x and y columns; blank y cells remain gaps. CSV row order and exact
cell text are retained. The viewer filters the displayed x range without changing
the original data. For uncertainty bands, categorical data, large datasets or
another visualization, adapt the HTML/JS source or use the appropriate plotting
library instead of forcing the data into this chart. Preserve the full source
when displaying an aggregate or selected subset.

Add `--discussion-prompt "What explains the difference in the selected range?"`
when the reader should be able to bring a selected view back to the discussion.
The optional action includes the current series, range, source and question in a
conversation draft. The ordinary explorer works without this option.

## Other interactive results

Use plain HTML/CSS/JS and SVG when sufficient; follow an existing project's
framework when it already provides the needed interaction. The included
`assets/series-view.html` is also a compact example of responsive layout and
labelled controls. Keep dependencies local for offline use. A mathematical
explorer should recompute from its stated equations, expose relevant parameter
ranges and distinguish calculated results from measured evidence.

## Continue the conversation

For an interaction that benefits from further research, provide a clear discussion
action using the current selection or parameters. In a conversation preview, a
user-clicked button can add text to that conversation's draft:

```js
discussButton.addEventListener('click', () => {
  const text = describeCurrentSelection();
  if (window.parent !== window) {
    window.parent.postMessage({ type: 'artifact:compose', text }, '*');
  }
  draftPreview.textContent = text;
});
```

Build the text from the current state: the question, relevant values and units,
source and requested next discussion. The human can edit and send the draft through
the ordinary conversation. Loading a page or changing a control does not send a
message or start a model call. Keep the same text accessible when the file is opened
on its own. This action is optional; many useful visualizations need only local
controls. Existing files remain downloadable through the product's file action.

## Present the result

Publish the actual HTML entry in the response contract's `artifacts` so the product
can present it alongside the explanation. Use a user-root workspace URI, for example
`{"uri":"workspace:///Sessions/SESSION/deliverables/response.html","title":"Response over time"}`,
with this Session's real path. Keep adjacent resources together and retain editable
sources. An archive can bundle them for transfer; expose the usable entry document
as well. CLI and independent readers can open the same saved result.

Try the interaction that carries the explanation and compare its output with the
source data or equation. Inspect the affected layout for clipped axes or inaccessible
controls. In the reply, explain the finding and the meaningful choices the reader
can explore. Mention an unresolved issue when it affects the result or its use;
routine test reports, runtime identifiers and file checksums need not become the
research explanation.

