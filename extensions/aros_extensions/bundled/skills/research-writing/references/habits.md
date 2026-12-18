# Habits to drop

Fluent text can be full of sentences that give the reader nothing: they stage
a point, inflate it, or borrow weight for it. The classes below are defined by
what a sentence does, not by its words. Changing the words and keeping the
move ("not X but Y" into "Y, rather than X"; 不是……而是…… into 是……而非……)
leaves the habit in place. The repair is the same every time: find the
specific thing the sentence was reaching for and say it; if there is none,
delete the sentence.

All examples are invented. When repairing a real text, change no number, name,
condition, quotation or attribution.

## Staging the point

**A contrast with a claim nobody made.** *not X but Y*; *not just X, also Y*;
*X rather than Y*; *This does not mean X. It means Y.*; 不是……而是……、
不仅……更……、并非……而是……、与其说……不如说……、看似……实则……。

- Supplied facts: moving the cache out of the worker loop cut peak memory by
  40%. Before: "This is not just a caching change; it is a shift in how the service
  thinks about memory." After: "Moving the cache out of the worker loop cut
  peak memory by 40%."
- 已知事实：排序从查询时移到写入时，查询时间从 80 毫秒降到 12 毫秒。
  改前：“这次改动不只是提速，更是一次架构理念的升级。” 改后：“这次改动把排序从
  查询时挪到了写入时，查询时间从 80 毫秒降到 12 毫秒。”

A contrast stays when the reader is likely to believe X, when an earlier text
said X, or when both halves carry a fact ("the error fell on dense problems
and did not change on sparse ones").

**A run-up.** The sentence announces the point, praises the question or
performs frankness before saying anything: *Here's the thing*, *Let's dive
in*, *Good question*, *Honestly*, *The key insight is*, *Simply put*;
先说结论、重点来了、你问到了关键、老实说、简单来说、一句话总结。 Start with the
point.

**An opponent invented to be corrected.** *Many people think …*, *You might
expect …, but*, *I'm not saying X*; 很多人以为……其实……、有人可能会说……。 Keep it
only when the reader, or a source you name, holds that view.

**A closing line that restates or elevates.** *That is the real win.* *And
that changes everything.* 这才是真正的分水岭。说到底，……。 Also a row of
fragments: *No bloat. No guesswork. Just speed.* 没有冗余。没有妥协。只有速度。
End on the last fact or consequence.

## Inflating

**A tail that asserts importance.** *…, highlighting its role*; *…,
underscoring the shift*; *…, paving the way for future work*; ……，为后续工作
奠定了坚实基础；……，具有重要意义；……，标志着……。 Give the consequence that is
known, or stop at the fact.

- Supplied fact: the two runs agree to four digits. Before: "The second run
  reproduced the first, underscoring the robustness of
  the pipeline." After: "The second run reproduced the first to four digits."

**A grand verb where "is" or "has" would do.** *serves as*, *stands as a
testament to*, *boasts*, *plays a key role in*; 充当了……的角色、构成了……的基石、
起到了……的作用、扮演着重要角色。

- 改前：“该模块充当了数据进出的枢纽角色。” 改后：“所有数据都从这个模块进出。”

**Depth by assertion.** *at its core*, *the real question is*,
*fundamentally*; 本质上、归根结底、真正的问题在于、底层逻辑是。 Say the
mechanism.

**Padding to a pattern.** Three items because three sounds complete, when the
content has two or four. Pairs of near-synonyms: "clear and transparent",
系统而全面。 *From X to Y* (从……到……) joining things that lie on no common
scale: "from code style to research taste".

## Borrowing weight

**Unnamed authority.** *Studies show*, *experts agree*, *it is widely
recognized*; 研究表明、学界普遍认为、业内人士指出。 Name the study, the number
or the person, or make the statement your own and give the reason.

**A link asserted and never described.** *is closely associated with*, *is
tied to*, *plays into*; 与……密切相关、离不开……、在……中发挥作用。 Describe the
relation actually established: an observed association, a dependency or a
demonstrated mechanism. Do not turn an association into a causal claim.

**Ritual caution.** *It is important to note that*, *results may vary*,
*further research is needed* by reflex; 需要说明的是、需要指出的是、仍需进一步
研究、仅供参考。 A limit belongs next to the statement it limits, once, with
what is unknown and why.

## Talking about the text, or to the reader

**Narrating the document.** *This section discusses*, *As mentioned above*,
*The table below compares*, a first sentence that repeats its heading;
下面从三个方面展开、如前所述、本节将介绍。 Do the thing; do not announce it.

**Residue of a chat assistant.** A greeting, praise for the question, an offer
of more service, a sign-off: *Great question!*, *I hope this helps*, *Would
you like me to …?*, *Let me know if …*; 这是个好问题、希望对你有帮助、要不要我
顺手帮你……、如果需要，我还可以……。 A real choice for the person goes into a
decision request; the rest goes.

## Marks doing the work of sentences

A dash as the all-purpose connector (—, ——), several to a paragraph: use the
comma, colon, parentheses or new sentence that the relation calls for. Arrows
and slashes in place of a sentence: "heat → expansion → crack", "and/or".
Quotation marks around ordinary words for emphasis. Bold at the head of every
item. [Form and pace](form-and-pace.md) covers lists, headings and bold.

## Shop talk

Verbs and nouns of the working session applied to results: *nail down*, *lock
in*, *land*, *surface* as a verb, *end to end*; 收窄、坐实、兜住、打通、拉齐、
全链路。 Say what was done to what, and what came of it.

## Repair, and when to leave alone

Rewrite the paragraph around its point. Patching single phrases produces the
next variant of the same habit. Where a sentence was generic, put in the
specific detail if you have it; if you do not, write the simpler sentence.

Do not flatten the text while cleaning it. An opinion, an aside, a joke in an
essay, and a short emphatic sentence that carries a new fact all stay; a book
or an essay needs a voice.

Leave alone: quotations and titles; the terms of the subject; the person's own
draft beyond what they asked to change; the conventions of a field, such as
the passive in a methods section or a required safety notice. In research
records and plans for whoever continues the work, explicit conditions, cases
and exact identifiers are content and stay.
