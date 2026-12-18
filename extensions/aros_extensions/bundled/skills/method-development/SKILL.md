---
name: method-development
description: Turn a recurring research or engineering difficulty into a reusable method, Skill or integration; revise an existing method after concrete feedback. Use when a successful approach should transfer to future tasks, or an existing Skill repeatedly misguides work, not for every one-off script.
descriptions:
  zh-CN: "把反复出现的研究或工程难题沉淀为可复用的方法、Skill 或集成，并根据具体反馈修订已有方法。"
---

# Method development

Identify the missing knowledge or capability from an actual task. A method is worth
retaining when it supplies a non-obvious decision, a working interaction, a reusable
resource, or information about this environment that a new agent would otherwise
have to rediscover. Do not package ordinary model knowledge merely to populate a
catalog. A capability may deserve preparation before its first use if it requires
an account, maintained dependency, persistent state or device the model cannot
create by writing code.

Search the installed catalog for a method to improve before creating an overlapping
variant. Keep general guidance in a short SKILL.md with specific triggers; retain
examples, applicable environments and domain detail in referenced files. Add code
where it removes recurring work or gives a stable operation. Keep task-specific
paths and parameters with their conditions, not as universal defaults; reference
configured connections rather than copying credentials into methods.

Extract why the approach worked, when it applies, and what changes the choice. Keep
useful failures and unresolved conditions with the relevant method, not as a global
prohibition. User corrections can improve expression immediately; one local success
does not establish a universal research policy.

Try the revised method on the original kind of task and a meaningfully different
case when transfer is uncertain. Judge the actual explanation, computation or file
it produces, not whether it repeats preferred phrases. Choose the amount of work
from the changed behavior; a wording correction does not require a new experiment.

## Retain it through the existing extension owner

Use `extensions(action="catalog", kind="skill", query=...)` to find a home and its
current guide. Follow the returned package reference and entrypoint: a plugin's Skill
stays inside that plugin. Prepare a new package in the research workspace and use
`install`; use `adopt` for an unregistered working package or `checkpoint` to publish
edits. The catalog's `base_revision` is the installed version to pass as
`expected_revision`. A read's `ref` and `run_ref` identify selected content, not
necessarily that installed head. Consult the tool schema for arguments and
`research-operations` for execution details. A worker without the required write
scope returns its contribution to Main through the existing task result.

Describe the change and its applicable conditions. New Runs select the current
package at first read; an existing Run retains its selected package, including
references and scripts. An explicit read can use another revision without changing
that default or prior context. Task-specific findings remain with their research;
long-term understanding belongs to existing memory and Universe mechanisms. Retain
a Skill when it gives a reusable way of working, without making it mandatory for
unrelated tasks.
