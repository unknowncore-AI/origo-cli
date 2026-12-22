# Origo CLI

[UnknownCore](https://github.com/unknowncore-AI) · [Linux preview](https://github.com/unknowncore-AI/origo-cli/releases) · [Build from source](#build-from-source)

Give Origo a research question in your terminal. It can search papers, run code, and write results to a local workspace. Leave the terminal while it works and return to the same session later.

## Install

```bash
npm install -g https://github.com/unknowncore-AI/origo-cli/releases/download/v0.1.0-preview.1/origo-cli-linux-x64-terminal.tgz
```

Run `origo` to begin. The first local session sets up Python. To connect to a running service, use `origo --host URL`.

The prebuilt package requires Linux x86-64, glibc 2.35 or later, OpenSSL 3, Bash, `curl`, `tar` and `flock`.

<details>
<summary>Install without Node.js</summary>

The Bash installer places `origo` in `~/.local/bin`.

```bash
dir=$(mktemp -d)
curl -fsSL https://github.com/unknowncore-AI/origo-cli/releases/download/v0.1.0-preview.1/origo-cli-linux-x64-terminal.tgz | tar -xz -C "$dir"
"$dir/package/install.sh"
```

</details>

![A research conversation beside the angular scan in the Results panel, with a follow-up in the editor](examples/terminal.png)

*The Results panel stays open while you draft a follow-up. This local example uses scripted replies and a numerically evaluated angular scan.*

## Start a study

Paste the objective, constraints and deliverables, or type `/goal-file goal.md` to edit a file before submitting. Use Alt+Enter for a new line and Enter to start. On first use, choose a model when prompted.

Type `/` to see commands. Use ↑↓ to choose, Tab to complete and Esc to close. While drafting, press Ctrl+O to add a reference, copy a local file or attach a source selection. Use `/remove N` to drop a numbered attachment. Ctrl+R opens recent studies. Esc returns to the draft. Run `origo -h` from the shell for a short guide or `origo --help` for every command.

To start directly from a file, run

```bash
origo --goal-file goal.md
```

The [optical cloaking example](examples/cloaking.md) asks for an original mechanism that works for objects larger than ten wavelengths at every angle of incidence. It specifies the physical constraints, the calculation that would distinguish the mechanism from prior work, and the manuscript, simulations and technical report to deliver.

A short objective also works directly.

```bash
origo "Derive a bound on broadband cloaking for a passive shell and identify a geometry that approaches it."
```

## Use existing research material

Keep shared datasets and code in place. Use `--reference` for each location.

```bash
origo --goal-file goal.md \
  --reference workspace:///Knowledge/materials/optics \
  --reference /srv/optics/measurements
```

| Material | How the CLI uses it |
| --- | --- |
| Shared files and prior sessions | Use a `workspace:///` URI rooted at the connected workspace. Run `origo capabilities` to see its shared directories. |
| A server path, URL or connected service | `--reference` attaches the location to the opening message. Older services include it in the goal. The execution backend or connector must be able to read it. |
| Knowledge and Universe | `--sources-file` attaches selected objects at their exact versions, including excerpt locations when present. |
| A file or folder on this computer | `--briefing PATH` copies the file or directory contents into the session before research starts. Subdirectories are preserved. The saved goal includes links to the copies. |

With `--host`, a native path in a reference belongs to the execution machine. To transfer a local file to that host, use `--briefing`. A reference alone transfers no bytes.

```bash
origo knowledge query "scattering cancellation" --json > sources.json
origo --goal-file goal.md --sources-file sources.json --briefing ./templates
```

Repeat `--sources-file` to combine selections. Use `--sources-file -` to read a selection from a pipe when the goal comes from a file or argument. Repeat `--briefing` to copy files from different locations. Directories contribute their contents and each destination must be unique.

Only the results in the supplied files are attached. The selection can also come from `origo universe find` or an array of `{ref, scope}` records. Use `origo run --instructions-file methods.md --goal-file goal.md` to supply working instructions separately from the objective.

## Return to a study

```bash
origo status
origo sessions
origo resume
origo resume --pick
```

`status` and `resume` use the newest unarchived session. In the picker, type part of the title, objective or ID, move with ↑ and ↓, and press Enter to open a study. Tab loads older sessions. To select a known study directly, use `origo resume --session ID`. A paused study stays paused when you reconnect.

The header follows the current step and speaker. The study panel keeps the objective, active work, open questions and recent steps in view. At 100 columns or more it sits beside the conversation. On smaller screens it opens over the conversation.

| Key | Action |
| --- | --- |
| F2 · F3 · F4 | Open Study, Files or Results |
| Tab · Esc | Focus the panel or return to the draft |
| Ctrl+B | Hide or reopen the panel |
| ↑ ↓ · Enter | Select and open a directory or preview the first 64 KiB of a text file |
| Backspace · r | Go up a directory or reload the current view |
| PgUp · PgDn · End | Scroll the conversation or return to live updates |
| Ctrl+O | Open commands without clearing the draft |

Type `/` and use Tab to complete a command. Ctrl+P and Ctrl+N recall earlier inputs. For terminal scrollback, use `origo chat --session ID --inline`.

| To inspect | Commands |
| --- | --- |
| Original and current objectives | `/goal` |
| Current activity, steps and limits | `/study`, `/status`, `/steps 5`, `/budget` |
| Questions awaiting your input | `/decisions`, `/answer ID text` |
| Working files and deliverables | `/files`, `/results` |
| Earlier messages | `/history` |

In a [source build](#build-from-source), questions keep their numbers within a session. Type `/decisions` to see the choices. If only one question is open, type `/answer` and press Tab to fill in its number. An optional question lets the study continue. A required decision pauses it until you reply.

You can also reply from another terminal with `origo session answer 2 "use milliseconds" --session "$ID"`. The published preview uses the full question ID shown by `/decisions`. Source builds accept that ID too.

Use `/pause` and `/resume` to control execution. `/exit` detaches. Start a message with `//` to send a literal leading slash.

## Run from a script

For an OpenAI-compatible endpoint, set `BASE_URL`, `MODEL` and `MODEL_API_KEY` in your environment. Save the connection once.

```bash
origo models connect custom --connection lab \
  --base-url "$BASE_URL" --model "$MODEL" --key-env MODEL_API_KEY
```

With multiple connections, add `--connection lab`. Choose one output format for the study. Each command below starts a new session.

```bash
origo run - --jsonl < goal.md
origo --goal-file goal.md --print > conclusion.md
origo run --goal-file goal.md --wait --json
```

`--jsonl` writes a session record with `id` immediately, then one record per event, then a result. Save the last processed `event.seq`. If the connection drops, the CLI prints a command to continue from the last event it wrote. Reconnecting at the last event returns no more events. The result record still describes the current state of the study.

```bash
origo session wait "$ID" --jsonl --after "$SEQ"
```

`--print` writes only the closing text. `--wait --json` writes one summary with the outcome, last step, budget, answer and results directory. Both modes follow scheduled report writing through completion. Source builds separate required `pending_decisions` from optional `open_inquiries`. Use `origo status "$ID" --json` to see why a study paused and `origo session budget "$ID" --max-steps N` to change the total step limit.

`--max-total-tokens` counts usage across runs in the same budget group. If earlier runs used 80,000 tokens, `origo session budget "$ID" --max-total-tokens 100000` leaves 20,000. Without prior usage data to estimate its first request, a new run can exceed that balance. Further requests then wait. The token budget cannot enforce a hard spending cap.

For a shared project, pass `--project-owner OWNER --shared-project PROJECT --model-file model.json`. The model configuration belongs to the project owner.

## Local runtime

The Rust CLI starts a local service on demand. The Rust host handles model calls and code execution. A Python worker coordinates research steps and manages context. Universe indexes research material and formats citations.

Run `origo service status` to locate your workspace. Sessions and settings live in `$XDG_STATE_HOME/origo-cli`, defaulting to `~/.local/state/origo-cli`. Set `ORIGO_DATA_DIR` to use a different directory.

## Update

Run `origo update` to check the published Linux packages, including updates within this preview. If the service is running, let active work finish and run `origo service down` before installing. Sessions and model connections stay in the data directory.

Early builds only compared version numbers. If `origo update` is missing or reports “up to date” but F2–F4 are unavailable in a full-screen session, repeat the [install command](#install) with your original installation method and prefix.

## Build from source

Install a current stable Rust toolchain, a C compiler, `pkg-config` and OpenSSL development headers. From the repository root, run the following commands.

```bash
./install.sh --from-source
~/.local/bin/origo
```

For a reproducible run without an API key, put `origo` on your path and run [the convergence example](examples/convergence.py) with `python3 examples/convergence.py`. It computes RK4 errors locally, then serves scripted replies to a four-step session in a temporary directory. This exercises session execution and retrieval independently of model quality.
