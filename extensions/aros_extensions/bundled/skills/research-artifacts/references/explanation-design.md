# Design an explanation around the question

Choose the representation that exposes the relationship the reader needs. A visual
should let them understand something, not merely signal that the answer is elaborate.

| Reader's difficulty | Useful representation | What must remain visible |
|---|---|---|
| Which option differs and why? | Shared-axis comparison or compact table | Common conditions, quantities and units |
| What causes the change? | Mechanism diagram plus an adjustable model | Changed input, consequence and assumptions |
| Where does this result come from? | Worked derivation or linked source detail | The decisive step, not just the final number |
| How do parts depend on each other? | Small dependency diagram | Direction and meaning of each relationship |
| Why does an example fail elsewhere? | Side-by-side cases or a boundary control | The condition that changes the conclusion |
| What is happening in the data? | Plot linked to selected records | Sampling, aggregation and missing values |

Begin with a meaningful view, not an empty canvas or setup wizard. Put the main
finding next to the visual. Reveal derivation or source detail when requested.
Select one or two controls that answer the question; more controls are not more
explanation. Change the plotted result, equation values and explanatory text
consistently when a control changes. A decorative slider is not an interaction.

Use a table, static image or prose when it does the job. For an interactive view,
retain an understandable static state and a usable saved file. Avoid dependence on
external CDNs for an otherwise local explanation. Keep labels legible on narrow
screens, controls keyboard-accessible, and meaning distinguishable without color.
Choose typography and visual hierarchy for the content rather than wrapping every
sentence in a card. Permit a richer design when it serves the work.

Separate measured data, computed model output and conceptual illustration. A smooth
curve does not imply measured precision. Give a simulated quantity its equation,
parameters and domain. Do not manufacture a numeric forecast to fill a chart.

The sampling example demonstrates one reusable pattern: the reader changes a
physical parameter, sees the resulting ambiguity, and returns that exact state to
the discussion. Adapt the pattern to the actual question; do not copy its subject
into unrelated research. For large datasets, retrieve or aggregate only the displayed
portion while preserving the original data outside the visualization.

When discussing a selection, include its values, units, assumptions and source in
the draft sent through the existing `artifact:compose` bridge. Do not transmit a
screenshot alone when the numerical state is what matters. A local control need not
call a model. Do not build an additional chat backend inside an explanatory artifact.

Open the result once and operate the controls that carry the explanation. Inspect
the relevant plot or layout and correct real defects. This is part of finishing the
artifact, not a reason to generate a dashboard of checks or success badges.
