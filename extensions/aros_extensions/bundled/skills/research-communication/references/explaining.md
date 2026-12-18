# Explaining

An explanation succeeds when the reader could now work the next case alone. It
fails when the reader can repeat the vocabulary and predict nothing.

## The moves

**Find where the reader stands.** What do they already know that touches this?
Start there. An explanation that begins at your own starting point teaches only
people who already agree with you.

**Fix the one question.** "Why does averaging reduce noise?" is a question.
"Noise" is a topic. Write the question down; everything that does not help
answer it comes out.

**Show a case before the rule.** Take one small, specific situation with real
quantities and work it through. State the general rule after the reader has
seen it happen once. The rule then names something they already understand.

**One new idea per step.** Each step may use only what the reader had before
it. When a step needs two new ideas, it is two steps.

**Name things late.** Introduce the idea first and its technical name second:
"...two different curves that pass through the same sample points. This is
called aliasing." A name given before the idea is a word to memorize.

**Say what would be different.** "If the errors all pointed the same way,
averaging would not help at all." The counterfactual shows what the claim
depends on.

**Vary the case.** Change one condition and show what stays and what moves.
This is how the reader learns which features of the example mattered.

**Mark the analogy and its edge.** "Think of it as water in pipes; the picture
fails for alternating current, where..." An unmarked analogy is taken as the
mechanism.

**Keep the simplification honest.** Say when a statement is a first
approximation and what the fuller statement would add. Do not say something
false to make it easy.

**End on what the reader can now do.** A prediction they can make, a mistake
they can now avoid, the next question that has become askable. Not a recap.

## A worked case

Question from an engineer: "Why does averaging 100 readings make the error 10
times smaller, and not 100 times?"

> Take a simple example: each reading has an independent error of either +1 or
> -1 unit, equally likely. Add two readings: half the time the errors add to
> +2 or -2; half the time they cancel. Their squared sum is therefore 4 half
> the time and 0 otherwise. Its average is 2, whose square root is about 1.4.
> This root-mean-square error describes the spread over repeated sums.
>
> Keep adding readings and the same thing continues: each new error is as
> likely to undo the running total as to extend it. The total error grows, but
> only like the square root of the number of readings: about 10 after 100
> readings, not 100.
>
> The average divides the total by the number of readings. The sum of the true
> values grows 100-fold and so does the divisor, so the true value comes through
> unchanged. The error grew only 10-fold and is divided by 100, so it shrinks to
> a tenth.
>
> The same square-root rule holds for independent errors with zero mean and
> the same finite variance. If the instrument reads 0.3 too high every time, that 0.3
> is in every reading and in the average too; averaging does nothing to it.
> So averaging removes scatter and leaves bias. To find a bias you need a
> second instrument or a known reference, not more readings.

What the explanation does: it starts with two readings, a case small enough to
see; it reaches the square root by continuing the same picture, without a
formula; it states the condition by showing the case where the claim fails; it
ends on a distinction the reader can use.

## 中文的一个例子

问题：“为什么模型在训练数据上越来越准，在新数据上反而变差？”

> 设想只有 10 个数据点，大致落在一条直线附近，各自有一点偏差。用一条直线去
> 拟合，会和每个点都差一点。换成一条弯来弯去的曲线，可以把 10 个点全部穿过，
> 在这 10 个点上误差是零。
>
> 现在来第 11 个点。它仍然在那条直线附近。直线对它的预测差不多对；那条曲线
> 为了穿过前 10 个点，在点与点之间甩得很远，对第 11 个点的预测可能差出一大截。
>
> 曲线学到的不只是“这些点大致成一条直线”，还学到了每个点各自的偏差。偏差是
> 偶然的，下一批数据里不会重现。模型越灵活、训练越久，记住的偶然成分越多：
> 训练数据上的误差一直降，新数据上的误差先降后升。这个现象叫过拟合。
>
> 增加来自同一分布的数据，往往能减轻这个问题，但不能保证两条误差曲线重合。
> 还要看模型的灵活程度、噪声和训练方式；如果新数据的规律变了，增加旧数据
> 也未必有帮助。

## Explanations worth studying

Read them for how they are built. Do not imitate their surface.

- **Feynman, _The Feynman Lectures on Physics_.** The first chapter picks the
  single statement that carries the most information about the physical world
  and then makes it visible by enlarging a drop of water step by step. Many
  chapters begin with a physical situation and reach the formula afterwards. He
  says plainly what is not understood.
- **Feynman, _QED: The Strange Theory of Light and Matter_.** He replaces the
  mathematics with an equivalent picture of small arrows that a general reader
  can add by hand, and tells the reader exactly what has been left out. The
  simplification is real physics, not a story about physics.
- **Shannon, "A Mathematical Theory of Communication" (1948).** The opening
  states the whole problem in a sentence and fixes it with one diagram of the
  system. The paper then takes up the parts of that diagram in turn.
- **Watson and Crick, "A Structure for Deoxyribose Nucleic Acid" (1953).** One
  page: what is proposed, why the earlier proposals do not work, the structure,
  and its consequence in one restrained sentence. Nothing about the effort it
  took.
- **Polya, _How to Solve It_.** Method taught as a short list of questions to
  ask oneself, each shown at work on a problem.
- **Strogatz, _Nonlinear Dynamics and Chaos_.** Each idea arrives through a
  drawing and a simple system before the general theory.

What they share: the reader is assumed intelligent and uninformed; the subject
is shown before it is named; nothing is said to impress.
