---
name: lean-proof
description: Compile Lean proofs in a selected Mathlib project and inspect the assumptions of named declarations. Use for formalizing mathematical results and resolving proof errors.
descriptions:
  zh-CN: "在选定的 Mathlib 项目中编译 Lean 证明，并查看指定声明所依赖的假设。用于数学结果的形式化与证明错误的排查。"
---

# Lean proofs

Use an explicitly prepared Lean/Lake/Mathlib environment. This package installs
no compiler or Mathlib. The script uses `lake env lean` from the project selected
by `--project` (or an explicitly supplied `LEAN_PROJECT`). Both
`lakefile.toml` and `lakefile.lean` are accepted. `--workspace` selects the root for
proof and certificate paths; its default is the command's cwd, not the package's
installation directory. Pass the selected `environment_ref` through shell/job.

Keep the current research directory. In these examples, `<skill-dir>` is the
parent directory of this guide's `file_path` returned by `extensions.read`:

```text
python -B "<skill-dir>/scripts/lean_probe" --project PROJECT
python -B "<skill-dir>/scripts/lean_check" proofs/Result.lean --project PROJECT
python -B "<skill-dir>/scripts/lean_audit" proofs/Result.lean --project PROJECT \
  --declaration Namespace.theoremName --statement "Claim and assumptions"
```

Choose the command for the current question; they are not consecutive required
stages. `lean_probe` compiles a small Mathlib example when preparing an environment.
`lean_check` returns compiler results and identifies source-local `sorry`/`admit`
and axioms. Exploratory options allow those incomplete sources in its report.
`lean_audit` compiles in a fresh process,
records `#print axioms` for a named declaration and writes a certificate with the
source digest, compiler version and project-lock digests. It records transitive
axioms; its accepted field does not automatically enforce a whitelist of imported
axioms. Inspect those assumptions, especially `sorryAx` or custom imported axioms.

Use ordinary `lake env lean` while developing a proof, including incomplete
drafts. The report commands are available when a result needs a retained record.
Compilation validates the formal declaration under its recorded assumptions.
Correspondence to the intended mathematical statement, novelty and significance
require scientific review. Preserve the natural-language claim, proof source,
certificate and explanation. Leave prepared toolchains and shared Mathlib intact;
source, temporary checking files and certificates remain in the selected workspace.
