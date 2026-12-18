# Origo CLI

[UnknownCore](https://github.com/unknowncore-AI) · [Linux preview](https://github.com/unknowncore-AI/origo-cli/releases) · [Build from source](#build-from-source)

Give Origo a research question in your terminal. It can search papers, run code, and write results to a local workspace. Leave the terminal while it works and return to the same session later.

## Install

```bash
npm install -g https://github.com/unknowncore-AI/origo-cli/releases/download/v0.1.0-preview.1/origo-linux-x64.tgz
```

The package includes the Linux binaries. On first use, Origo sets up Python and asks you to connect a model. To install without Node.js, use Bash.

```bash
curl -fsSL https://raw.githubusercontent.com/unknowncore-AI/origo-cli/main/install.sh | bash
```

The prebuilt package runs on Linux x86-64 with glibc 2.35 or later and OpenSSL 3. Both methods use Bash, `curl`, `tar` and `flock`. The Bash installer places `origo` in `~/.local/bin`.

## Start a study

```bash
origo
origo "When does roundoff dominate the error in fourth-order Runge–Kutta?"
```

Run the first command to enter a question interactively or the second to start with a question. Send a message at any time to steer the work. Use `/status` to see progress, `/pause` and `/resume` to control execution, and `/exit` to detach.

```bash
origo status
origo sessions
origo resume
```

`status` and `resume` use the newest unarchived session. To choose another, run `origo status ID` or `origo resume --session ID`. Reopening a paused session leaves it paused until you type `/resume`.

## Run from a script

For an OpenAI-compatible endpoint, set `BASE_URL`, `MODEL` and `MODEL_API_KEY` in your environment. Save the connection once.

```bash
origo models connect custom --connection lab \
  --base-url "$BASE_URL" --model "$MODEL" --key-env MODEL_API_KEY
```

```bash
origo run - --connection lab --max-steps 8 --wait --json <<'EOF'
Solve y' = -y with y(0) = 1 using classical RK4. Double the step count from
4 to 8192. Compare y(1) with exp(-1), save errors and observed orders in
deliverables/errors.csv, and explain where the convergence rate changes.
EOF
```

`--wait` follows research through any scheduled report. It exits with zero on completion. If work pauses, needs input or reaches a limit, the command exits with a nonzero status. The JSON result includes the session ID, outcome, budget and results directory.

To change a session's total step limit and continue waiting, use its ID.

```bash
origo session budget "$id" --max-steps 16
origo session wait "$id" --json
origo session watch "$id" --once --json > events.jsonl
```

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
