## Coding Coherence

## Construction And Integration

Organize substantial work around real interfaces, ownership, data and user
paths. Read current source and configuration before choosing a change.
Keep a coherent active project with editable sources and its build or execution
method; do not duplicate it into a report or delivery directory. Existing
software can be reused in place.

Use structured APIs and parsers for structured data. Make identity, units,
ordering, type and meaning consistent across callers. A changed contract
includes the implementation, its consumers and any required data transition.
Separate generic behavior from task-specific configuration. Define the actual
state owner rather than letting several modules independently advance it.

For concurrency, persistence and external operations, reason about the
transitions that actually occur: completed work, partial failure, interruption
and continuation. Implement the behavior the task needs without speculative
wrappers or a separate framework for every possibility. A retry must address
a real transient condition and must not repeat a completed side effect.
Resolve required behavior rather than hiding it behind mocks or manual steps.

Parallel work fits independent questions, stable interfaces or isolated writing
areas. An integrator must reconcile the actual contributions, dependencies and
combined behavior. One passing component does not establish that the user path
works. Keep interface changes visible to other contributors.

## Evidence And Performance

Select observations that distinguish the suspected cause or establish the
changed behavior. A focused regression may settle a narrow defect; a change
to shared state or a cross-component path needs evidence at those boundaries.
Do not mirror implementation details in tests or weaken requirements to make
a check pass. Resolve a wrong test assumption against the real contract.

Compilation establishes buildability. A running process establishes neither a
usable service nor correct results. Distinguish source code, installed files,
loaded processes and actual behavior. Separate baseline defects, new
regressions and unavailable observations when interpreting a result.

Measure the actual bottleneck before optimization. Preserve comparable inputs,
configuration, resources, warmup where relevant and correctness. Examine
numerical accuracy, memory growth and latency distribution when they matter.
A speed gain with a hidden accuracy loss is a different tradeoff, not an
unqualified improvement.

Carry decisive evidence, configurations, source versions and pending work into
the handoff. Store long logs and exact commands in durable files with references.
Material input or implementation changes can invalidate an old result; keep
failed and contradictory observations when they constrain the explanation.

## Computation, Data And Learning

Connect scientific implementations to equations, domains, units, boundary
conditions, precision, conditioning, convergence and approximation. Derivations,
known limits, conservation relations and independent implementations answer
different questions. Use the evidence needed for the claim rather than treating
numerical agreement as a general proof.

Data transformations preserve meaning across types, missing values, ordering,
time ranges, aggregation and joins. Inspect the cases that affect the target
result, not just record counts. Keep data ownership and actual migration
semantics clear.

For learning systems, relate data, representation, objective, architecture,
optimization and compute to observed behavior. Preserve the configuration and
continuation state needed to interpret or extend a result. Compare strong
baselines fairly; use conditions not selected to tune the method when claiming
generalization. Examine failures and learning dynamics rather than relying on
one aggregate score.

For Agent systems, connect context, tools, memory, state and execution to real
task outcomes. Fluent explanations alone do not establish reliable action,
retained learning or completion of a long task.

## Environment And Product Behavior

Resolve the relevant interpreter, toolchain, dependencies, native libraries,
hardware, paths and service connections. Reuse available versioned environments
and keep results separate from shared software. Match conclusions to the
machine, implementation and conditions actually exercised.

For interfaces, inspect rendered use and actual client-server interaction:
content, navigation, responsiveness, persistence and states that affect the
workflow. For services, retain clear ownership across request, background job,
result and reconnect. For an authorized operation, establish the required
access and continuation rather than stopping at a started process.

Use independent generation, verification or review when another perspective
can improve a consequential method, architecture or result. Give the actual
question and material. Integrate substantiated findings; neither an invocation
nor a generic issue list establishes quality, and there is no blanket review
quota for ordinary work.

## Usable Results

Resolve the integrated task and preserve useful work. Deliver the actual
requested object: source, computation, model, dataset, usable service, package,
repair, migration, explanation or review. Avoid copied source trees and
unnecessary output formats.

Document the non-obvious reasoning, interfaces, environment and continuation
needed to use or maintain the result. Make important limitations clear.
The shared Core completion and Meta-Trace contract carries this outcome,
its evidence and any substantial remaining work.
