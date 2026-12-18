# Origo CLI

**Linux preview** · [UnknownCore](https://github.com/unknowncore-AI) · [Releases](https://github.com/unknowncore-AI/origo-cli/releases) · [Build from source](#build-from-source)

Run an autonomous research session from your terminal. Give Origo a question and a model. It can search papers, run code, and write results to a local workspace. Leave the terminal while it works and return to the same session later.

## Install

```bash
npm install -g https://github.com/unknowncore-AI/origo-cli/archive/refs/heads/main.tar.gz
```

Run `origo` to download the Linux runtime and connect your model. If you prefer to install without Node.js, use Bash.

```bash
curl -fsSL https://raw.githubusercontent.com/unknowncore-AI/origo-cli/main/install.sh | bash
```

The prebuilt runtime targets Linux x86-64 with glibc 2.39 or later and OpenSSL 3. Both methods use `curl`, `tar`, and `flock`. The installer sets up Python and its dependencies. The Bash installer places `origo` in `~/.local/bin`.

## Start a study

```bash
origo
```

Give the session a question, a method, and a result you can inspect. For example, try this numerical experiment.

> When does roundoff overtake truncation error? Solve y′ = −y with y(0) = 1 using fourth-order Runge–Kutta. Double the step count from 4 to 8192. Compare y(1) with exp(−1), save the errors and observed orders in `deliverables/errors.csv`, and explain where the convergence rate changes.

Send a message to steer the work. Use `/status` to see progress, `/pause` and `/resume` to control execution, or `/exit` to detach. To reconnect, set `id` to the ID shown in the session list.

```bash
origo session list
origo chat --session "$id"
```

## Run from a script

For an OpenAI-compatible endpoint, set `BASE_URL`, `MODEL`, and `MODEL_API_KEY` in your environment. Save the connection once.

```bash
origo models connect custom --connection lab \
  --base-url "$BASE_URL" --model "$MODEL" --key-env MODEL_API_KEY
```

Submit a question from a file. This example uses Node.js to read the session ID. The last command exports the events recorded so far.

```bash
origo run - --connection lab --max-steps 8 --json < question.txt > session.json
id=$(node -p 'require("./session.json").id')
origo session show "$id"
origo session watch "$id" --once --json > events.jsonl
```

## Local runtime

The Rust CLI starts a local service on demand. The Rust host handles model calls and code execution. A Python worker coordinates research steps and manages context. Universe indexes research material and formats citations.

Run `origo service status` to locate the workspace. Origo keeps sessions and settings in `$XDG_STATE_HOME/origo-cli`, defaulting to `~/.local/state/origo-cli`. Set `ORIGO_DATA_DIR` to use another directory.

## Update

When your work has finished, run `origo service down` and repeat the installation command you used above. The runtime and your research data live in separate directories.

## Build from source

Install a current stable Rust toolchain, a C compiler, `pkg-config`, and OpenSSL development headers.

```bash
git clone https://github.com/unknowncore-AI/origo-cli.git
cd origo-cli
./install.sh --from-source
~/.local/bin/origo
```
