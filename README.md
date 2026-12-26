<p align="center"><strong>From AI-assisted research to AI-led scientific discovery.</strong></p>

<p align="center">
  <img src="examples/cloaking.png" alt="Qiushi Engine CLI. An interactive calculation shows rays bending around a six-wavelength cylinder. Two shells give the same scattering width with different material requirements." width="100%">
</p>

<p align="center">
  <a href="#install">Install</a> &nbsp;·&nbsp;
  <a href="#explore-the-cloak">Cloaking study</a> &nbsp;·&nbsp;
  <a href="#start-a-study">First study</a> &nbsp;·&nbsp;
  <a href="#local-runtime">Storage and access</a> &nbsp;·&nbsp;
  <a href="#run-from-a-script">Automation</a> &nbsp;·&nbsp;
  <a href="#research-and-press">Research</a> &nbsp;·&nbsp;
  <a href="https://github.com/unknowncore-AI/qiushi-engine-cli/releases">Releases</a>
</p>

**Give Qiushi Engine CLI a research objective, directly or through another agent.** It leads the investigation, develops hypotheses, designs and runs experiments, and decides what to try next as the evidence changes.

## Install

```bash
npm install -g https://github.com/unknowncore-AI/qiushi-engine-cli/releases/download/v0.1.0-preview.1/qiushi-engine-cli-linux-x64-cloaking.tgz
qiushi
```

Choose a model when prompted, or run `qiushi demo` to explore the example above without an API key. The first local session sets up Python. To connect to an existing service, run `qiushi --host URL`.

The Linux x86-64 package requires glibc 2.35 or later, OpenSSL 3, Bash, `curl`, `tar` and `flock`. You can also [build from source](#build-from-source).

<details>
<summary>Install without Node.js</summary>

The Bash installer places `qiushi` in `~/.local/bin`.

```bash
dir=$(mktemp -d)
curl -fsSL https://github.com/unknowncore-AI/qiushi-engine-cli/releases/download/v0.1.0-preview.1/qiushi-engine-cli-linux-x64-cloaking.tgz | tar -xz -C "$dir"
"$dir/package/install.sh"
```

</details>

## Explore the cloak

**Can two cloaks scatter exactly the same amount of light yet require very different materials?** Run the calculation in your terminal.

```bash
qiushi demo
```

The conducting cylinder is six wavelengths across. In this ideal two-dimensional model, both shells reduce its scattering width from **12.841λ to 0.656λ**. The power map cuts peak azimuthal permeability by a factor of ten, but it pushes the electric permittivity ten times closer to zero at the inner wall.

Press **Space** to change the shell while keeping the same ray or field sample selected. Use **1–4** to switch between rays, total field, scattered field and angular scattering. **↑ ↓** move through samples, **[ ]** select a column, **g** opens the full research objective and **q** exits.

The [numerical solver](examples/cloaking.py) runs locally. See the [derivation and assumptions](examples/cloaking-notes.md) for the ideal material model and the limits of the calculation.

## Start a study

**Discover a new physical principle for cloaking objects larger than five wavelengths.** The [full objective](examples/cloaking.md) calls for a survey, a derivation, numerical predictions, a two-column manuscript with supplemental material and a self-contained Chinese report. The calculation above gives the investigation a starting point.

Save the objective and the computed data to a new directory, then start autonomous research with a connected model.

```bash
qiushi demo --save study
qiushi --goal-file study/cloaking.md --briefing study/baseline
```

You can edit the brief before launch and add your LaTeX templates with `--briefing ./templates`. For your own study, run `qiushi` and paste the objective. **Alt+Enter** adds a line and **Enter** submits. Use `/goal-file goal.md` to read a file into the editor.

Type `/` for commands, use ↑ and ↓ to choose, **Tab** to complete and **Esc** to return to the draft. From the shell, `qiushi -h` gives a short guide and `qiushi --help` lists every command.

### Use existing research material

Keep shared datasets and code in place. Reference each location the service can read, or copy local files into the session.

```bash
qiushi --goal-file goal.md \
  --reference workspace:///Knowledge/materials/optics \
  --reference /srv/optics/measurements \
  --briefing ./templates
```

| Material | How to include it |
| --- | --- |
| Shared directories and prior sessions | Pass a `workspace:///` URI to `--reference`. Run `qiushi capabilities` to list shared directories. |
| Server path, URL or connected service | Use `--reference` to attach the location to the opening message. Older services include it in the goal. |
| Knowledge and Universe | Use `--sources-file` for selected objects at their exact versions, including excerpt locations when available. |
| Files on this computer | Use `--briefing PATH` to copy a file or a directory’s contents before the study starts. The saved goal links to the copies. |

With `--host`, a path in a reference belongs to the execution machine. A reference transfers no bytes. In the editor, **Ctrl+O** adds material and `/remove N` drops a numbered attachment.

<details>
<summary>Combine source selections, folders and working instructions</summary>

```bash
qiushi knowledge query "scattering cancellation" --json > sources.json
qiushi run --goal-file goal.md --instructions-file methods.md \
  --sources-file sources.json --briefing ./templates
```

Only the selected results are attached. Selections can also come from `qiushi universe find` or an array of `{ref, scope}` records. Repeat `--sources-file` to combine selections. Use `--sources-file -` to read from a pipe when the goal comes from a file or argument.

Repeat `--briefing` to copy files from several locations. Directories contribute their contents, preserving subdirectories. Each destination must be unique.

</details>

## Return to a study

```bash
qiushi status
qiushi sessions
qiushi resume
qiushi resume --pick
```

`status` and `resume` use the newest unarchived session. To find an earlier study, press **Ctrl+R** on the welcome screen or run `qiushi resume --pick`. Search by title, objective or ID, then press **Enter**. **Tab** loads older sessions. For a known ID, use `qiushi resume --session ID`.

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

Open a result directly with `qiushi chat --session "$ID" --result scattering.csv`. Paths are relative to the study’s results directory.

**Files** and **Results** plot complete CSV and TSV tables up to 64 KiB. For curves, put increasing x values in the first column and a series in each remaining column. For a field map, put `y/x` in the first cell and evenly spaced coordinates along the top and left edges. Leave masked cells empty. Press **[ ]** to change columns and **p** to switch between the plot and the corresponding data row. Larger files and small panes open as text.

The study panel shows the original objective, any revision, active work, open questions and recent steps. At 100 columns or more it sits beside the conversation. In narrower terminals it opens over the conversation.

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

In chat, type `/choose 2` to answer a group one part at a time. Enter a displayed number, or comma-separated numbers when multiple choices are allowed. Add a note with `2: use ten samples` or give your own answer with `0: use the previous settings`. For parts without options, type your text directly. Use `/back` to revise an answer and `/send` to submit the reviewed group. **Esc** or `/cancel` inside the form discards the unsent answers and returns to your draft.

Reply from another terminal with `qiushi session answer 2 "use milliseconds" --session "$ID"`. Full question IDs from earlier versions still work.

For a group of questions, get the question IDs and option values from `qiushi session show "$ID" --json`. Send one entry per question. Use an option's value when present, even when two options share a label. A text-only entry is valid.

```sh
qiushi session answer 2 --session "$ID" --answers-file - <<'JSON'
[
  {"question_id":"detector","selected_options":["ir"],"text":"Use a two-second exposure."},
  {"question_id":"keep","selected_options":["raw","filtered"]}
]
JSON
```

Use a file path instead of `-` to read the array from disk. Plain-text answers stay plain text, including when they contain JSON.

**Ctrl+P** and **Ctrl+N** recall earlier inputs. Start a message with `//` to send a literal leading slash. For terminal scrollback, use `qiushi chat --session ID --inline`.

</details>

## Run from a script

An agent can submit a research objective on standard input and follow the study as a stream of JSON events.

For an OpenAI-compatible endpoint, set `BASE_URL`, `MODEL` and `MODEL_API_KEY` in your environment. Save the connection once.

```bash
qiushi models connect custom --connection lab \
  --base-url "$BASE_URL" --model "$MODEL" --key-env MODEL_API_KEY
```

If you have several connections, add `--connection lab`. Choose one command per study.

| Output | Command |
| --- | --- |
| Live event stream | `qiushi run - --jsonl < goal.md` |
| Closing text | `qiushi --goal-file goal.md --print > conclusion.md` |
| Outcome, last step, budget, answer, attached outputs and results directory | `qiushi run --goal-file goal.md --wait --json` |

`--jsonl` writes a session record with its `id`, one record per event and a final result. Save the last processed `event.seq`. After a disconnect, continue from that point without starting a second study.

```bash
qiushi session wait "$ID" --jsonl --after "$SEQ"
```

To download a result as published, use `snapshot_id` and `snapshot_path` from the **same** entry in the final record's `outputs.files`. Set `SNAPSHOT_ID` and `SNAPSHOT_PATH` to those values.

```bash
qiushi files download --snapshot-id "$SNAPSHOT_ID" "$SNAPSHOT_PATH" result.csv
```

`files list`, `files read` and `files url` also accept `--snapshot-id`. Paths inside a snapshot start at its captured directory. Without a snapshot pair, use `path` without the flag to read the current workspace file, which may have changed.

<details>
<summary>Session state, budgets and shared projects</summary>

The CLI prints a continuation command if the connection drops. When there are no newer events, the result record still describes the current state.

`--print` and `--wait --json` follow scheduled report writing through completion. The JSON summary separates required `pending_decisions` from optional `open_inquiries`. Use `qiushi status "$ID" --json` to see why a study paused and `qiushi session budget "$ID" --max-steps N` to change its step limit.

`--max-total-tokens` counts usage across runs in the same budget group. If earlier runs used 80,000 tokens, `qiushi session budget "$ID" --max-total-tokens 100000` leaves 20,000. A first request can exceed this balance when there is no prior usage data. Further requests then wait. The token budget cannot enforce a hard spending cap.

For a shared project, pass `--project-owner OWNER --shared-project PROJECT --model-file model.json`. The model configuration belongs to the project owner.

</details>

## Local runtime

Run `qiushi service status` to see **Data** and the workspace before starting work. With no instance recorded, the workspace shown is a default, not evidence of an earlier study. Check the selected directory and reconnect any detached storage before resuming. In a fresh installation, choose a different disk or restrict outside file access **before** the first study. Local research commands start the service on demand.

```text
Terminal on the client                         Research service
  --goal-file / --instructions-file  ──text──▶   Host and research worker
  --briefing                         ──copy──▶     ├─ Workspace  Sessions, Knowledge, System
  --reference                        ──path──▶     ├─ Data       settings, records, execution state
                                                    └─ Backend    runs programs where the data is accessible
```

Changing directories affects relative filenames you supply to the CLI. It does not select a different study or load a local AGENTS.md. Use `qiushi resume --session ID` to choose a study. Pass methods explicitly with `--instructions-file`.

### Choose storage

The installed executable and Python environment stay in the installation prefix. Data defaults to `$XDG_STATE_HOME/origo-cli` when `XDG_STATE_HOME` is absolute, otherwise `~/.local/state/origo-cli`. Workspace defaults to `workspace/` inside Data.

For a **new** service on a mounted data disk, substitute a writable directory on that disk. Use the same absolute `ORIGO_DATA_DIR` in every terminal that should attach to it.

```bash
export ORIGO_DATA_DIR="/mnt/lab/qiushi/state"
qiushi service access-support --workspace "/mnt/lab/qiushi/research" --json
qiushi service up --workspace "/mnt/lab/qiushi/research" --external-access read
qiushi service status
```

- `--data-dir` overrides `ORIGO_DATA_DIR` for one invocation. A relative override follows your terminal directory. Use the original absolute path to reopen data created by an older relative setting.
- The first start binds the workspace to its data directory. Later starts reuse it. For a second independent service, choose a separate pair. To resume the original, reconnect both locations.
- Before an offline backup, let independent jobs finish and stop the service. Keep Data and the whole Workspace together, including `System/`. The installed CLI remembers workspace identities under `$PREFIX/share/.origo-workspaces`. After upgrading, run `qiushi service status` with the original storage connected. If the disk is missing or the identity differs, reconnect it before restarting.

### Choose access and compute

`qiushi service access-support --json` reports supported filesystem modes and the saved choice. On a new personal service the default is `read_write`. Later starts retain the saved mode. To change it, finish any independent jobs, stop the service and use `qiushi service up --external-access MODE`.

| Mode | Local programs using a dataset outside the workspace |
| --- | --- |
| `none` | No general access to the dataset. Required system files and selected software remain available. Import selected inputs with `--briefing`. |
| `read` | Read data allowed by the service account. Write analysis outputs in the workspace. |
| `read_write` | Use the service account’s existing read and write permissions. Changes can affect the original dataset. |

These modes govern local filesystem access. A task can have a narrower write scope. Network settings, remote account permissions and container mounts are separate. A workspace URI names a file within the connected workspace. A reference gives its location without granting access or copying a large dataset.

```bash
qiushi exec backends
qiushi exec resources
qiushi --host "$SERVICE_URL" exec backends
```

The first two commands show execution locations and local pool capacity, reservations and queues. A reservation describes what the scheduler sets aside. Use the reported enforcement mode to interpret it. Only a configured backend can run a job on another machine or inside a container. Check that it can see the selected data. Installing a container engine or adding a disk alone does not register a backend.

To use an existing research service, set `SERVICE_URL` to its address and pass `--host "$SERVICE_URL"` as above, or set `ORIGO_HOST`. Client files still originate in this terminal. `service` and `update` manage the local installation. Run them on the machine that owns it without a Host override.

In `files write PATH SOURCE` and `files download PATH DESTINATION`, PATH is relative to the connected workspace. Pass the exact filename, not the `workspace:///` URI from `files asset`. SOURCE and DESTINATION refer to this computer. The local program access setting does not change which files these commands address.

### Update

Run `qiushi update` to check for published Linux packages, including updates within this preview. If the service is running, let active work finish and run `qiushi service down` before installing. Sessions and model connections stay in the data directory.

If you installed an earlier preview, repeat the [install command](#install) to add `qiushi`. Existing installations keep the `origo` command. Both commands use the same workspace.

For a custom installation, use the same prefix as before, for example `PREFIX=/path/to/prefix qiushi update`.

### Build from source

Install a current stable Rust toolchain, a C compiler, `pkg-config` and OpenSSL development headers. From the repository root, run

```bash
./install.sh --from-source
~/.local/bin/qiushi
```

Research installs `tiktoken` by default. To reuse an existing `o200k_base` vocabulary during a source build, set `TIKTOKEN_CACHE_DIR` to its cache directory before running the installer. Without a prepared vocabulary, the installer downloads it once. The Linux package already includes it.

For noninteractive use, `qiushi demo --goal` prints the Markdown research objective and `qiushi demo --json` returns the computed values.

## Research and press

### Preprints

**Experimental optics** · [End-to-end autonomous scientific discovery on a real optical platform](https://arxiv.org/abs/2604.27092)<br>
Qiushi Engine proposed a bilinear optical interaction and tested it on a free-space optical bench. The study follows the system from an open question to a physical measurement.

**Discrete geometry** · [Large-Scale Autonomous Discovery of Kissing Number Constructions](https://arxiv.org/abs/2609.35051)<br>
How many identical spheres can touch a central sphere of the same size? Qiushi Engine found new sphere arrangements that raised the known lower bounds in 19 different dimensions, ranging from 25 to 55.

### In the press

- [South China Morning Post](https://www.scmp.com/news/china/science/article/3361370/chinese-ai-agent-outperforms-anthropics-claude-code-autonomous-research) · What ResearchClawBench measures in autonomous research · 21 July 2026
- [People’s Daily](https://www.peopleapp.com/column/30052672791-500007600599) · How Qiushi Engine pursued an open question on an optical bench · 16 July 2026
