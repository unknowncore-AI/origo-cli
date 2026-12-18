# Origo CLI

Autonomous research from a Linux terminal. Give Origo a question, connect a model, and follow the work as it reads sources, runs code, and saves results. You can leave the terminal and return to the same session.

**Linux preview** · [Releases](https://github.com/unknowncore-AI/origo-cli/releases) · [Build from source](#build-from-source)

## Install

Download `origo-cli-linux-x86_64.tar.gz` from the preview release. The prebuilt package requires glibc 2.39 or later, OpenSSL 3, and Python 3.11 or later with `venv`. The installer downloads Python dependencies.

```bash
tar -xzf origo-cli-linux-x86_64.tar.gz
cd origo-cli-linux-x86_64
./install.sh
export PATH="$HOME/.local/bin:$PATH"
origo
```

On first launch, choose a model provider and enter your research goal. For a short numerical experiment, try

> Solve y′ = −y with y(0) = 1 using fourth-order Runge–Kutta. Start with four steps and double the step count up to 8192. Compare y(1) with exp(−1), save the errors and observed orders in `deliverables/errors.csv`, and explain where the convergence rate changes.

## Work with a session

Type a message to steer the work. Use `/status` to see progress, `/pause` and `/resume` to control execution, or `/exit` to disconnect while research continues. The session shows the working directory and the path to its results.

```bash
origo session list
origo chat --session "$id"
```

Set `id` to the session ID shown by `origo session list`. To start another study, run `origo` again.

## Run from a script

For an OpenAI-compatible endpoint, set `BASE_URL`, `MODEL` and `MODEL_API_KEY` in your environment. Save the connection once.

```bash
origo models connect custom --connection lab \
  --base-url "$BASE_URL" --model "$MODEL" --key-env MODEL_API_KEY
```

Submit a question from a file and follow the session by ID. The first command returns when research starts. The last exports the events available so far.

```bash
origo run - --connection lab --max-steps 8 --json < question.txt > session.json
id=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])' < session.json)
origo session show "$id"
origo session watch "$id" --once --json > events.jsonl
```

## Local runtime

Origo starts the Qiushi Engine research worker on demand. The Rust host handles model calls and program execution. The Python worker advances sessions and manages context. Universe stores and searches research material.

Use `origo service status` to locate the workspace and `origo service down` to stop the service. Data lives in `$XDG_STATE_HOME/origo-cli` or `~/.local/state/origo-cli` by default. Set `ORIGO_DATA_DIR` to choose another directory.

## Build from source

Install a current stable Rust toolchain, a C compiler, `pkg-config`, OpenSSL development headers, and Python 3.11 or later with `venv`.

```bash
git clone https://github.com/unknowncore-AI/origo-cli.git
cd origo-cli
./install.sh
"$HOME/.local/bin/origo"
```
