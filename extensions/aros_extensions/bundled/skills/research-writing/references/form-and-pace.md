# Form and pace

Use structure to help the reader follow an argument or find information.
Keep the connections between ideas explicit when dividing a text into sections.

## Prose first

Explanation, argument, narrative and the discussion of results are written in
paragraphs. Make the reasoning explicit with the causal and logical relations
between statements, whether in prose or a structured derivation.

Use lists for parallel items or ordered instructions. Use connected prose when
the reader needs the explanation that links one claim to the next.

## When structure earns its place

- **A list** holds parallel items the reader will scan or follow:
  steps in order, requirements, options. Items share one grammatical form.
  Avoid nesting. A row of two-word fragments is not an explanation.
- **A table** compares several things on the same attributes.
- **A heading** is for navigation: a document long enough that the reader will
  jump to a part or come back to it. It says what the section establishes. Two
  levels are often enough. Use further levels when they clarify a substantial
  document; short messages usually need none.
- **Bold** marks the one term being defined or the one warning that must not be
  missed. A page with bold at the start of every paragraph has no emphasis.
- **Nothing decorative**: no emoji, no rule between every section, no
  "Summary" or "Key takeaways" block that repeats the text, no closing offer to
  say more.

## Pace

**Give an idea the room it needs.** A hard step in an argument, a mechanism or
a story may need a long paragraph, or several in a row, that the reader moves
through without interruption. Do not cut it into pieces to look tidy.

**Let length follow content.** A short sentence for the point that must land; a
long one to hold together things that belong together. Paragraphs likewise. A
page on which every paragraph has three sentences of equal weight was written
to a pattern.

**Move at the reader's speed**: quickly over what they know, slowly where it is
hard. Put the example where the difficulty is.

**Hand over from one paragraph to the next.** The end of one raises what the
next answers. Join by content, not by "Additionally" or "Next".

**When the matter is simple, say it and stop.** One clean sentence is better
than half a page of structure. Restraint is also a form.

## One piece, not patches

When revising an editable document, integrate a correction or addition where
it belongs and rewrite the surrounding sentences. Keep a dated correction when
readers need the publication history. Correct an already-sent message explicitly
so readers know which earlier statement changed.
Afterwards reread the surroundings for a transition that no longer follows, a
term renamed in one place only, a summary that no longer matches the body.

Do not assemble a document from working notes or from the answers to separate
questions. Write it through from its point, in one voice.

When editing someone else's text, keep their voice, their terms and their
structure, and change what was asked.

## Pairs

These invented examples illustrate form. Their stated measurements belong to
the example; never invent results when rewriting a real text.

Assume the example study measured 206 problems, 34% fewer function evaluations,
no per-problem slowdown above 3%, and residual agreement to nine digits. Its 14
badly scaled cases showed no saving because derivatives needed frequent renewal.

Before:

> ## Results
> ### Key findings
> - **Speed:** improved significantly
> - **Accuracy:** maintained
> - **Stability:** better in edge cases
> ### Summary
> Overall, the method shows promising results.

After:

> The new solver reaches the same answers in about two thirds of the time. On
> the 206 standard problems it needed 34% fewer function evaluations in total
> and was never more than 3% slower on any one of them; its final residuals
> agree with the reference solver to nine digits. The saving comes from reusing
> the old derivative, so it is largest where derivatives are expensive. It
> disappears on the 14 badly scaled problems, where the old derivative goes
> stale within two steps and has to be recomputed every time.

假设该研究已确认：秩亏时梯度为零仍可能有下降方向；新方法在停止前沿相应方向
额外计算一次函数值，并仅在发现下降时继续。下面只改表达，不补充研究结论。

改前：

> **一、背景**
> - 问题很重要
> - 现有方法不足
>
> **二、方法**
> - 创新点一：增加探测
> - 创新点二：成本低

改后：

> 标准算法在梯度为零的地方停下。雅可比矩阵秩亏时，这样的点不一定是极小点，
> 算法就停在了错误的位置，而且不报错。我们的办法是在停下之前，沿雅可比矩阵
> 看不见的方向再试一步：如果目标函数还能下降，就接着走。这一步只多算一次
> 函数值。
