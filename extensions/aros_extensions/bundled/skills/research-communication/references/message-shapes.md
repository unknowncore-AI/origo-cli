# Message shapes

Messages and research records, with shapes and examples. The examples are
invented; they show order and wording, not facts to reuse.

## 1. Progress message

Sent without being asked, when something has changed for the reader.

Shape:
1. Where things stand, measured against the reader's goal.
2. What changed since the last message, and what it means for the result they
   asked for.
3. The one condition or unknown that limits it, if there is one.
4. What comes next.

Send nothing when the first two answers are the same as last time. A finished
step is not news; a changed answer is.

Not this:

> Step 12 turned the integrated arm into an adjudicable result: on the 206-case
> grid `trf_final` reaches 29/29 on MGH, nj drops 29.4%, c_J=n cost is 3226
> against 4226 for `scipy_trf`; criteria were preregistered; still not claiming
> SOTA.

But this:

> The new method now solves all 29 public standard problems, as many as the
> strongest existing method. When derivatives are expensive to compute it needs
> about a quarter less total computation; when they are cheap the two are
> level. So it is competitive on these problems and ahead in one regime, which is not
> yet the general lead you asked for. Next I look at why it gains nothing when
> derivatives are cheap.

中文的例子。不要这样：

> 第 7 步完成 B2a 口径对齐：coding_v11 与正文 §2 逐条核验一致，明载 9 份，
> 证据链闭环，判据通过，报告可封版。

要这样：

> 报告里两处数字和原始编码表对不上的地方已经改完，现在正文、附录和幻灯片
> 说的是同一组数：26 所高校中有 9 所在规定里明确要求学生声明使用了生成式 AI。
> 结论没有变。剩下的是把 PDF 重新生成一遍。

## 2. Answer to a question

Shape:
1. The answer itself: yes, no, a number, a choice, or "it depends on X".
2. The reason it is the answer.
3. The condition under which it would be different.
4. What you would do, if the question was really "what should I do".

Answer the question that was asked. When its premise is wrong, say which part
and why, keep the part that is right, and go on from there.

Question: "If we rewrite it in Rust, will the disconnections go away?"

Not this:

> Great question! Rust offers memory safety and fearless concurrency, which are
> crucial for robust systems. However, it is worth noting that migration
> involves several considerations...

But this:

> No. The disconnections happen because closing the window also ends the
> background process, and that would be true in any language. The fix is to let
> the computation run in a process that does not belong to the window, and to
> find the same task again on reconnecting. Rust can do that; so can the
> current code, with about a day of work.

## 3. Correction of something you said

Shape:
1. What I told you.
2. What is right.
3. What changes because of it: which earlier conclusion, number or decision.
4. What does not change.

One sentence of cause is enough. No apology beyond a word, no account of how
the mistake was found.

> A correction to my last message. I said the rule "reuse the old derivative
> only after two accurate steps" had failed. It had not; that run was missing
> one branch of the code. With the branch in place the rule solves all 45
> constructed problems at the lowest cost of any variant. It still loses one of
> the 29 public problems, so it is an option, not the default. The comparison
> table I sent stands except for that one row.

## 4. Bad news

Shape:
1. The news, in the first sentence, without softening.
2. What exactly was tried, and over what range.
3. What this rules out, and what it does not.
4. The options that remain, with your view.

A failure under stated conditions is a result. Report it at the scope at which
it was established, not as a general impossibility and not as a detail.

> The coating does not help on rough substrates. Across 50 thermal cycles the
> coated and uncoated rough samples lost the same area, within measurement
> scatter. This rules out the coating as a general fix; it does not touch the
> result on polished substrates, where delamination fell by about 40%. Two
> routes remain: a primer layer that fills the roughness first, or limiting the
> claim to polished parts. I would try the primer once before narrowing the
> claim, since it costs two days.

## 5. Request for a decision

Use the decision request, not a question buried in a message.

Shape:
1. The decision, as one question that can be answered.
2. Why it is theirs to make: it changes the goal, the scope, or the cost.
3. The options, each with what it leads to.
4. What you recommend, and why.

Give only the background needed to choose. Short option labels; one sentence
per option at most.

> The comparison is done for 12 universities and the pattern is stable. Do you
> want the report on these 12 now, or should I extend to the full list of 26
> first?
>
> - Report on 12 now: ready in about a day; the conclusion rests on the larger
>   research universities only.
> - Extend to 26 first: about three more days; adds the teaching-focused
>   universities, where the rules may differ.
>
> I recommend extending. The teaching-focused group is the one most likely to
> change the conclusion.

## 6. Final account

Sent when the agreed work is done.

Shape:
1. The result, measured against the goal: achieved, partly achieved, or not.
2. The main findings, each with the number or fact that carries it.
3. How they were obtained, in two or three sentences.
4. The limits: what the result does not cover.
5. Where the deliverables are, by their real references.
6. What remains open, only if it matters to the reader's next move.

This is not a history of the work. Leave out the attempts that led nowhere
unless a failed route is itself a finding the reader needs.

> The goal was a general optimizer that beats the strongest existing methods.
> That was achieved in part. On problems where some directions are invisible to
> the first derivative, the new method solves every case and the existing
> methods solve at most one in five. On ordinary problems it matches the best
> existing method and does not beat it.
>
> The method adds one inexpensive probe along the directions the derivative
> cannot see and otherwise behaves exactly as a standard trust-region method;
> on the 121 problems where the probe never fires, its results are identical.
> All comparisons used the same budget of function evaluations on 206 problems.
>
> It has not been tried on a real lens design, because the merit function and
> variable list were not available. The report, the code and the result tables
> are in the deliverables folder.

## 7. Explanation

An explanation has its own method; see [explaining](explaining.md).

## 8. Record for whoever continues

The next researcher may have the goal and selected history without the working
turns behind this contribution. Preserve its substantive argument, results and
conditions, useful failed routes, exact file references, ongoing work and next
responsibility. Define unfamiliar research names where used. Include the
background needed to understand the contribution without repeating the supplied
history or narrowing the original goal to a convenient next task.

Keep the required record fields and their meanings. This is no extra template
or length target: a proof, derivation or unresolved argument needs its substance,
not only an activity summary. The human-facing message can remain brief.

> Not this: "B3 passed stage 2; R-sweep next, see notes."
>
> But this: "The optimizer with the damped step (`solver/damped.py`) converges
> on all 12 problems in `data/problems.csv`; without damping it diverged on the
> 4 ill-conditioned problems. This establishes behavior on these cases, not
> general convergence. Next vary the damping radius from 0.1 to 10 and compare
> iteration counts on the same problems."

## 9. Summary of a source or a discussion

The reader has not read it.

Shape:
1. What it claims or decides, in one or two sentences.
2. What that rests on: the method, the data or the argument, with its key
   numbers.
3. Its limits as the source states them; then yours, marked as yours.
4. What it means for the reader's question.

Keep the source's proportions and terms. Do not walk through it section by
section or add importance it does not claim.
