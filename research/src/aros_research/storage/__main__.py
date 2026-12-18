import argparse
import json
from pathlib import Path

from .transfer import migrate_state
from .control_data import PreparationProgress, prepare_state_indexes


def _statement_timeout(value):
    seconds = int(value)
    if not 1 <= seconds <= 2_147_483:
        raise argparse.ArgumentTypeError("Statement timeout must be between 1 and 2147483 seconds")
    return seconds


def main():
    parser = argparse.ArgumentParser(prog="python -m aros_research.storage")
    commands = parser.add_subparsers(dest="command", required=True)
    migrate = commands.add_parser("migrate")
    migrate.add_argument("--data-dir", type=Path, required=True)
    prepare = commands.add_parser("prepare-state-indexes")
    prepare.add_argument("--data-dir", type=Path, required=True)
    prepare.add_argument("--statement-timeout-seconds", type=_statement_timeout, default=3600)
    args = parser.parse_args()
    result = (prepare_state_indexes(args.data_dir, statement_timeout_seconds=args.statement_timeout_seconds,
                                    progress=PreparationProgress())
              if args.command == "prepare-state-indexes" else migrate_state(args.data_dir))
    print(json.dumps(result, ensure_ascii=False))
    if args.command == "prepare-state-indexes" and not result["ready"]:
        parser.exit(1, "Research state preparation has pending rows; existing services can continue while preparation resumes.\n")


if __name__ == "__main__":
    main()
