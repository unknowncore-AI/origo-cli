# Prose

Readers do not only read; they predict. They expect certain information in
certain places, and prose is clear when the information is where they look for
it. The pairs below are invented.

## The paragraph

**One job, announced.** A paragraph makes one statement or takes one step, and
its first sentence says which. A reader skimming first sentences should get the
argument of the section.

Before:

> We ran the solver on 206 problems. The problems come from three sources.
> Each was run with the same budget. The results are in Table 2. The new
> method was faster on 143 and never slower by more than 3%. Its largest gains
> were on problems with expensive derivatives; it computed fewer derivatives.

After:

> The new method is faster on 143 of the 206 problems and never slower by more
> than 3%. The problems come from three sources and every run had the same
> budget of function evaluations (Table 2). The gains are largest where
> derivatives are expensive, which is where the method saves most of its work.

The first version is a list of true sentences. The second opens with its point
and uses the rest to support and explain it.

**Old before new.** Begin a sentence with something the reader already has, and
end it with what is new. Each sentence then hands the reader to the next.

Before:

> A probe along the invisible directions is added by the method. The curvature
> of the residual determines the length of the probe. Convergence is restored
> in all five studied degenerate problem classes by this single extra evaluation.

After:

> The method adds a probe along the directions the Jacobian cannot see. The
> length of the probe comes from the curvature of the residual. This costs one
> extra evaluation, and it restores convergence in the five studied degenerate
> problem classes.

**The end of the sentence carries the weight.** Put the new, important
information last, where the reader's attention lands. "The error fell by half
when the mesh was refined" stresses the refinement; "Refining the mesh halved
the error" stresses the result. Choose the one the next sentence continues.

## The sentence

**The actor is the subject, the action is the verb.** Nouns made from verbs
hide who did what.

- Before: "An investigation of the dependence of the yield on temperature was
  carried out." After: "We measured how the yield depends on temperature."
- Before: "There is a requirement for normalization of the inputs." After:
  "The inputs must be normalized."

**Keep subject and verb together.** The reader holds the subject in mind until
the verb arrives.

- Before: "The coating, which was applied in three layers at 80 °C after the
  substrate had been polished and cleaned, reduced delamination." After: "The
  coating reduced delamination. It was applied in three layers at 80 °C to a
  polished, cleaned substrate."

**One idea to a sentence.** When a sentence needs two "which" clauses, it is
two sentences.

**Connect with words that state the relation**: because, so, but, although,
for example, in contrast. "Moreover", "furthermore" and "additionally" say only
that another sentence follows.

**Parallel ideas in parallel form.** "The method is faster on dense problems,
slower on sparse ones, and unchanged on the rest."

**The plain picture first, the conditions after.** Give the mechanism in a
sentence or two that a newcomer could repeat, keeping the conditions needed
to make it true. Develop the remaining qualifications in order of importance.

- Before: "Provided that the gradient of the objective is Lipschitz continuous
  with constant L and that the step size η satisfies 0 < η < 2/L, the iterates
  of gradient descent, started from a point with nonzero gradient, produce
  strictly decreasing objective values."
- After: "Gradient descent with a small positive step size lowers the objective
  wherever the gradient is not zero. If the gradient is Lipschitz continuous
  with constant L, a sufficient condition is 0 < η < 2/L. The constant L bounds
  how fast the gradient changes from point to point."

## Terms, symbols, numbers

- **One name per thing.** Having called it "the probe", do not later call it
  "the escape step" or "the correction". A new word signals a new thing.
- **Define at first use**, in the sentence that needs the term, not in a
  glossary the reader has not reached.
- **A symbol is introduced in words**: "the step length, t" before "t".
  Beyond about ten symbols, give a table of notation.
- **A number has a unit, a comparison, and the precision it deserves.**
  "Runtime fell from 41 s to 29 s" rather than "runtime improved by 29.27%".
  Use the same precision for quantities being compared.
- **Say "percentage points"** for a difference between percentages.

## Statements of uncertainty

State the finding, then the limit, once, at the place it applies.

- Before: "It could perhaps be argued that these results may suggest a possible
  link." After: "In all six runs the effect grew with temperature. The runs
  also differed in humidity, so the cause is not settled."

Do not attach general caveats to ordinary statements. Do not close a section
with a list of things that were not studied unless one of them changes how the
result should be used.

## Openings and endings

Open a section with what it establishes: "Reusing derivatives reduces the
computation per iteration while leaving the chosen steps unchanged." Do not open
with "In this section we will discuss".

End when the point is made. A closing paragraph earns its place only by saying
something the section has made possible: a consequence, a link to the next
section. Not a recap.

## Keep the argument intact

A short conclusion cannot replace the reasoning the reader needs. In this
illustrative mathematical example, the notes contain a differentiable function
on Rⁿ with an L-Lipschitz gradient (L > 0), a gradient step with step size η,
and the bound

\[
f(x-\eta\nabla f(x)) \leq f(x)
-\eta(1-L\eta/2)\|\nabla f(x)\|^2.
\]

"The method converges" would lose the condition and claim more than this
inequality establishes. A manuscript can say:

> The gradient step decreases the objective whenever the gradient is nonzero
> and 0 < η < 2/L. To see this, apply the smoothness inequality with displacement
> −η∇f(x). Its linear term is −η‖∇f(x)‖² and its quadratic term is at most
> Lη²‖∇f(x)‖²/2. Their sum gives the bound above, whose coefficient is positive
> in the stated range. If f has a lower bound and η stays fixed in this range,
> summing the decreases shows that the gradient norms tend to zero. Convergence
> to a global minimum would require further assumptions about f.

The explanation names the condition, carries out the decisive substitution,
and distinguishes decreasing function values from solving the optimization
problem. A message to the person may state the resulting capability briefly;
the paper and the record for another researcher retain this argument.

## Writing in Chinese

Read [Chinese prose](chinese-prose.md): the basics, punctuation, where the
comma goes, whole sentences, and the habits particular to Chinese.
