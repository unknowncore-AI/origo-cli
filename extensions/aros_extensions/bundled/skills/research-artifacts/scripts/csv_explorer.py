#!/usr/bin/env python3
"""Render real numeric CSV series as a standalone, offline HTML explorer."""
from __future__ import annotations

import argparse
import csv
import json
import math
from pathlib import Path


def render(source: Path, output: Path, *, x: str, series: list[str], title: str,
           x_label: str | None = None, y_label: str = "", description: str = "",
           discussion_prompt: str = "") -> dict:
    columns = [x, *series]
    if len(set(columns)) != len(columns):
        raise ValueError("Choose distinct x and y columns")
    records = []
    with source.open(encoding="utf-8-sig", newline="") as stream:
        reader = csv.DictReader(stream)
        missing = set(columns) - set(reader.fieldnames or [])
        if missing:
            raise ValueError("CSV columns not found: " + ", ".join(sorted(missing)))
        for number, row in enumerate(reader, 2):
            cells = [row.get(column) or "" for column in columns]
            values = []
            for index, cell in enumerate(cells):
                if index and not cell.strip():
                    values.append(None)
                    continue
                try:
                    value = float(cell)
                    if not math.isfinite(value):
                        raise ValueError()
                except ValueError:
                    raise ValueError(f"Row {number}, {columns[index]} must be a finite number") from None
                values.append(value)
            records.append({"values": values, "cells": cells})
    if not records:
        raise ValueError("CSV contains no data rows")
    data = {"title": title, "description": description, "source": source.name,
            "columns": columns, "xLabel": x_label or x, "yLabel": y_label,
            "rows": records, "discussionPrompt": discussion_prompt}
    template = Path(__file__).resolve().parents[1] / "assets/series-view.html"
    # Keep user text as data even when a title/cell contains an HTML closing tag.
    encoded = json.dumps(data, ensure_ascii=False, allow_nan=False).replace("<", "\\u003c")
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(template.read_text(encoding="utf-8").replace("__RESEARCH_DATA__", encoded),
                      encoding="utf-8")
    return {"path": str(output), "rows": len(records), "series": series, "source": str(source)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("csv", type=Path)
    parser.add_argument("--x", required=True)
    parser.add_argument("--y", action="append", required=True, help="Y column; repeat for comparisons")
    parser.add_argument("--title", required=True)
    parser.add_argument("--x-label")
    parser.add_argument("--y-label", default="")
    parser.add_argument("--description", default="")
    parser.add_argument("--discussion-prompt", default="", help="Enable discussion with this editable question")
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    try:
        result = render(args.csv, args.output, x=args.x, series=args.y, title=args.title,
                        x_label=args.x_label, y_label=args.y_label, description=args.description,
                        discussion_prompt=args.discussion_prompt)
    except (ValueError, OSError) as error:
        parser.error(str(error))
    print(json.dumps(result, ensure_ascii=False))


if __name__ == "__main__":
    main()
