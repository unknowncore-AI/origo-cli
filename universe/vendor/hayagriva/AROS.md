# Local CSL processor changes

Source: Hayagriva 0.10.1 from crates.io, licensed MIT OR Apache-2.0.
The bundled CSL styles retain their upstream attribution in `NOTICE`.
Source, compiled style/locale archives and required documentation are retained;
the upstream CLI/test runners are not built by the product.

Local changes are confined to `src/csl/mod.rs`:

- Backport upstream [#517](https://github.com/typst/hayagriva/pull/517), commit
  `dbf3cf4`: one ambiguous group's pending rerender must not skip disambiguation
  of later groups.
- Resolve [#469](https://github.com/typst/hayagriva/issues/469) for the document
  driver: assign year suffixes using the already-computed bibliography order.
  This does not change the style's sorting rules or numeric citation order.
- Measure `near-note-distance` using the actual note numbers, as specified by
  [CSL](https://docs.citationstyles.org/en/stable/specification.html#note-distance),
  rather than counting citation clusters. An authored note can contain several
  clusters, and intervening notes need not contain citations.

The product's `citations` test preserves inverse citation/bibliography order,
five independent ambiguous groups, locators, repeated numeric citations and
actual note distances across intervening authored notes and multiple clusters.
Reconcile these changes when updating the upstream dependency.
