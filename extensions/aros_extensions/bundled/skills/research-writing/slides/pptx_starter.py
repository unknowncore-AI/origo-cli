#!/usr/bin/env python3
"""A four-slide editable deck to start from: cover, one result, one comparison, close.

    python pptx_starter.py --output deck.pptx --contract layout_contract.json

Each slide title is a full sentence stating what the slide shows. Replace the
sample text, keep or change the positions, and add figures with add_picture_region.
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT))

from pptx_builder import (  # type: ignore  # noqa: E402
    add_blank_slide,
    add_speaker_notes,
    add_text_region,
    bg,
    hairline,
    make_contract,
    make_region,
    new_presentation,
    oval,
    rect,
)


def load_theme() -> dict:
    return json.loads((ROOT / "theme.json").read_text(encoding="utf-8"))


def region(page: int, rid: str, role: str, text: str, x: float, y: float, w: float, font: float, *, color: str, bold: bool = False, align: str = "l", max_fill: float = 0.82) -> dict:
    return make_region(
        f"s{page:02d}.{rid}", role, text, x, y, w, h=None, font_pt=font,
        scenario="live", line_spacing=1.18, margins=(4, 6, 4, 6),
        color=color, bold=bold, align=align, max_fill_ratio=max_fill,
    )


def build_contract(theme: dict) -> dict:
    c = theme["colors"]
    slides = [
        {
            "slide": 1,
            "role": "cover",
            "regions": [
                region(1, "eyebrow", "label", "GROUP MEETING · 2026", 72, 118, 480, 15, color=c["accent_bright"], bold=True),
                region(1, "title", "cover-title", "涂层使抛光基材的脱层面积减半", 72, 184, 780, 45, color=c["dark_text"], bold=True),
                region(1, "title-en", "body", "A coating halves delamination on polished substrates", 72, 278, 700, 22, color="D9E7EC"),
                region(1, "formats", "label", "Speaker name   ·   Affiliation", 72, 354, 720, 16, color="B9CCD3"),
                region(1, "meta", "footer", "Sample text: replace every line", 72, 472, 760, 10, color="A7BAC2"),
            ],
        },
        {
            "slide": 2,
            "role": "claim",
            "regions": [
                region(2, "title", "title", "50 次冷热循环后，脱层面积从 31% 降到 16%", 54, 48, 852, 31, color=c["text"], bold=True),
                region(2, "sub", "annotation", "After 50 thermal cycles the delaminated area falls from 31% to 16%.", 54, 122, 852, 15, color=c["muted"]),
                region(2, "claim", "callout", "涂层与不涂的样品\n同批、同条件对比", 54, 190, 510, 23, color=c["accent"], bold=True),
                region(2, "body", "body", "每组 12 片，误差为组内最大最小值。\n在这里放图，标题说图说明了什么。", 54, 288, 510, 18, color=c["text"]),
                region(2, "p1", "label", "01  抛光基材：减半", 626, 196, 230, 16, color=c["text"], bold=True),
                region(2, "p2", "label", "02  粗糙基材：无变化", 626, 276, 230, 16, color=c["text"], bold=True),
                region(2, "p3", "label", "03  下一步：底层填平", 626, 356, 230, 16, color=c["text"], bold=True),
                region(2, "foot", "footer", "Research presentation", 54, 478, 700, 9, color=c["muted"]),
                region(2, "pn", "page-number", "02", 840, 478, 66, 9, color=c["muted"], align="r"),
            ],
        },
        {
            "slide": 3,
            "role": "comparison",
            "regions": [
                region(3, "title", "title", "涂层只在抛光表面起作用", 54, 48, 852, 31, color=c["text"], bold=True),
                region(3, "sub", "annotation", "The coating helps only on polished surfaces.", 54, 122, 852, 15, color=c["muted"]),
                region(3, "h1", "callout", "16%", 66, 178, 170, 31, color=c["accent"], bold=True),
                region(3, "b1", "body", "抛光基材，涂层后的脱层面积", 266, 184, 430, 18, color=c["text"]),
                region(3, "u1", "label", "FROM 31%", 760, 188, 120, 14, color=c["accent"], bold=True, align="r"),
                region(3, "h2", "callout", "29%", 66, 278, 170, 31, color=c["positive"], bold=True),
                region(3, "b2", "body", "粗糙基材，涂层后的脱层面积", 266, 284, 430, 18, color=c["text"]),
                region(3, "u2", "label", "FROM 30%", 760, 288, 120, 14, color=c["positive"], bold=True, align="r"),
                region(3, "h3", "callout", "2 天", 66, 378, 170, 31, color=c["risk"], bold=True),
                region(3, "b3", "body", "加一层底层填平粗糙表面，再比一次", 266, 384, 430, 18, color=c["text"]),
                region(3, "u3", "label", "NEXT", 760, 388, 120, 14, color=c["risk"], bold=True, align="r"),
                region(3, "foot", "footer", "Invented numbers, for layout only.", 54, 478, 760, 9, color=c["muted"]),
                region(3, "pn", "page-number", "03", 840, 478, 66, 9, color=c["muted"], align="r"),
            ],
        },
        {
            "slide": 4,
            "role": "summary",
            "regions": [
                region(4, "eyebrow", "label", "TO REMEMBER", 72, 132, 420, 15, color=c["accent_bright"], bold=True),
                region(4, "title", "section-title", "抛光表面可以用，粗糙表面还不行", 72, 202, 760, 41, color=c["dark_text"], bold=True),
                region(4, "title-en", "body", "Usable on polished parts; not yet on rough ones.", 72, 292, 760, 20, color="D9E7EC"),
                region(4, "body", "body", "下一步：底层填平后重新比较", 72, 370, 720, 18, color="B9CCD3"),
                region(4, "foot", "footer", "Contact · link to the report", 72, 472, 760, 10, color="A7BAC2"),
            ],
        },
    ]
    return make_contract(slides, theme["canvas"]["width_pt"], theme["canvas"]["height_pt"], scenario="live")


def draw_decor(slide, page: int, theme: dict) -> None:
    c = theme["colors"]
    width = theme["canvas"]["width_pt"]
    height = theme["canvas"]["height_pt"]
    if page in {1, 4}:
        bg(slide, c["dark_background"], width, height)
        rect(slide, 0, 0, 10, height, fill=c["accent_bright"], name="qa.decor.spine")
        hairline(slide, 72, 448, 170, color="4D6570", name="qa.decor.rule")
        for index, radius in enumerate((8, 13, 20)):
            oval(slide, 810 + index * 28, 112 + index * 40, radius, radius, fill=c["accent_bright"] if index == 0 else "34515E", name=f"qa.decor.orbit{index}")
    else:
        bg(slide, c["background"], width, height)
        rect(slide, 54, 28, 42, 4, fill=c["accent"], name="qa.decor.topmark")
        hairline(slide, 54, 474, 852, color=c["line"], name="qa.decor.footer-rule")
    if page == 2:
        rect(slide, 596, 174, 1, 250, fill=c["line"], name="qa.decor.split")
        for index, color in enumerate((c["accent"], c["positive"], c["risk"])):
            oval(slide, 602, 196 + index * 80, 10, 10, fill=color, name=f"qa.decor.node{index}")
            rect(slide, 616, 200 + index * 80, 210, 2, fill=c["line"], name=f"qa.decor.line{index}")
    if page == 3:
        for index, color in enumerate((c["accent"], c["positive"], c["risk"])):
            y = 168 + index * 100
            rect(slide, 54, y, 8, 66, fill=color, name=f"qa.decor.format{index}")
            hairline(slide, 266, y + 63, 614, color=c["line"], name=f"qa.decor.format-rule{index}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=Path("starter.pptx"))
    parser.add_argument("--contract", type=Path, default=Path("layout_contract.json"))
    parser.add_argument("--font-latin", default=None)
    parser.add_argument("--font-cjk", default=None)
    args = parser.parse_args()

    theme = load_theme()
    contract = build_contract(theme)
    args.contract.parent.mkdir(parents=True, exist_ok=True)
    args.contract.write_text(json.dumps(contract, ensure_ascii=False, indent=2), encoding="utf-8")

    prs = new_presentation(contract["canvas"]["width_pt"], contract["canvas"]["height_pt"])
    font_latin = args.font_latin or theme["fonts"]["latin_sans"][0]
    font_cjk = args.font_cjk or theme["fonts"]["cjk_sans"][0]
    notes = {
        1: "一句话说出结论，再说为什么值得听。",
        2: "先说数字和比较对象，再说怎么测的。",
        3: "两种表面并排，说清楚哪里有效、哪里无效。",
        4: "只留一句希望听众记住的话。",
    }

    for page in contract["slides"]:
        slide_no = int(page["slide"])
        slide = add_blank_slide(prs)
        draw_decor(slide, slide_no, theme)
        for item in page["regions"]:
            add_text_region(slide, item, slide_no, font_latin=font_latin, font_east_asian=font_cjk)
        add_speaker_notes(slide, notes[slide_no])

    args.output.parent.mkdir(parents=True, exist_ok=True)
    prs.save(str(args.output))
    print(f"PPTX: {args.output.resolve()}")
    print(f"Layout: {args.contract.resolve()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
