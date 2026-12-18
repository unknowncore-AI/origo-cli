#!/usr/bin/env python3
"""Create one project Python extension without changing its shared base."""

from __future__ import annotations

import argparse
from pathlib import Path
import sys

# The checkout entry point and installed CLI share one implementation.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "research" / "src"))
from aros_research.environments import create_extension, probe  # noqa: E402,F401


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-python", required=True, type=Path)
    parser.add_argument("--base-lock", required=True, type=Path)
    parser.add_argument("--base-id", required=True)
    parser.add_argument("--destination", required=True, type=Path)
    parser.add_argument("--without-pip", action="store_true")
    args = parser.parse_args()
    receipt = create_extension(
        args.base_python, args.base_lock, args.base_id, args.destination,
        with_pip=not args.without_pip,
    )
    print(receipt["extension_python"])


if __name__ == "__main__":
    main()
