# Reproducibility

Project: {{PROJECT_NAME}}

## Environment

- Python:
- Operating system:
- Main packages:
- Hardware requirements:

Use one of:

```bash
python -m venv .venv
python -m pip install -r requirements.txt
```

or:

```bash
conda env create -f environment.yml
```

## Data

Describe each dataset:

- name;
- source;
- license or permission status;
- included path or download instruction;
- preprocessing command.

Do not include private or restricted data.

## Main command

```bash
bash scripts/reproduce.sh
```

## Expected outputs

- `results/`: regenerated numerical outputs.
- `figures/`: regenerated figures.

## Known limits

State anything that cannot be reproduced from the public repository alone.
