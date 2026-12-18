# Local Wolfram command and MCP package

This package supplies a real stdio MCP server with `wolfram_status` and
`wolfram_run_file`, plus a standalone command wrapper. It includes no Wolfram
Engine, Mathematica binary, activation key or license. The server uses the Host's
selected research Python, supplied by complete product installations; the actual computation requires a locally
installed and licensed `wolframscript` or `WolframKernel` on that same executor.
An explicit `WOLFRAMSCRIPT` or `WOLFRAM_KERNEL` process setting can select one.
No engine directory, release number or host account is assumed.

After installing the `wolfram` bundle, activate its exact MCP package revision
through the existing Extensions runtime action. Discovery establishes that this
adapter speaks MCP; `wolfram_status` separately reports executable discovery and
leaves license/computation readiness unverified. An absent engine returns an
ordinary tool error on execution. The manifest's `${RESEARCH_PYTHON}` command is
resolved at activation and retained with the package revision. Standalone library
callers must supply their selected interpreter; the adapter does not search for
or install another Python. Explicit custom commands remain supported in a
user-owned package.

Write a `.wl` file in the workspace, then call `wolfram_run_file` with:

```json
{"script":"Sessions/SESSION/workspace/check.wl","output_directory":"Sessions/SESSION/workspace/wolfram","timeout_sec":120}
```

The server reads workspace-relative input and writes a new unique evidence
directory containing stdout, stderr, metadata and the input digest. The response
contains bounded previews plus paths to full output. It forces local execution;
it does not activate a product, log into a cloud account or install a paclet.
State assumptions in the input and interpret results within those assumptions.
The examples preserve symbolic identity and series/limit checks from the old
tool package. A successful command is not by itself a general mathematical proof.

The same runner can be used through shell/job from the current research directory.
`<package-dir>` is the parent directory of this descriptor's `file_path` returned
by `extensions.read`:

```text
python "<package-dir>/scripts/wolfram.py" status
python "<package-dir>/scripts/wolfram.py" run check.wl --output-directory evidence
```

Use the selected research interpreter or an explicitly selected environment.

For these shell commands, relative input/output paths use the current directory;
`--workspace` explicitly selects another root. For long supervised work use `job.start`
with this command and a selected environment. MCP calls have bounded timeouts;
cancellation or stdio closure stops their own running child process tree. This
adapter does not add a persistent job or research loop. Package scripts execute
with the configured user's OS permissions, not a new OS sandbox.

The command syntax follows [WolframScript documentation](https://reference.wolfram.com/language/ref/program/wolframscript.html).
The vendor's [official Local MCP](https://www.wolfram.com/ai/mcp/local/) is a separate
AgentTools integration and is not claimed to be installed by this package.
