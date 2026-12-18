# Chinese prose

For text written in Chinese. [Prose](prose.md) and
[habits to drop](habits.md) apply as well; this page covers what is particular
to Chinese. The examples are invented. Rewrites use only the supplied facts;
clearer wording must not add measurements, conditions or causal claims.

## 基本几条

- **用动词，不用“进行、开展、予以、加以”加名词。** “对数据进行了分析”改成
  “分析了数据”。
- **拆开长定语。** “一种基于残差曲率的用于处理秩亏方向的低成本探测方法”改成
  “一种探测方法：它用残差的曲率处理秩亏方向，成本很低。”
- **主语要出现。** 连续几句没有主语，读者不知道是谁做的、什么变了。
- **不用成串的四字词和口号**：“系统梳理、深入剖析、全面提升”。写具体做了什么、
  结果是多少。
- **连接词说明关系**：因为、所以、但是、例如。少用“此外、另外、与此同时”。
- **需要时在术语首次出现处给出英文原词**；同一个术语全文一种译法。
- **数字用阿拉伯数字**，带单位和比较对象：“从 41 秒降到 29 秒”。

已知材料：五类秩亏问题中，新方法全部收敛到极小点；所比较的现有算法最多解出
五分之一。方法沿雅可比矩阵的零空间增加一次探测，处理梯度为零却非极小值的点。

改前：

> 本文针对非线性最小二乘问题，开展了系统深入的研究，提出了一种创新性方法，
> 进行了大量实验验证，取得了显著效果。

改后：

> 标准的最小二乘算法在梯度为零处停止。雅可比矩阵秩亏时，梯度为零的点不一定是
> 极小点，算法会停在错误的位置。本文沿雅可比矩阵看不见的方向增加一次探测，在
> 五类秩亏问题上全部收敛到极小点，现有算法最多解出五分之一。

## Punctuation

Chinese text takes full-width marks: ，。；：？！“”（）《》、 Half-width marks
belong inside formulas, code, numbers and passages in Latin script. A Chinese
sentence is not written with English commas. 顿号 separates parallel words.
破折号 marks a real break in thought and seldom appears twice in a paragraph.

## Where the comma goes

A comma does not normally separate a short subject from its predicate.

- 改前：“明天几点出发，已经定了。” 改后：“明天几点出发已经定了。”
- 改前：“这个参数，决定了收敛速度。” 改后：“这个参数决定收敛速度。”

End the sentence when the thought ends. A run of clauses joined only by commas
leaves the reader to find the joints.

- 改前：“我们先在小样本上试了一遍，结果不稳定，换了随机种子，还是不稳定，于是
  怀疑是学习率的问题，调小之后好了。”
- 改后：“小样本上的结果不稳定，换随机种子也一样。我们怀疑学习率太大；调小之后，
  结果稳定了。”

## Whole sentences

In explanation and narrative, a sentence says who does what, and the next one
says why or what follows. A row of clipped commands with no subject and no
connecting words reads as a note to oneself.

- 改前：“先选系统，再选方向和过程。求单个物体的速度，用动能定理。”
- 改后：“解这类题，先确定研究对象是哪个物体或哪几个物体，再规定正方向，选定要
  研究的那一段过程。如果只求一个物体的末速度，用动能定理最直接，因为它不涉及
  中间的加速度。”

The numbered steps of a procedure may stay imperative.

Keep the small words that carry the relations: 的、了、在、把、因为、所以、
如果、就。 Dropping them, or putting arrows and brackets where a sentence
should be, saves a few characters and costs the reader the logic. Spend the
words where the matter is hard; a sentence that passes over the central
difficulty in six characters has skipped the explanation.

## “还” and its relatives

“还得看……”“还要……才行”“仍需结合……”“也要视情况而定” add nothing when they leave
the dependency unnamed. Say what the answer depends on, and which way.

- 已知要求：正文要交给合作者继续编辑，排版稿要供其他人阅读。
- 改前：“用哪种文件格式，还得根据具体情况来决定。”
- 改后：“给合作者可编辑的正文，给其他读者保留排版的 PDF。”

Writing 依然要 or 仍需 for 还得 keeps the same empty sentence.

## Balanced pairs for their own sake

“A 如何，B 则如何”“……的是 A，……的却是 B”“如果 A，那么 B；如果 C，则 D” fit a
comparison that has a fact on each side. Used for rhythm, with one side made up
to balance the other, they are padding. The same holds for 不是……而是…… and
its relatives in [habits to drop](habits.md).

- 已知事实：只测了大模型，在这组题上的正确率是 91%。
- 改前：“小模型看重速度，大模型则看重效果。”
- 改后：“大模型在这组题上的正确率是 91%；小模型还没有测。”

## Coined compounds

Do not weld nouns into a new term to sound exact: 认知负载溢出点、多维协同
机制、价值闭环、能力跃迁窗口。 Say in ordinary words what happens. A new term
earns its place when it will be used again; define it where it first appears.

- 已知事实：录入、清洗、入库现在共用一张字段表，字段的修改会在三处生效。
- 改前：“该方案构建了数据治理的全链路协同机制。”
- 改后：“录入、清洗、入库三步现在共用一张字段表，改一个字段不必再改三处。”

## Translated-sounding Chinese

- 被 by reflex：“该方法被广泛地使用” 改为 “这种方法用得很广”。
- 作为、基于、通过……来、对于……而言 stacked at the head of a sentence：
  “作为一种基于注意力机制的模型，它通过权重来实现对输入的加权” 改为
  “这个模型用注意力给输入加权”。
- A chain of 的, or an abstract noun in 性、化、度 as the subject：
  “模型可解释性的提升的实现” 改为 “让模型更容易解释”。
- 之一、在……的情况下、当……的时候 by reflex：“在样本量较小的情况下” 改为
  “样本少时”。
- English words where Chinese has one：“这个 case 的 performance 不够 robust”
  改为 “这个例子上的结果不稳”。 Keep an established English term, with its
  Chinese at first use.

## Register

Write as a good Chinese author in the field writes for a reader they respect:
plain written Chinese that could be read aloud. No slogans in four-character
strings, no marketing talk (干货、保姆级、避坑、炸裂), no chat fillers (哈、呢、
咱们) in a report. Address the reader as 你 or 您, as they address you, and
keep to it.
