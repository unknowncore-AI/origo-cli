# Composition: papers and reports

Read only the section for the form you are writing. Proposals, briefs, books
and essays are in [other forms](other-forms.md); talks are in
[slides](slides.md). Each section
gives the reader, the skeleton, what each part must do, and the usual way the
form goes wrong. The skeletons are defaults to adapt, not outlines to fill.
Examples are invented.

## Scientific paper

The reader is a researcher in or near the field who decides from the title and
abstract whether to read on, then looks at the figures, then reads the
introduction.

**Title.** The subject and the finding, in words the field searches for. "A
residual-level curvature probe solves rank-deficient least-squares problems"
says more than "On improved methods for nonlinear least squares".

**Abstract.** State the setting, the specific problem or gap, what was done,
the main result and what it changes. Give quantities when they carry the result;
for a theoretical contribution, state the conclusion and its assumptions.
Keep names understandable and omit praise of the work. Follow the venue's
format when one is specified.

> Standard least-squares solvers stop when the gradient vanishes. Where the
> Jacobian loses rank, the gradient can vanish at points that are not minima,
> and these solvers halt there. We add one probe along the directions the
> Jacobian cannot see, using the curvature of the residual itself. On five
> families of rank-deficient problems the method reaches the minimum in every
> case, where existing solvers succeed in at most one case in five; on standard
> problems its results are identical to a trust-region method's. These comparisons
> show a gain on the studied rank-deficient problems while retaining the
> reference method's results on the standard set.

**Introduction.** Four paragraphs is often enough: what the field wants and
why; what is missing, shown by the closest earlier work and where it stops;
what this paper does; what it finds and what follows. A reader who stops at the
end of the introduction should know the result.

**Results.** Organized by the questions the results settle, one subsection per
question, each opening with its answer. Explain why an experiment or derivation
was needed before giving its outcome. Compare on common quantities and
conditions.

**Discussion.** What the results mean together, how they sit with earlier
work, where they stop holding, what they make possible. Not a second summary.

**Methods.** Enough that a competent reader could repeat the work: the setup,
the data, the procedure, the choices that affect the outcome.

For theoretical work, put the decisive construction where the reader can see
it, not behind a row of preliminary lemmas. For a method, show what becomes
possible and what the nearest alternative could already do. Keep negative or
conflicting results when they change the explanation.

Goes wrong when: the introduction narrates the history of the project; results
are listed in the order they were obtained; the contribution appears first on
page five.

## Research report

The reader asked for the work, or must act on it. They want the answer first
and the means to trust it second.

1. **Summary**, on the first page: the question, the answer, the two or three
   findings that carry it with their numbers, the limits, the recommendation if
   one was asked for. A reader who stops here has the result.
2. **Background and question.** What the reader needs in order to understand
   the question, and the question stated precisely.
3. **Main idea and contribution.** What is new in understanding or capability,
   in plain terms.
4. **Theory and methods.** The model, derivation, algorithm or design that
   makes the result understandable. Keep the indispensable derivations and
   physical explanations in the main text.
5. **Simulations and experiments.** What was computed or measured, on what,
   compared with what, and why that answers the question.
6. **Results and discussion.** Each result, what it shows, what it does not,
   and what the results mean together.
7. **Conclusions and use.** What is now established, where it applies, what
   remains open.
8. **Appendices.** Supporting derivations, commands to repeat the work,
   extended tables. The reader should never need the appendix to follow the
   argument.

The included report template supplies these roles. A replication or a negative
result makes a good report without invented novelty.

Goes wrong when: the report is the working record with headings added; every
section begins with what was done instead of what was found; the limits appear
only as a closing list.

## Survey report

A report of an investigation into how things are: what institutions do, what a
market looks like, what sources say. The reader usually has a decision to make.

1. **Summary**: the question, the main findings, what they imply for the
   decision.
2. **Question and scope**: what was asked; what was included and excluded, and
   why; the period covered.
3. **How the material was gathered**: sources, sample, dates, how each item was
   read and classified. Brief, but enough for the reader to judge coverage.
4. **Findings, organized by question**, not by source. For each: the pattern,
   the count or share behind it, one or two concrete cases, the exceptions.
5. **Comparison**: one table that sets the cases side by side on the attributes
   that matter.
6. **What the findings mean**: explanations, and how sure each is.
7. **Recommendations**, each tied to the finding it rests on, and each stating
   who would do what.
8. **Limits**: what the material cannot show.
9. **Sources**, each recoverable.

Report counts with their denominators ("9 of 26 universities"), and keep
"states it", "does not state it" and "not found" apart.

Goes wrong when: findings are presented source by source; recommendations
arrive without the finding that supports them; percentages appear without the
number they are percentages of.

## Literature survey

The reader wants a map of a field and a judgment about where it stands.

Organize by question, approach or mechanism, never paper by paper. Open with
the question the field is trying to answer and the organizing principle of the
survey. For each group of work give the idea, what it achieves, and where it
stops, and compare groups on common terms in a table. Close with what is
settled, what is contested and why, and the open problems that look tractable.
A survey without a point of view is a bibliography.
