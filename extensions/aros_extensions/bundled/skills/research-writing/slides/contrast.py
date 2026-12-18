#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Compute the contrast between each text and the fill directly beneath it.

    python contrast.py deck.pptx layout_contract.json --output contrast_report.json

Light text that runs past its dark panel is invisible on a projector and hard
to see in a thumbnail. Samples the centre and the inset corners of every text
region and reports the worst point. Thresholds follow WCAG: 3.0 for large text
(24 pt and above, or 19 pt bold), 4.5 otherwise.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

EMU_PER_PT = 12700.0


def relative_luminance(hex_color: str) -> float:
    def channel(value: int) -> float:
        srgb = value / 255.0
        return srgb / 12.92 if srgb <= 0.03928 else ((srgb + 0.055) / 1.055) ** 2.4
    r, g, b = (int(hex_color[i:i + 2], 16) for i in (0, 2, 4))
    return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)


def contrast_ratio(fg: str, bg: str) -> float:
    lum_a, lum_b = relative_luminance(fg), relative_luminance(bg)
    high, low = max(lum_a, lum_b), min(lum_a, lum_b)
    return (high + 0.05) / (low + 0.05)


def solid_fill(shape):
    try:
        if shape.fill.type is not None and int(shape.fill.type) == 1:
            return str(shape.fill.fore_color.rgb)
    except Exception:
        pass
    return None


def audit(pptx_path: Path, contract: dict, page_background: str):
    from pptx import Presentation

    prs = Presentation(str(pptx_path))
    by_no = {int(page["slide"]): page for page in contract["slides"]}
    findings = []

    for index, slide in enumerate(prs.slides, 1):
        spec = by_no.get(index)
        if not spec:
            continue

        # 收集有实心填充的装饰形状，保持绘制顺序：后画的覆盖先画的。
        decor = []
        for shape in slide.shapes:
            if not shape.name.startswith(("qa.decor", "qa.frame", "qa.bleed")):
                continue
            fill = solid_fill(shape)
            if fill:
                decor.append((shape.left / EMU_PER_PT, shape.top / EMU_PER_PT,
                              shape.width / EMU_PER_PT, shape.height / EMU_PER_PT,
                              fill, shape.name))

        for region in spec["regions"]:
            box = region["box"]
            margins = region.get("margins_pt") or {}
            style = region.get("style") or {}
            fg = style.get("color", "1E1E1E").lstrip("#").upper()

            inner_x0 = box["x_pt"] + margins.get("left", 0) + 1.0
            inner_x1 = box["x_pt"] + box["width_pt"] - margins.get("right", 0) - 1.0
            inner_y0 = box["y_pt"] + margins.get("top", 0) + 1.0
            inner_y1 = box["y_pt"] + box["height_pt"] - margins.get("bottom", 0) - 1.0
            center = (box["x_pt"] + box["width_pt"] / 2.0,
                      box["y_pt"] + box["height_pt"] / 2.0)
            probes = [center, (inner_x0, inner_y0), (inner_x1, inner_y0),
                      (inner_x0, inner_y1), (inner_x1, inner_y1)]

            worst = None
            for px, py in probes:
                under, source = page_background, "(page)"
                for x, y, w, h, fill, name in decor:
                    if x <= px <= x + w and y <= py <= y + h:
                        under, source = fill, name
                ratio = contrast_ratio(fg, under)
                if worst is None or ratio < worst[0]:
                    worst = (ratio, under, source)

            ratio, under, source = worst
            font_pt = float(region["font_pt"])
            bold = bool(style.get("bold"))
            required = 3.0 if (font_pt >= 24 or (font_pt >= 19 and bold)) else 4.5

            if ratio < required:
                findings.append({
                    "slide": index, "region": region["id"], "code": "LOW_CONTRAST",
                    "severity": "error", "foreground": fg, "background": under,
                    "under_shape": source, "font_pt": font_pt,
                    "ratio": round(ratio, 2), "required": required,
                    "text": region["text"][:40],
                })

    return findings, len(prs.slides)


def main() -> int:
    parser = argparse.ArgumentParser(description="Contrast between each text and the fill beneath it.")
    parser.add_argument("pptx", type=Path)
    parser.add_argument("contract", type=Path)
    parser.add_argument("--page-background", default="FFFFFF",
                        help="Page colour where no shape lies under the text (default FFFFFF).")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    contract = json.loads(args.contract.read_text(encoding="utf-8"))
    findings, slide_count = audit(args.pptx, contract,
                                  args.page_background.lstrip("#").upper())

    report = {
                "pptx": str(args.pptx),
        "checked_slides": slide_count,
        "error_count": len(findings),
        "findings": findings,
        "thresholds": {"large_text": 3.0, "normal_text": 4.5,
                       "large_text_definition": "≥24pt，或 ≥19pt 且加粗"},
    }
    args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2),
                           encoding="utf-8")

    print(f"{slide_count} slides: {len(findings)} texts with too little contrast.")
    for item in findings:
        print(f"  s{item['slide']:02d} {item['region']:<16} "
              f"{item['foreground']} on {item['background']} "
              f"({item['under_shape']}) = {item['ratio']} < {item['required']}")
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())
