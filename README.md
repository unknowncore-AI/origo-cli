# Origo CLI

[UnknownCore](https://github.com/unknowncore-AI) · [Linux preview](https://github.com/unknowncore-AI/origo-cli/releases) · [Build from source](#build-from-source)

Give Origo a research question in your terminal. It can search papers, run code, and write results to a local workspace. Leave the terminal while it works and return to the same session later.

## Install

```bash
npm install -g https://github.com/unknowncore-AI/origo-cli/releases/download/v0.1.0-preview.1/origo-linux-x64.tgz
```

The package includes the Linux binaries and sets up Python on first use. To install without Node.js, use Bash.

```bash
curl -fsSL https://raw.githubusercontent.com/unknowncore-AI/origo-cli/main/install.sh | bash
```

The prebuilt package runs on Linux x86-64 with glibc 2.35 or later and OpenSSL 3. Both methods use Bash, `curl`, `tar` and `flock`. The Bash installer places `origo` in `~/.local/bin`.

## Start a study

Run `origo` and paste your research goal. Press Alt+Enter to add a line and Enter to submit. On first use, select a model when prompted. For a longer study, put the primary objective, constraints, methods and deliverables in a Markdown file.

```bash
origo --goal-file goal.md
```

The [optical cloaking example](examples/cloaking.md) asks for an original mechanism that works for objects larger than ten wavelengths at every angle of incidence. It specifies the physical constraints, the calculation that would distinguish the mechanism from prior work, and the manuscript, simulations and technical report to deliver.

A short objective also works directly.

```bash
origo "Derive a bound on broadband cloaking for a passive shell and identify a geometry that approaches it."
```

## Use existing research material

Keep shared datasets and code in place. Add their locations to the goal or pass `--reference` for each one.

```bash
origo --goal-file goal.md \
  --reference workspace:///Knowledge/materials/optics \
  --reference /srv/optics/measurements
```

| Material | How the CLI uses it |
| --- | --- |
| Shared files and prior sessions | Use a `workspace:///` URI rooted at the connected workspace. Run `origo capabilities` to see its shared directories. |
| A server path, URL or connected service | `--reference` adds the location to the initial goal. The execution backend or connector must be able to read it. |
| Knowledge and Universe | `--sources-file` attaches selected objects at their exact versions, including excerpt locations when present. |
| A file or folder on this computer | `--briefing PATH` copies the file or directory contents into the session before research starts. It preserves subdirectories. |

With `--host`, a native path in a reference belongs to the execution machine. To transfer a local file to that host, use `--briefing`. A reference alone transfers no bytes.

```bash
origo knowledge query "scattering cancellation" --json > sources.json
origo --goal-file goal.md --sources-file sources.json --briefing ./templates
```

Only the results in the supplied file are attached. The selection can also come from `origo universe find` or an array of `{ref, scope}` records. Use `origo run --instructions-file methods.md --goal-file goal.md` to supply working instructions separately from the objective.

## Return to a study

```bash
origo status
origo sessions
origo resume
```

`status` and `resume` use the newest unarchived session. Choose another with `origo status ID` or `origo resume --session ID`. In chat, use `/pause` and `/resume` to control execution. Use `/exit` to detach. Reopening a paused session leaves it paused.

## Run from a script

For an OpenAI-compatible endpoint, set `BASE_URL`, `MODEL` and `MODEL_API_KEY` in your environment. Save the connection once.

```bash
origo models connect custom --connection lab \
  --base-url "$BASE_URL" --model "$MODEL" --key-env MODEL_API_KEY
origo run - --connection lab --wait --json < goal.md
```

`--wait` follows the work through any scheduled report. It returns zero on completion and a nonzero status when work stops or needs attention. JSON includes the session ID, outcome, budget and results directory.

To continue waiting after a disconnect, use `origo session wait ID --json`. To change the total step limit, use `origo session budget ID --max-steps N`.

## Local runtime

The Rust CLI starts a local service on demand. The Rust host handles model calls and code execution. A Python worker coordinates research steps and manages context. Universe indexes research material and formats citations.

Run `origo service status` to locate your workspace. Sessions and settings live in `$XDG_STATE_HOME/origo-cli`, defaulting to `~/.local/state/origo-cli`. Set `ORIGO_DATA_DIR` to use a different directory.

## Update

Run `origo update` to update the installed runtime. If the service is in use, let active work finish, run `origo service down` and repeat the update. Your sessions and model connections stay in the data directory.

## Build from source

Install a current stable Rust toolchain, a C compiler, `pkg-config` and OpenSSL development headers.

```bash
git clone https://github.com/unknowncore-AI/origo-cli.git
cd origo-cli
./install.sh --from-source
~/.local/bin/origo
```

For a reproducible run without an API key, put `origo` on your path and run [the convergence example](examples/convergence.py) with `python3 examples/convergence.py`. It computes RK4 errors locally, then serves scripted replies to a four-step session in a temporary directory. This exercises session execution and retrieval independently of model quality.
