<h1 align="center">
  <img src="examples/qiushi-engine-cli.svg" alt="Qiushi Engine CLI · From AI-assisted research to AI-led scientific discovery · Linux preview" width="100%">
</h1>

<p align="center">
  <a href="#install">Install</a> &nbsp;·&nbsp;
  <a href="#start-a-study">First study</a> &nbsp;·&nbsp;
  <a href="#run-from-a-script">Automation</a> &nbsp;·&nbsp;
  <a href="https://github.com/unknowncore-AI/qiushi-engine-cli/releases">Releases</a> &nbsp;·&nbsp;
  <a href="https://unknowncore.com">UnknownCore</a>
</p>

**Qiushi Engine CLI** is the terminal interface to UnknownCore’s autonomous research system. We are building it for the hardest problems in science, where the next experiment depends on what the last one revealed.

You set the objective and the constraints. Qiushi Engine can study the literature, derive competing predictions, run calculations and revise its approach when the results disagree. A study keeps running after you disconnect. Return to inspect the work, question a result or change the direction of the investigation.

## Install

```bash
npm install -g https://github.com/unknowncore-AI/qiushi-engine-cli/releases/download/v0.1.0-preview.1/origo-cli-linux-x64-qiushi.tgz
origo
```

The command is `origo`. Choose a model when prompted. The first local session sets up Python. To connect to an existing service, run `origo --host URL`.

The Linux x86-64 package requires glibc 2.35 or later, OpenSSL 3, Bash, `curl`, `tar` and `flock`. You can also [build from source](#build-from-source).

<details>
<summary>Install without Node.js</summary>

The Bash installer places `origo` in `~/.local/bin`.

```bash
dir=$(mktemp -d)
curl -fsSL https://github.com/unknowncore-AI/qiushi-engine-cli/releases/download/v0.1.0-preview.1/origo-cli-linux-x64-qiushi.tgz | tar -xz -C "$dir"
"$dir/package/install.sh"
```

</details>

## Start a study

Describe the question, the constraints and the result you need. Paste a full brief into the editor, use **Alt+Enter** for a new line and press **Enter** to start. To review a file before submitting, type `/goal-file goal.md`.

The [optical cloaking brief](examples/cloaking.md) asks for a mechanism that works from every direction for objects larger than ten wavelengths. A central difficulty is detecting narrow scattering peaks between sampled angles.

![A study of angular sampling with the conversation on the left, a computed table in Results on the right and a follow-up question in the editor](examples/terminal.png)

*Press F4 to inspect results while drafting a follow-up. In this example, shifting a 10° grid by 5° changes the sampled peak from zero to one. The conversation uses scripted replies. [Reproduce the calculation](examples/angular_scan.py).*

To start directly from the shell, pass a brief or a quoted objective.

```bash
origo --goal-file goal.md
```

```bash
origo "Derive a bound on broadband cloaking for a passive shell and identify a geometry that approaches it."
```

Type `/` for commands, use ↑ and ↓ to choose, **Tab** to complete and **Esc** to return to the draft. From the shell, `origo -h` gives a short guide and `origo --help` lists every command.

### Use existing research material

Keep shared datasets and code in place. Reference each location the service can read, or copy local files into the session.

```bash
origo --goal-file goal.md \
  --reference workspace:///Knowledge/materials/optics \
  --reference /srv/optics/measurements \
  --briefing ./templates
```

| Material | How to include it |
| --- | --- |
| Shared directories and prior sessions | Pass a `workspace:///` URI to `--reference`. Run `origo capabilities` to list shared directories. |
| Server path, URL or connected service | Use `--reference` to attach the location to the opening message. Older services include it in the goal. |
| Knowledge and Universe | Use `--sources-file` for selected objects at their exact versions, including excerpt locations when available. |
| Files on this computer | Use `--briefing PATH` to copy a file or a directory’s contents before the study starts. The saved goal links to the copies. |

With `--host`, a path in a reference belongs to the execution machine. A reference transfers no bytes. In the editor, **Ctrl+O** adds material and `/remove N` drops a numbered attachment.

<details>
<summary>Combine source selections, folders and working instructions</summary>

```bash
origo knowledge query "scattering cancellation" --json > sources.json
origo run --goal-file goal.md --instructions-file methods.md \
  --sources-file sources.json --briefing ./templates
```

Only the selected results are attached. Selections can also come from `origo universe find` or an array of `{ref, scope}` records. Repeat `--sources-file` to combine selections. Use `--sources-file -` to read from a pipe when the goal comes from a file or argument.

Repeat `--briefing` to copy files from several locations. Directories contribute their contents, preserving subdirectories. Each destination must be unique.

</details>

## Return to a study

```bash
origo status
origo sessions
origo resume
origo resume --pick
```

`status` and `resume` use the newest unarchived session. To find an earlier study, press **Ctrl+R** on the welcome screen or run `origo resume --pick`. Search by title, objective or ID, then press **Enter**. **Tab** loads older sessions. For a known ID, use `origo resume --session ID`.

`/exit` detaches from the session. Use `/pause` and `/resume` to control the research itself. Reconnecting to a paused study leaves it paused.

| In the session | Action |
| --- | --- |
| **F2** · **F3** · **F4** | View the study, browse files or inspect results |
| **Tab** · **Esc** | Focus the panel or return to the draft |
| **Ctrl+B** | Hide or reopen the panel |
| **↑** **↓** · **Enter** | Select a directory or preview the first 64 KiB of a text file |
| **Backspace** · **r** | Go up a directory or refresh the view |
| **PgUp** · **PgDn** · **End** | Scroll the conversation or return to live updates |
| **Ctrl+O** | Open commands without clearing the draft |

The study panel keeps the objective, active work, open questions and recent steps in view. At 100 columns or more it sits beside the conversation. In narrower terminals it opens over the conversation.

<details>
<summary>Inspect progress and answer questions</summary>

| What you need | Commands |
| --- | --- |
| Original and current objectives | `/goal` |
| Activity, steps and limits | `/study`, `/status`, `/steps 5`, `/budget` |
| Questions awaiting your input | `/decisions`, `/answer ID text` |
| Working files and deliverables | `/files`, `/results` |
| Earlier messages | `/history` |

Questions keep their numbers within a session. When a single question is open, type `/answer` and press **Tab** to fill in its number. A required decision pauses the study until you reply. Optional questions leave it running.

Reply from another terminal with `origo session answer 2 "use milliseconds" --session "$ID"`. Full question IDs from earlier versions still work.

**Ctrl+P** and **Ctrl+N** recall earlier inputs. Start a message with `//` to send a literal leading slash. For terminal scrollback, use `origo chat --session ID --inline`.

</details>

## Run from a script

For an OpenAI-compatible endpoint, set `BASE_URL`, `MODEL` and `MODEL_API_KEY` in your environment. Save the connection once.

```bash
origo models connect custom --connection lab \
  --base-url "$BASE_URL" --model "$MODEL" --key-env MODEL_API_KEY
```

If you have several connections, add `--connection lab`. Choose one command per study.

| Output | Command |
| --- | --- |
| Live event stream | `origo run - --jsonl < goal.md` |
| Closing text | `origo --goal-file goal.md --print > conclusion.md` |
| Outcome, last step, budget, answer and results directory | `origo run --goal-file goal.md --wait --json` |

`--jsonl` writes a session record with its `id`, one record per event and a final result. Save the last processed `event.seq`. After a disconnect, continue from that point without starting a second study.

```bash
origo session wait "$ID" --jsonl --after "$SEQ"
```

<details>
<summary>Session state, budgets and shared projects</summary>

The CLI prints a continuation command if the connection drops. When there are no newer events, the result record still describes the current state.

`--print` and `--wait --json` follow scheduled report writing through completion. The JSON summary separates required `pending_decisions` from optional `open_inquiries`. Use `origo status "$ID" --json` to see why a study paused and `origo session budget "$ID" --max-steps N` to change its step limit.

`--max-total-tokens` counts usage across runs in the same budget group. If earlier runs used 80,000 tokens, `origo session budget "$ID" --max-total-tokens 100000` leaves 20,000. A first request can exceed this balance when there is no prior usage data. Further requests then wait. The token budget cannot enforce a hard spending cap.

For a shared project, pass `--project-owner OWNER --shared-project PROJECT --model-file model.json`. The model configuration belongs to the project owner.

</details>

## Local runtime

The Rust CLI starts a local service on demand. The Rust host handles model calls and code execution. A Python worker coordinates research steps and manages context. Universe indexes research material and formats citations.

Run `origo service status` to locate your workspace. Sessions and settings live in `$XDG_STATE_HOME/origo-cli`, defaulting to `~/.local/state/origo-cli`. Set `ORIGO_DATA_DIR` to use a different directory.

### Update

Run `origo update` to check for published Linux packages, including updates within this preview. If the service is running, let active work finish and run `origo service down` before installing. Sessions and model connections stay in the data directory.

For a custom installation, run `PREFIX=/path/to/prefix origo update` with the original prefix. If an early build has no updater or `origo session answer --help` lacks `--session`, repeat the [install command](#install) using the same method and prefix.

### Build from source

Install a current stable Rust toolchain, a C compiler, `pkg-config` and OpenSSL development headers. From the repository root, run

```bash
./install.sh --from-source
~/.local/bin/origo
```

To try a complete session without an API key, put `origo` on your path and run [`python3 examples/convergence.py`](examples/convergence.py). It computes RK4 errors locally and serves scripted replies to a four-step study in a temporary directory.

## Research with Qiushi Engine

**Experimental optics** · [End-to-end autonomous scientific discovery on a real optical platform](https://arxiv.org/abs/2604.27092)<br>
After reproducing a transmission matrix experiment, Qiushi Engine proposed a bilinear optical interaction and tested it on a free-space optical bench.

**Discrete geometry** · [Large-Scale Autonomous Discovery of Kissing Number Constructions](https://arxiv.org/abs/2609.35051)<br>
How many identical spheres can touch a central sphere of the same size? The authors report constructions that improve the lower bound in 19 dimensions, with independently checkable proofs and data.

[UnknownCore](https://unknowncore.com) · [Engine architecture](https://unknowncore.com/en/results/) · [Research projects](https://unknowncore.com/en/results/applications/) · [News](https://unknowncore.com/en/news/)
