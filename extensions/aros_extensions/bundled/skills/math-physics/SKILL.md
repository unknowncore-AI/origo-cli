---
name: math-physics
description: Choose and use symbolic, exact, graph, SAT/SMT, formal-proof and numerical tools for mathematical and physical research. Retain assumptions, inputs, certificates and limits of each result.
descriptions:
  zh-CN: "为数学与物理研究选择并使用符号、精确、图、SAT/SMT、形式证明与数值工具，并保留每个结果的假设、输入、凭证与适用范围。"
---

# Mathematics and physics tools

Start from the claim, model, counterexample or experiment. Use `job` with
`action=environments` and `action=backends` to discover actual prepared execution
versions, then pass the selected `environment_ref` to `shell` or `job.start`.
Programs run with an explicit argv and cwd. Installation of this Skill supplies
methods and examples, not the listed scientific binaries or libraries.

Use the active Session workspace for scripts, proofs, data, figures and notes.
File tools and programs resolve relative paths from the current research directory.
Use the actual paths reported by the tools from the selected native cwd. `job.start` owns
background execution, receipts, cancellation and resource requests.

Use `scientific-python` when Python environment preparation is needed, `lean-proof`
for its Lean commands, or `wolfram` for the optional Wolfram command/MCP package.
Discover the relevant guide through `extensions` when it is not already available
in the current context. Locate its scripts beside the returned guide `file_path`.
Libraries such as Sage, CAPD, FEniCSx/PETSc/SLEPc, Arb and geometry solvers require
an appropriate prepared environment. Record its exact reference with results;
availability in a package list does not demonstrate a scientific computation.

## Evidence Status

Keep the status of each result clear:

- intuition;
- example or plot;
- numerical evidence;
- symbolic check;
- SMT or randomized counterexample search;
- proof sketch;
- rigorous proof;
- formal Lean proof.

Computation can support or refute a claim. It is not a proof unless the statement and assumptions are actually proved, machine-checked, or reduced to a proof artifact that is independently checked by the appropriate verifier.

## Formal Proof: Lean 4 + Mathlib

Use Lean when the statement is precise enough to formalize: stable theorem-like claims, algebraic identities, definitions, finite/discrete arguments, and clean formal structure. The `lean-proof` Skill supplies compiler commands; the notes below remain a concise orientation.

Toolchain:

- Lean + matching Mathlib in the version-locked shared proof project;
- `lake` build tool;
- `elan` version manager;
- cached Mathlib `.olean` files through the shared proof project.

Save Lean sources in `proofs/` below the active Session workspace. Use the
`lean-proof` commands with the selected project and actual source path. When
calling `lake env lean` directly, run in that Lean project and supply the
source's native path; a user-root-relative `Sessions/...` path applies only
when the command cwd is the user root.

Rules:

- Use `lake env lean`, not bare `lean`. Bare `lean` can route through the wrong toolchain and hang.
- Set `LEAN_PROJECT` to the selected prepared Lean project, or pass `--project` to the bundled Lean commands. No host variable is injected automatically.
- If no Lean project is prepared, retain the proof source and select or prepare an environment with the needed Mathlib version.
- First `import Mathlib` can take several seconds; use a background job for longer compilations.
- Put project declarations in a meaningful Lean namespace to avoid Mathlib name collisions.

Two useful file styles:

- Mathlib-backed file: starts with `import Mathlib`. Rich namespace and tactics, slower first run.
- Kernel-only file: no `import`. Fast for tiny checks, but limited. For bijection in kernel mode, write `Function.Injective f ∧ Function.Surjective f` rather than `Function.Bijective f`.

To identify the selected compiler:

```bash
cd "$LEAN_PROJECT" && lake env lean --version
```

## SMT, Finite Search, And Tests

Use SMT and tests for finite constraints, bounded counterexamples, satisfiability, randomized tests, property tests, and combinatorial checks.

Candidate tools, depending on the selected environment, include:

- `z3` command and Python API;
- `cvc5` command and Python API;
- SAT solvers: `minisat`, `cryptominisat5`, `cadical`, `kissat`;
- proof artifact checkers: `drat-trim`, `lrat-check`;
- `pytest`;
- `hypothesis`;
- `pysat`;
- `ortools`.

For SMT-LIB with symbols such as `>` or `<`, write a `.smt2` file first and run `cvc5 path/to/file.smt2`. Do not paste long SMT-LIB programs directly into shell strings.

For z3 BitVec tests, make the expected satisfiability clear. A satisfiable or unsatisfiable result is only a failure if it contradicts the intended constraint.

SAT solvers often use exit code `10` for SAT and `20` for UNSAT. Treat those as solver semantics, not shell failures. For serious finite impossibility claims, save the CNF, solver output, proof artifact, checker command, and checker output under the session workspace.

For long or repeated SAT/SMT experiments, write a small driver under `workspace/scripts/` and store every generated instance and result under `workspace/data/`. Do not let a solver status become a theorem unless the reduction from the mathematical claim to the finite instance is itself explained or checked.

## Graph Theory, Combinatorics, And Finite Structures

Use these tools for graph generation, canonical labeling, isomorphism reduction, clique/search problems, planar graph families, finite counterexample search, and bounded conjecture testing.

Command-line tools:

- nauty/traces family: `geng`, `showg`, `countg`, `dreadnaut`, `labelg`, `shortg`, `planarg`, and related `nauty-*` commands;
- `plantri` and `fullgen` for planar triangulations, cubic planar graphs, quadrangulations, and related planar families;
- `bliss` for graph automorphism/canonical labeling workflows;
- `cliquer` for maximum clique and clique enumeration in DIMACS graphs;
- Graphviz `dot` for diagrams;
- `parallel` for controlled batches.

Python libraries:

- `networkx`;
- `igraph`.

Use these tools for exact finite-structure generation, canonicalization, isomorphism reduction, property checking, visualization, and reproducible combinatorial experiments. Save generated objects, parameters, and verifier outputs in the session workspace when they support a mathematical claim. Do not treat bounded search as a full theorem unless a finite reduction is proved or independently checked.

## Symbolic, Exact, And Algebraic Computation

Use these for algebra, calculus checks, exact arithmetic, number theory, finite groups, polynomial ideals, Groebner bases, and small exact examples.

Python libraries:

- `sympy`
- `mpmath`
- `gmpy2`
- `flint` / python-flint, including Arb-backed ball arithmetic exposed by python-flint where available.

Command-line tools:

- `maxima`
- `gp` / PARI/GP
- `gap`
- `Singular`
- `primesieve`
- `qepcad`

Known-good command forms:

```bash
printf 'factor(x^5 - 1);\nquit();\n' | maxima --very-quiet
```

```bash
printf 'prime(100)\neulerphi(100)\n\\q\n' | gp -q
```

```bash
gap -q -c 'Print(GAPInfo.Version,"\n"); QUIT;'
```

```bash
printf 'ring r=0,(x,y),dp; ideal I=x2-y; print(I); quit;\n' | Singular -q
```

Avoid assuming `gp -c` or `Singular -e` works. Prefer stdin commands.

Use `primesieve` for fast prime enumeration and prime counting checks. Use `gp` / PARI/GP for deeper number-theoretic calculations. When installed in the selected Python environment, `cypari2` can be used as follows: `from cypari2 import Pari; pari = Pari()` for Python workflows that need PARI objects directly.

Use `qepcad` for real-algebraic quantifier elimination experiments when the formula is small enough to be useful. Save the formula, assumptions, and output; QEPCAD is most useful when the real-algebraic statement has been reduced to a small, explicit formula.

Use CGAL C++ for exact geometric predicates and checked geometry workflows: orientation, containment, segment intersection, polygon logic, rational-coordinate constructions, and geometric counterexample verification. Compile small C++ checkers in the session workspace. Do not claim a continuous-geometry theorem or counterexample from floating-point optimization alone; record exact coordinates, interval bounds, or checked QEPCAD/CGAL output whenever possible.

If the selected toolchain supplies MPFI headers and libraries, use them for small interval-arithmetic C checkers. For interval or ball arithmetic inside Python, prefer python-flint/Arb and clearly record precision, radius/error bounds, and any conversion from floating-point data.

### Native FLINT and Arb

For C/C++ checkers, use the chosen toolchain's compiler and its recorded include/library paths. `pkg-config --cflags --libs flint` can report a configured FLINT installation. Keep source and generated programs in the Session workspace. Missing headers or commands mean that environment needs preparation; this package does not install them.

## Batch, Logs, And Data Management

Request `resources.cpu_cores` for the whole calculation, then divide
the CPU reservation in the execution receipt among worker processes and their internal threads. For example,
four workers using two BLAS threads each need a budget of eight, not four workers
each inheriting eight threads. Command-local settings override library defaults.
JAX/XLA can create pools from CPU affinity rather than BLAS settings: when using
multiple JAX processes, select each worker's CPUs with `taskset` (or
`os.sched_setaffinity` before importing JAX), from `os.sched_getaffinity(0)`.
Do not guess CPU indices or change an already running experiment's settings.

Useful optional utility tools include:

- `tmux` for persistent terminal sessions when humans explicitly need one;
- `parallel` for controlled parallel batches;
- `sqlite3` for structured experiment records;
- `jq` for JSON manifest and result inspection;
- `rg` / ripgrep for fast source, log, and output search;
- Graphviz `dot` for diagrams.

For long searches, save command lines, parameters, random seeds, versions, outputs, and verification status under the session workspace. Avoid uncontrolled background jobs inside ordinary Agent Steps; use bounded batches, explicit output files, and resumable scripts.

## Numerical Analysis, Optimization, And GPU Work

Use these for numerical sanity checks, ODE/PDE prototypes, optimization, parameter sweeps, convergence tests, differentiable experiments, and simulation-backed intuition.

Candidate libraries (verify in the selected environment) include:

- `numpy`
- `scipy`
- `numba`
- `jax`
- `torch`
- `cvxpy`
- `casadi`

Use the GPU when it materially helps. Check GPU state first:

```bash
nvidia-smi
python -c "import torch; print(torch.cuda.is_available(), torch.cuda.device_count())"
```

Do not monopolize GPUs without a research reason. Save scripts, parameters, outputs, and result summaries under the session workspace.

## Physics And Simulation

Use the appropriate domain tool when the model needs it:

- quantum: `qutip`, `qiskit`, `qiskit_aer`, `cirq`, `pennylane`;
- PDE and fields: `fipy`, `skfem`, `scipy`, `jax`, `torch`;
- materials and crystals: `ase`, `pymatgen`, `spglib`;
- relativity-oriented work: `einsteinpy`;
- data and geometry helpers: `matplotlib`, `h5py`, `xarray`, `meshio`, `pyvista`.

Minimal Qiskit simulator pattern: build a `QuantumCircuit`, then run it with `qiskit_aer.AerSimulator`.

## Research Assets

Save useful work relative to the assigned research directory:

- proof statements, assumptions, failed attempts, and open questions in `notes/`;
- Lean files in `proofs/`;
- Python/shell/test scripts in `scripts/`;
- generated data in `data/`;
- plots and diagrams in `figures/`.

Prefer small reproducible checks over long verbal confidence.
