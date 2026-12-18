---
name: research-operations
description: Run research programs across Windows, Linux and macOS, reuse available software and environments, continue long jobs and retain reusable methods. Use for script execution, file processing, dependency setup and operational failures during research.
descriptions:
  zh-CN: "在 Windows、Linux 与 macOS 上运行研究程序，复用已有软件与环境，接续长时间任务并保留可复用的方法。"
---

# Research operations

Use the existing file, execution and extension tools to carry a research action
through to its result. Start with the program and inputs needed for that action;
inspect the environment when a path, dependency or execution condition is unknown.

## Choose the actual execution environment

- Use a known working executable or an already selected `environment_ref` directly.
  When one is missing, `job(action="environments")` lists registered versions and
  points to `software/catalog.json` and `env/discovered.json` under
  `file_locations.system`. Read the relevant entries, not the entire inventory.
  These discoveries describe candidate installations; check the program, import
  or small operation needed by the research when its readiness is unknown.
  If a known installation is absent from these views, inspect its actual path or
  configuration before concluding it must be downloaded.
- The application's Python may not have a `python` alias in `PATH`. Read
  `runtime/research-python.json` under `file_locations.system` for its executable
  and command. Reuse its standard library for ordinary file and data operations.
- Select `backend_id` from `job(action="backends")` when execution location matters.
  Use the backend's platform and paths, which can differ from the browser's machine.
  Consult `job(action="resources")` for a computation needing a particular allocation.
- Reuse an installation that meets the task's version, library and execution
  requirements. A native solver or compiler can stay at its original path;
  repeated use can be described by a `toolchain` with its absolute `root`,
  relative `executables` and `path_entries`. Keep writable caches in the task's
  environment scope.
- If an existing Python base is suitable but needs extra packages, use
  `base_python` with `shared_base={id,lock_path}` to prepare a private extension
  over that versioned base. `base_python` alone creates an independent venv and
  does not inherit the selected base's packages. Choose a separate environment
  when the required versions or native libraries conflict with the base.
- When something is missing, continue the research by preparing, downloading,
  installing or connecting the required capability through the available tools.
  Reuse suitable local downloads, package caches and configured remote resources.
  For Python dependencies or an installed toolchain, prepare with
  `job(action="environment_prepare", preparation=...)`; get the current request
  shape through `job(action="help")`. Follow the same execution with `collect` or
  `output`, then register its returned `environment_file` with
  `job(action="environment_register", environment_file=...)`. The program reads the
  saved configuration. Reuse the returned exact `environment_ref` for subsequent
  work. Keep task dependencies out of the running application's own environment.
  Refresh discovery after relevant installations change, using
  `job(action="environments", refresh=true)`.

Reuse the successful environment and connection for later work; revisit its
readiness when the installation, task requirements or execution host changes.
Keep shared software in place and add the task-specific configuration,
dependencies and writable state needed for this work.

## Use files and explicit arguments

Use the tool names exposed in this Run. The default short file tools are `list`,
`read`, `write`, `edit`, `search` and `files`; older catalogs may expose
`list_files`, `read_file`, `write_file` and `edit_file`. Use these for ordinary
listing, bounded reads and precise edits. Continue a listing with `next_cursor`
and a text read with the returned byte `next_offset`. Search the relevant paths
before loading large bodies; read the actual source range needed for the work.

File-tool paths and `cwd` resolve from the current research directory. Programs
receive ordinary OS paths relative to their `cwd`, or native paths from the
selected installation. Use the supplied `file_locations` for shared resources.

`shell` and `job(action="start")` take `command` as an argv array. Put each argument
in its own string, including paths containing spaces or non-ASCII characters;
do not add shell quotes around those strings. Pipes, redirects and wildcards
require an explicitly selected shell. Use a discovered Bash or PowerShell only
when its syntax or platform operations are needed; this Skill installs neither.

For a multi-step operation, write a UTF-8 script in the current working area and
run the interpreter with that script's path. Keep computation in the script,
parameters in argv and substantial results in files. This avoids nested command
escaping and makes the action reusable. For example, after writing
`scripts/analyze.py`, replace the executable placeholder with the discovered
Python path:

```json
{
  "command": ["<actual-python-executable>", "-X", "utf8", "scripts/analyze.py", "--input", "data/measurements.csv"],
  "cwd": "."
}
```

In Python, use `pathlib.Path`, explicit `encoding="utf-8"` for text and
`newline=""` with the CSV module. Retain a source's actual encoding when converting
existing data. For PowerShell scripts use the selected executable with `-File`;
Windows PowerShell 5.1 needs a UTF-8 BOM for non-ASCII script text, unlike modern
PowerShell. Resolve an encoding mismatch at the reader or writer that owns it.

## Continue long work using its receipt

Use `shell` for short actions and `job(action="start", command=[...], cwd=...)`
for long computations or builds. Attach the chosen `environment_ref` and relevant
resource request to the execution. Save the returned `execution_id`.

- `status` reports that execution's state. `output` pages `stdout` or `stderr`
  using `offset` and the returned `next_offset`.
- `wait` waits for a bounded interval; an unfinished wait does not cancel the
  computation. Continue independent research and collect the same execution later.
- `collect` returns the terminal result and artifact references. Read the exit
  status, relevant diagnostics and actual output files before using its conclusion.
- When needed, `extend` adjusts the existing job's total deadline; `cancel`
  requests its termination. A missing response or uncertain termination calls for
  inspecting the same receipt, not starting another copy of the computation.

On failure, use the reported error and retained output to locate the actual
missing executable, dependency, invalid input or program defect. Correct that
cause and retain usable intermediate outputs. The existing execution record
remains the source for what already ran.

## Keep useful work reusable

Keep experiments, scripts and data in the assigned working area; return concise
results with their actual file locations. Preserve the input/version, invocation,
environment and limitations needed to run a useful method again.

When a method warrants reuse, prepare a small Skill package containing `SKILL.md`
and its useful scripts or resources. Use `extensions(action="catalog", kind="skill",
query=...)` to find an existing home first. A Main agent can install a prepared
package with `extensions(action="install", kind="skill", name=...,
source_path=...)`. Packages already under `System/skills/<name>` can be registered with
`adopt`; publish later local edits with `checkpoint` and the current
`expected_revision`. These actions retain versions and complete package contents.
An agent with a restricted working area returns its package and method to Main
for installation. Keep ordinary one-off scripts local until there is a reusable
method to preserve.
