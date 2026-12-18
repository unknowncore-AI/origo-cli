# Rewrites

Before-and-after pairs. Each shows one kind of repair. All numbers are invented
teaching examples, not project results. The repairs are choices to understand,
not phrases to paste. Where a revision adds detail, the supplied facts below
provide it. Improve the wording without inventing a result, cause or comparison.

## Private names and bare numbers

Supplied facts: `nlb` means 24 bounded, nearly degenerate problems. The old
method solved 19 and the new one solves all 24. On these problems the largest
objective gap is 3.9e-11 for the new method and 3.9e-16 for the reference method.
The other problem groups have unchanged results.

Before: "The dual-arm sweep closed: `nlb` 19/24 → 24/24, other arms unchanged,
max gap 3.9e-11 vs 3.9e-16."

After: "The method now solves all 24 of the bounded, nearly degenerate problems;
before, it solved 19. Nothing changed on the other problems. Its largest
objective gap on these cases is 100,000 times the reference method's."

What changed: every code became the thing it stands for; each number got what
it measures and what it is compared with; the numbers the reader cannot use
were dropped.

中文：

已知事实：原来能解的 201 道题结果未变，另外 5 道现在也能解出，共 206 道。

改前：“弱门全量裁决通过，两百零一道双臂逐位一致，剩余五道通过，证据已落盘。”

改后：“加了新步骤之后，原来能解的 201 道题结果未变；另外 5 道现在也能解出了，
206 道题全部解出。”

## Order: the result first

Supplied facts: 31 problems were compared. The three methods differ on 7;
on the other 24 their evaluation counts differ by at most 3. Two reference
values were corrected before the comparison.

Before: "I first reran the baseline, then noticed the reference values were
inconsistent, so I rebuilt two of them, and after that the comparison showed
that the three methods differ on only seven problems."

After: "The three methods differ on only 7 of the 31 problems; on the rest they
agree within a few evaluations. Two reference values had to be corrected before
this comparison could be trusted."

## Claims about quality

已知事实：计算进程独立于界面运行；重新打开界面会读取原任务的状态和结果。

Before: "本方案构建了全面、严谨、顶级的多层闭环体系，确保系统实现质的飞跃。"

After: "界面退出后，计算仍由后台进程继续执行；重新打开界面时，读取同一个任务的
状态和结果。"

Supplied facts: on five datasets, relative error reductions against the
comparison method range from 4% to 11%.

Before: "We conducted a rigorous and comprehensive evaluation that robustly
demonstrates the superiority of our approach."

After: "On all five datasets the method's error is lower than the comparison
method's, by 4% to 11%."

The revision replaces the adjective with the fact that would justify it. If no
such fact exists, the sentence goes.

## Phrases that carry nothing

Supplied facts: changing each layer to read only the two layers below it
reduced memory traffic and shortened the measured runtime.

Before: "It is worth noting that, in essence, the key insight here is not
merely about speed but fundamentally about how information flows."

After: "The method is faster because each layer reads only the two layers below
it."

已知事实：一个系统用一条记录表示一个人，另一个用一条记录表示一次就诊。
改变文件格式不能决定同一个人的多次就诊应如何关联。

Before: "值得注意的是，本质上这并不是一个简单的工程问题，而是一个范式层面的问题。"

After: "换一种数据格式解决不了这个问题：两个系统对“一条记录”的定义不同。"

## Scope of a result

已知事实：只测量了一组数据，准确率从 70% 升至 75%。

Before: "结果从 70% 提高到 75%，提高了 5%，充分证明方法具有普适优势。"

After: "这组数据上的准确率从 70% 升至 75%，提高了 5 个百分点。其他数据上的表现
还没有测量。"

English: "Accuracy rose from 70% to 75% on this dataset, a gain of five
percentage points. Other datasets have not been measured."

The second sentence is needed because the first version claimed more than was
done. Do not add it mechanically when the scope is already clear.

## The actor does the action

Stiff: "In order to facilitate the realization of an enhancement in
reproducibility, the utilization of a shared environment is recommended."

Direct: "Use the same environment to reproduce the calculation."

For a paper, state what happened: "We repeated the calculation in the same
software environment." A recommendation and a reported experiment are different
sentences.

Chinese: "复现这次计算时，使用同一个软件环境。" Not a word-for-word rendering
such as "为了促进可复现性的实现进行环境的利用".

## Stacked hedges

Supplied facts: six runs differed in temperature and humidity; the measured
effect increased with temperature. The runs did not separate the two causes.

Before: "This may potentially suggest that the effect could, to some extent, be
related to temperature."

After: "The effect grows with temperature in all six runs. Whether temperature
causes it is not yet known; the runs also differed in humidity."

One statement of what was seen, one statement of what is unknown and why.

## A mechanism instead of a label

Weak: "混叠本质上是欠采样导致的频谱折叠，应满足奈奎斯特采样定理。"

Better: "采样只保留某些时刻的数值。两条不同的连续曲线如果在这些时刻经过同样的
点，计算机收到的数据就完全相同，无法分辨原来是哪一条。所以要先限制信号的最高
频率，再选足够高的采样率；这个现象叫混叠。"

For a specialist, go straight to the sampling relation. For a learner, show the
two curves and the shared points first.

## Progress without machinery

已知事实：已在代码中分离界面和计算进程；安装后的持续运行尚未观察。

Weak: "已完成全链路审计、哈希一致性核验、阶段性闭环与报告归档。"

Useful: "断线的原因找到了：关闭窗口时后台进程也被结束。两者已经分开；还要在
安装版上确认关窗后任务能跑完。"

Weak: "Completed Step 4 handoff; Agent3 Execute scheduled; artifacts synced."

Useful: nothing. None of this changes what the reader knows about the research,
so no message is sent.

## A quick question

Supplied facts: the fit uses the 32 calibrated samples out of 40; including
the other 8 changes the slope by less than 1%.

Question: "Quick one: does the fit use all 40 samples?"

Before: "Good question, and it touches something real. Let me unpack it.
There are three things to consider here: ..."

After: "No, only the 32 calibrated ones. It makes little difference: with the
other 8 included, the slope changes by less than 1%."

已知事实：量化噪声比热噪声低 20 dB；换成 16 位，信噪比的变化不到 0.1 dB。

问：“顺便问一句，换成 16 位的 ADC 结果会变吗？简单说就行。”

改前：“这是个很关键的问题。先说结论：要分情况讨论。**量化噪声**：……
**热噪声**：……所以一句话：……”

改后：“基本不变。现在限制信噪比的是热噪声，量化噪声比它低 20 dB；换成 16 位，
信噪比的变化不到 0.1 dB。”

## Correct the inference, not the person

已知事实：关闭窗口时，当前程序会结束它创建的计算进程。

Question: "换成 Rust，断线问题是不是就全部解决了？"

Response: "不会。断线是因为关窗时后台进程一起被结束了，换语言不改变这一点。
要做的是让计算进程独立于界面，并在重连后找回同一个任务；Rust 能做到，现在的
代码也能做到。"

## One genre is not another

An ordinary reply can be two sentences. A proof may need pages. A book chapter
needs a progression of ideas; a story needs character, scene and rhythm. Plain
writing does not mean short sentences everywhere, casual language, or removing
technical terms, qualifications and detail the subject needs.
