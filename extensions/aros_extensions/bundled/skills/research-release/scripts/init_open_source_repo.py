#!/usr/bin/env python3
"""Create a local research repository from editable release templates."""

from __future__ import annotations

import argparse
import datetime as dt
import re
from pathlib import Path


SKILL_DIR = Path(__file__).resolve().parents[1]
TEMPLATE_DIR = SKILL_DIR / "repo_template"


def render(text: str, values: dict[str, str]) -> str:
    for key, value in values.items():
        text = text.replace("{{" + key + "}}", value)
    return text


def write_text(path: Path, text: str, *, overwrite: bool) -> None:
    if path.exists() and not overwrite:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def slugify(value: str) -> str:
    slug = re.sub(r"[^A-Za-z0-9._-]+", "-", value.strip()).strip("-._").lower()
    return slug or "research-project"


def copy_template(src_name: str, dst: Path, values: dict[str, str], *, overwrite: bool) -> None:
    src = TEMPLATE_DIR / src_name
    text = render(src.read_text(encoding="utf-8"), values)
    write_text(dst, text, overwrite=overwrite)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", required=True, help="Repository directory to create or update")
    parser.add_argument("--project-name", required=True)
    parser.add_argument("--description", default="Research result")
    parser.add_argument("--author", default="Research authors")
    parser.add_argument(
        "--license",
        default="MIT",
        choices=("MIT", "Apache-2.0"),
        help="License template to copy to LICENSE",
    )
    parser.add_argument("--force", action="store_true", help="Overwrite existing template files")
    args = parser.parse_args()

    target = Path(args.target)
    target.mkdir(parents=True, exist_ok=True)

    values = {
        "PROJECT_NAME": args.project_name,
        "PROJECT_SLUG": slugify(args.project_name),
        "DESCRIPTION": args.description,
        "AUTHOR": args.author,
        "DATE": dt.date.today().isoformat(),
        "LICENSE_NAME": args.license,
    }

    for dirname in ("paper", "supplement", "src", "data", "figures", "notebooks", "scripts", "docs", "results"):
        (target / dirname).mkdir(parents=True, exist_ok=True)

    copy_template("README.md.tmpl", target / "README.md", values, overwrite=args.force)
    copy_template("CITATION.cff.tmpl", target / "CITATION.cff", values, overwrite=args.force)
    copy_template("pyproject.toml.tmpl", target / "pyproject.toml", values, overwrite=args.force)
    copy_template("requirements.txt.tmpl", target / "requirements.txt", values, overwrite=args.force)
    copy_template("environment.yml.tmpl", target / "environment.yml", values, overwrite=args.force)
    copy_template(".gitignore", target / ".gitignore", values, overwrite=args.force)
    copy_template("docs/REPRODUCIBILITY.md", target / "docs" / "REPRODUCIBILITY.md", values, overwrite=args.force)
    copy_template("scripts/reproduce.sh", target / "scripts" / "reproduce.sh", values, overwrite=args.force)
    copy_template(f"LICENSE.{args.license}", target / "LICENSE", values, overwrite=args.force)
    (target / "scripts" / "reproduce.sh").chmod(0o755)

    for dirname in ("paper", "supplement", "src", "data", "figures", "notebooks", "results"):
        readme = target / dirname / "README.md"
        if not readme.exists() or args.force:
            title = dirname.replace("_", " ").title()
            write_text(readme, f"# {title}\n\nAdd public {dirname} files or instructions here.\n", overwrite=True)

    print(f"Created or updated: {target}")
    print("Next: add the research sources, data instructions and actual reproduction command.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
