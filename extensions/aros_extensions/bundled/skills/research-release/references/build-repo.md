# Build the local repository

Use this when creating or updating the local GitHub-ready repository.

## Start

Keep the current research directory. `<skill-dir>` is the parent directory of
the root `SKILL.md`'s `file_path` from `extensions.read`. Create the repository
under the supplied deliverables path; this example assumes a sibling directory:

```bash
python -B "<skill-dir>/scripts/init_open_source_repo.py" \
  --target ../deliverables/open_source_repo \
  --project-name "<project-name>" \
  --description "<one sentence>" \
  --author "<author or team>" \
  --license MIT
```

If the target already exists, inspect it before editing. Do not overwrite user work.

## Fill the repository

Keep the repository small, reproducible, and public-safe.

- `README.md`: project goal, result summary, repository map, reproduction command, data note, citation note.
- `paper/`: paper PDF or source only when the user has permission to publish it.
- `supplement/`: supplementary PDF, tables, appendices, or extra derivations.
- `src/`: reusable source code.
- `scripts/`: reproduction and data-processing commands.
- `data/`: public data only. For restricted data, include a README explaining how to obtain it.
- `figures/`: final figures, figure source files, and figure manifests.
- `notebooks/`: optional, only if useful and not the only reproduction path.
- `docs/REPRODUCIBILITY.md`: environment, commands, expected outputs, and known limits.

## Reproducibility

Prefer one simple path:

```bash
bash scripts/reproduce.sh
```

That command should either reproduce the main result or clearly state what is needed before it can run.

Record:

- Python version and environment file;
- data sources and licenses;
- exact commands;
- expected output files;
- figure-generation scripts;
- non-reproducible external requirements.

## Release contents

Do not include:

- `.env`, tokens, SSH keys, API keys, passwords, cookies, cloud credentials;
- unrelated raw execution traces, private prompts or private user files;
- machine-specific absolute paths instead of configurable input locations;
- large generated caches, virtual environments, `__pycache__`, `.pytest_cache`, `.mypy_cache`;
- unpublished third-party data without permission;
- generated illustrations presented as observations of the studied system.

When generated images are themselves the research data, retain them with the
generation method and experimental conditions. Label explanatory illustrations
so readers can distinguish them from measurements or experimental samples.

If a file is needed but cannot be published, add a short public note explaining how the reader can obtain or regenerate it.
