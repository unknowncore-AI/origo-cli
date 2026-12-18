#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Measure the rendered deck: where the text actually landed.

    python measure_render.py deck.pptx layout_contract.json --output measure_report.json

Converts the PPTX to PDF with LibreOffice, reads the real glyph positions with
pdfplumber and compares them with the regions in the layout file. Reports text
that takes more lines than planned or runs past its region. text_fit.py only
estimates; this looks at the rendering. Needs pdfplumber and soffice; --pdf uses
an existing PDF.
"""

from __future__ import annotations

import argparse
import collections
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def pptx_to_pdf(pptx_path: Path, workdir: Path) -> Path:
    soffice = shutil.which("soffice") or shutil.which("libreoffice")
    if not soffice:
        raise SystemExit("未找到 soffice；请安装 LibreOffice 或用 --pdf 指定现成 PDF。")
    subprocess.run(
        [soffice, "--headless", "--convert-to", "pdf", "--outdir", str(workdir),
         str(pptx_path)],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=900)
    produced = workdir / (pptx_path.stem + ".pdf")
    if not produced.exists():
        raise SystemExit("PDF 转换失败；请检查 LibreOffice 是否可用。")
    return produced


def cluster_lines(words, tolerance: float = 4.0) -> int:
    """按基线把字聚成行。行距不一，用容差合并相邻簇。"""
    rows = collections.defaultdict(list)
    for word in words:
        rows[round(word["bottom"] / tolerance)].append(word)
    keys = sorted(rows)
    merged, last = [], None
    for key in keys:
        if last is not None and key - last <= 1:
            merged[-1].extend(rows[key])
        else:
            merged.append(list(rows[key]))
        last = key
    return len(merged)


def audit(pdf_path: Path, contract: dict):
    import pdfplumber

    by_no = {int(page["slide"]): page for page in contract["slides"]}
    findings, notes = [], []

    with pdfplumber.open(str(pdf_path)) as pdf:
        for index, page in enumerate(pdf.pages, 1):
            spec = by_no.get(index)
            if not spec:
                continue
            words = page.extract_words(use_text_flow=False, keep_blank_chars=False)

            for region in spec["regions"]:
                box = region["box"]
                margins = region.get("margins_pt") or {}
                x0, y0 = box["x_pt"], box["y_pt"]
                x1 = x0 + box["width_pt"]
                y1 = y0 + box["height_pt"]

                # 按「起点落在框内」归属。若按整字包含过滤，溢出的字会被排除，
                # 审计就会漏报溢出本身。
                inside = [w for w in words
                          if x0 - 2 <= w["x0"] < x1 and y0 - 2 <= w["top"] < y1 + 16]
                if not inside:
                    continue

                actual_lines = cluster_lines(inside)
                declared = int(region.get("max_lines", 1))
                bottom = max(w["bottom"] for w in inside)
                right = max(w["x1"] for w in inside)
                usable_bottom = y1 - margins.get("bottom", 0)
                usable_right = x1 - margins.get("right", 0)
                common = {"slide": index, "region": region["id"],
                          "text": region["text"][:40]}

                if actual_lines > declared:
                    findings.append({**common, "severity": "error",
                                     "code": "LINE_COUNT_EXCEEDED",
                                     "declared_lines": declared,
                                     "actual_lines": actual_lines})
                if right > usable_right + 1.5:
                    findings.append({**common, "severity": "error",
                                     "code": "TEXT_PAST_RIGHT",
                                     "text_right": round(right, 1),
                                     "box_right": round(usable_right, 1)})
                if bottom > y1 + 1.0:
                    findings.append({**common, "severity": "error",
                                     "code": "TEXT_BELOW_BOX",
                                     "text_bottom": round(bottom, 1),
                                     "box_bottom": round(y1, 1)})
                elif bottom > usable_bottom + 1.5:
                    notes.append({**common, "severity": "note",
                                  "code": "TEXT_INTO_MARGIN",
                                  "text_bottom": round(bottom, 1),
                                  "margin_line": round(usable_bottom, 1)})

    return findings, notes


def main() -> int:
    parser = argparse.ArgumentParser(description="Where the text landed in the rendered deck.")
    parser.add_argument("pptx", type=Path)
    parser.add_argument("contract", type=Path)
    parser.add_argument("--pdf", type=Path, help="已有 PDF，跳过 LibreOffice 转换")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    contract = json.loads(args.contract.read_text(encoding="utf-8"))

    with tempfile.TemporaryDirectory() as tmp:
        pdf_path = args.pdf if args.pdf else pptx_to_pdf(args.pptx, Path(tmp))
        findings, notes = audit(pdf_path, contract)

    report = {
        "pptx": str(args.pptx),
        "renderer": "libreoffice",
        "error_count": len(findings),
        "note_count": len(notes),
        "findings": findings,
        "notes": notes,
        "known_gaps": [
            "LibreOffice 与 PowerPoint 在字距、行高与字体回退上存在细微差异。",
        ],
    }
    args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2),
                           encoding="utf-8")

    print(f"Rendered text: {len(findings)} regions overrun, {len(notes)} notes.")
    for item in findings + notes:
        extra = {k: v for k, v in item.items()
                 if k not in ("slide", "region", "code", "severity", "text")}
        print(f"  s{item['slide']:02d} {item['region']:<16} {item['code']:<22} {extra}")
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())
