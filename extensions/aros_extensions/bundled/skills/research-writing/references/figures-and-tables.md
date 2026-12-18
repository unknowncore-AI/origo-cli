# Figures, tables and equations

Many readers look at the figures before the text. Each figure and its caption
should make sense to a reader who has read only the title and the abstract.

## Figures

**One figure, one point.** Decide the sentence the figure exists to support
before drawing it. If it supports two, it is two figures or two panels with
their own labels.

**The caption states the point first.** Then say what is plotted and how to
read it.

- Before: "Figure 3. Results for different methods."
- After: "Figure 3. The new method needs fewer derivative evaluations on every
  problem class. Bars show evaluations to reach the minimum, averaged over the
  problems in each class; lower is better. Error bars span the best and worst
  problem."

**The text says what to see.** "Figure 3 shows the results" tells the reader
nothing. "The saving is largest for the ill-conditioned class (Figure 3,
right)" does.

**Choose the form by the comparison.** A line for a quantity changing along a
continuous axis. Bars for a quantity across a few categories. Points for the
relation between two measured quantities. A table when the exact values matter
more than the pattern.

**Make the comparison easy.** Put the things to be compared next to each other,
on the same axes, in the same units. Order categories by value or by a meaning
the reader knows, not alphabetically. Use the same colour for the same thing
across all figures.

**Label directly.** Axis labels are words with units, "Temperature (K)", not
variable names. Label lines on the plot when there is room, instead of in a
legend the eye must travel to. Say which direction is better when it is not
obvious.

**Use the document's language in figures you create.** Choose fonts that support
its characters. Preserve quoted figures, screenshots and meaningful scientific
symbols; explain unfamiliar labels in the caption. Read the figure at its final
page size and make its labels comfortably legible.

**Remove what carries no data**: heavy grids, boxes, shadows, a third
dimension, colour that encodes nothing.

**Show the spread.** Give the uncertainty or the range, and say in the caption
what the bars mean.

**A figure from data is produced by a script**, kept with the manuscript, so
it can be redrawn when the data change.

## Tables

- A table compares the same attributes across several items. Prose arranged in
  boxes is not a table.
- The title states what the table shows. Column heads carry the units.
- Put the quantities to be compared in adjacent columns, numbers aligned on the
  decimal point, with the same precision down a column.
- Order the rows by something meaningful. Mark the row the text discusses.
- Report counts with their denominators.

In GitHub-flavored Markdown tables, a bare `|` starts a column even inside
math. Write absolute values as `$\lvert x\rvert$` and norms as
`$\lVert x\rVert$`; keep the header and separator rows at the same column count.

## Equations

An equation is part of a sentence and is punctuated as one. Introduce each
symbol in words before or immediately after its first use. Number only the
equations referred to later. Say in words what an important equation means: the
physical or computational content, and what happens in a limiting case. Keep in
the main text the derivation steps a reader needs to believe the result; move
routine algebra to an appendix.

## Schematics

A diagram of a system or a method has one reading direction, usually left to
right or top to bottom. Each box is a thing and each arrow is one kind of
relation, named in the caption. Leave out parts the argument does not use.
