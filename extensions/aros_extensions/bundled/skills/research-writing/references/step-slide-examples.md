# Step page examples

Each block is one complete page. The studies and their numbers are invented
to show the form across kinds of research; a real page uses only the current
Step's recorded facts.

## Step 0: the question and what was agreed

```markdown
# 研究定为：间歇灌溉能否减少稻田甲烷而不减产

## 研究问题
把稻田从持续淹水改成间歇灌溉，甲烷排放能降多少，产量会不会受影响。

## 做了什么
读了课题组三年的田间记录，并和提出问题的老师确认了范围。

## 结果
范围定在本组两块试验田，成果是一份十页以内的分析报告。

## 进展
现有数据够回答排放量的问题；产量只有两年记录，结论会弱一些。

## 下一步
先比较两块田测量排放的方法是否一致，不一致就不能直接比较。
```

## An experiment, with the numbers in a small table

```markdown
# 加入添加剂后，循环 50 次的容量保持率从 78% 升到 91%

## 研究问题
加入添加剂 A 后，这款钠离子电池反复充放电时的容量衰减是否变慢。

## 做了什么
同一批电极、相同电流和温度下，新旧两种电解液配方各循环 50 次。

## 结果
| 配方 | 首次容量 | 50 次后保持 |
| --- | --- | --- |
| 旧配方 | 118 mAh/g | 78% |
| 加添加剂 A | 116 mAh/g | 91% |

首次容量几乎不变，衰减明显变慢。

## 进展
添加剂 A 在室温下有效；这款电池主要在高温下使用，高温还没有做。

## 下一步
在 45 ℃ 下重复同样的比较，决定它能否进入最终配方。
```

## A derivation whose result is a relation

```markdown
# Average visit time grows without bound as one consulting room nears full load

## Question
How long does a patient spend waiting and being seen in one consulting room?

## What was done
We derived the mean for Poisson arrivals and exponential consultation times, with demand below the room's capacity.

## Result
$$W=\frac{1}{\mu-\lambda}$$

Here $\lambda$ is the number of patients arriving per hour and $\mu$ the number one room can see.

## Progress
This relation includes both waiting and consultation; capacity must allow for the intended visit time, not just average demand.

## Next
Ask the clinic what total visit time is acceptable, then compare capacity options against that target.
```

## A proof that covers part of the claim

```markdown
# 归纳法证到了所有奇数 n，偶数情形还缺一步

## 研究问题
这个不等式是否对所有正整数 n 成立。

## 做了什么
对 n 用归纳法，把 n+2 的情形化到 n 的情形。

## 结果
这一步化归对奇数 n 成立；n 为偶数时多出一项，现有的估计压不住它。

## 进展
奇数情形已经证完；偶数情形既没有证明，也没有找到反例。

## 下一步
对偶数 n 单独估计多出的那一项，同时用计算在 100 以内找反例。
```

## Select one contribution from a long working record

Example working record:

- Goal: bring a beam model's first resonance into agreement with a measured 2.90 Hz.
- A build log records compiler changes, file names, a repaired import and 20 saved runs.
- At the same material settings and boundary conditions, halving mesh spacing
  changes the predicted first resonance from 3.18 to 3.17 Hz.
- Other runs report second-mode shapes, stress maxima and solver timing. They do
  not explain the first-resonance discrepancy.
- The research notes assert that material stiffness causes the remaining gap.
  No comparison changing stiffness at a fixed mesh has yet been performed.
- The final handoff selects further mesh refinement before a controlled material
  comparison, with separate instructions for scripts, file formats and plots.

The page selects the unresolved frequency gap and the decision it changes.
Build history, other modes and implementation instructions stay in the record.
The notes' proposed cause remains open because the comparison that would
distinguish it has not been run, so it does not become the title.

```markdown
# A finer mesh does not explain why the predicted resonance is too high

## Question
Does the gap between the simulated 3.18 Hz and the measured 2.90 Hz come from a mesh that is too coarse?

## What was done
We halved the mesh spacing and recomputed the first resonance, changing nothing else.

## Result
The prediction moved only from 3.18 Hz to 3.17 Hz.

## Progress
One refinement does not close the gap; material stiffness is a possible cause, but no run has varied it yet.

## Next
Refine the mesh once more, then compare stiffness values at a fixed mesh to separate the two causes.
```

## Reading and classifying historical sources

```markdown
# 1933 年以后，“国货”广告多谈价格，少谈爱国

## 研究问题
1930–1936 年间，上海报纸广告使用“国货”一词的方式有没有变化。

## 做了什么
通读《申报》这七年带“国货”字样的 240 则广告，按主打理由分类并逐年计数。

## 结果
以爱国为主要理由的广告从六成多降到三成左右，以价格为理由的升到一半。

## 进展
“国货”并非一直用于爱国动员；但只读了一家报纸，还不能说是普遍变化。

## 下一步
用同样的分类读《大公报》同期的广告，看转折是否也在 1933 年前后。
```

## An estimate from observational data

```markdown
# Higher minimum wages did not reduce teen employment in the border counties

## Question
Did the 2019 minimum-wage increase reduce employment among teenagers?

## What was done
We compared 46 pairs of neighbouring counties on opposite sides of a state border, before and after the increase.

## Result
Teen employment changed by −0.3 percentage points relative to the neighbours, with an uncertainty of ±1.1 points.

## Progress
A large job loss is ruled out for these counties; a small one is not, and hours worked have not been examined.

## Next
Repeat the comparison for hours worked, where a cut would not show up in head counts.
```

## A laboratory experiment in biology

```markdown
# 敲除该基因后，斑马鱼心脏的再生明显变慢

## 研究问题
这个基因是否参与斑马鱼心脏损伤后的再生。

## 做了什么
在敲除和未敲除该基因的两组鱼上切除同样大小的心尖，30 天后比较恢复情况。

## 结果
未敲除组 12 条中有 11 条长回完整的心肌，敲除组 12 条中只有 3 条。

## 进展
缺失该基因降低了这种条件下的再生比例；它作用于哪类细胞还不清楚。

## 下一步
只在心肌细胞中敲除该基因，区分这两种可能。
```

## A machine-learning comparison

```markdown
# Synthetic pretraining closes about half of the gap to real data

## Question
Can pretraining on simulated scans make up for having only 200 labelled real ones?

## What was done
We trained the same model three ways: on the 200 real scans, with synthetic pretraining first, and on 2,000 real scans.

## Result
Accuracy on held-out real scans was 71%, 79% and 86% respectively.

## Progress
Synthetic pretraining helps but does not replace real labels; on which kinds of scan it fails is unknown.

## Next
Break the errors down by scanner type to see where the remaining gap sits.
```

## Building a tool the research depends on

```markdown
# The new flow solver reproduces the published benchmark to within 2%

## Question
Can our own flow solver be trusted on a case with a known answer before it is used on the turbine blade?

## What was done
We implemented the solver and ran the standard flat-plate case under the published conditions.

## Result
The computed drag coefficient differs from the published value by 1.8%.

## Progress
Agreement supports this case; separated flow, which the blade has, is not covered by it.

## Next
Run a benchmark with flow separation before starting the blade calculation.
```

## Writing a deliverable

```markdown
# 综述前四节成稿，第五节还缺高龄患者的对照研究

## 研究问题
给临床医生写一篇综述：术后早期下床活动的好处有多大把握。

## 做了什么
按“先说结论、再说把握程度”写完前四节，每节注明所依据研究的数量和质量。

## 结果
住院天数缩短的结论依据最充分；患者感受一节只有三项小规模研究，文中已明说。

## 进展
主体已经可读；“哪些病人不适合”一节缺少高龄患者的对照研究。

## 下一步
再找高龄患者的研究；仍不足就把这一节写成“尚不清楚的问题”。
```

## The same Step written badly, then well

Not a page:

```text
# 梯度口径对比：FD vs AD 终端精度与成本

FD(h=1e-6) 与 AD 在 12 维问题上对比：终端 f=3.2e-7 vs 1.1e-9，nfev 2140 vs 190，
成本差 11 倍；FD 落入盆地 B2（x*=[0.98, 0.97, …]），参考值偏差 2.1e-3。先修计数再判定。
```

It lists symbols and values the reader cannot interpret, and never says what
was compared, what the difference means or what follows. The page for the
same Step:

```markdown
# 用差分近似导数时，算法停在了另一个解上

## 研究问题
导数用哪种方式计算，会不会影响两种优化算法的比较。

## 做了什么
同一例题、同一起点，分别用差分近似和自动微分提供导数，各运行一次。

## 结果
两次运行停在不同的解上；差分那次的解更差，目标函数调用次数约为另一次的 11 倍。

## 进展
此前两种算法的比较不能直接用，因为它们的导数来源并不一样。

## 下一步
统一用自动微分，从多个起点重新比较，把“收敛慢”和“找到不同的解”分开。
```
