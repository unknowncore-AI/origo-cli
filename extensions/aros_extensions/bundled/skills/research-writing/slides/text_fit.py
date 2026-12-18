#!/usr/bin/env python3
"""Estimate, before building, whether each text fits its region.

    python text_fit.py layout_contract.json --output fit_report.json

Reads the layout file written by pptx_builder.make_contract and wraps every text
with a character-width model at its font size. Reports regions whose text needs
more lines or more height than the region has, regions that overlap, and font
sizes below the minimum for the viewing setting.
"""
from __future__ import annotations

import argparse
import json
import math
import re
import sys
import unicodedata
from pathlib import Path
from typing import Any


CONTRACT_SCHEMA_VERSION = "ppt-layout-contract/1.0"

SCENARIO_MINIMUMS = {
    "large-venue": {"title": 30.0, "body": 20.0, "label": 16.0, "footer": 10.0},
    "live": {"title": 28.0, "body": 18.0, "label": 14.0, "footer": 9.0},
    "hybrid": {"title": 26.0, "body": 16.0, "label": 12.0, "footer": 9.0},
    "reading": {"title": 24.0, "body": 14.0, "label": 11.0, "footer": 8.0},
}

ROLE_GROUPS = {
    "title": "title",
    "section-title": "title",
    "cover-title": "title",
    "body": "body",
    "card-title": "body",
    "callout": "body",
    "quote": "body",
    "code": "label",
    "label": "label",
    "caption": "label",
    "annotation": "label",
    "chart-label": "label",
    "footer": "footer",
    "source": "footer",
    "page-number": "footer",
}

DEFAULT_MAX_LINES = {
    "title": 2,
    "section-title": 2,
    "cover-title": 3,
    "body": 6,
    "card-title": 2,
    "callout": 4,
    "quote": 5,
    "code": 8,
    "label": 3,
    "caption": 3,
    "annotation": 3,
    "chart-label": 2,
    "footer": 2,
    "source": 2,
    "page-number": 1,
}

DEFAULT_PADDING_PT = {
    "title": 10.0,
    "body": 10.0,
    "label": 6.0,
    "footer": 4.0,
}

DEFAULT_GAP_PT = {
    "title": 18.0,
    "body": 12.0,
    "label": 8.0,
    "footer": 6.0,
}

CANONICAL_OVERFLOW_POLICY = (
    "rewrite",
    "change_layout",
    "reallocate_space",
    "enlarge_region",
    "split_slide",
    "reduce_font_within_floor",
    "block_release",
)

LINE_START_FORBIDDEN = set("，。！？；：、）】》」』〕〉…,.!?;:%)]}")
LINE_END_FORBIDDEN = set("（【《「『〔〈([{")
VISIBLE_RE = re.compile(r"[\u3400-\u9fffA-Za-z0-9]")
LATIN_TOKEN_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:/%+\-]*")




def role_group(role: str) -> str:
    return ROLE_GROUPS.get(role, "body")


def as_number(value: Any, field: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"{field} 必须是数字。")
    number = float(value)
    if not math.isfinite(number):
        raise ValueError(f"{field} 必须是有限数字。")
    return number


# 字宽系数：由真实渲染的逐字形坐标测得（3,460 个 CJK 字形、680 个小写拉丁等），
# 取各类别中位数作为基准，再对总宽施加 1.05 的安全系数。
#
# 为什么用中位数而不是 p99：一行内同类字符的偏差会相互抵消，逐字取 p99 会把
# 长单词严重高估（"PART III" 每个字母都按最宽估）。统计上正确的做法是用中位
# 系数求和，再在总宽上加安全余量。
#
# 为什么仍要保守：预检阶段无法测量目标环境的真实字体。本标定来自 LibreOffice +
# Noto Sans CJK，而交付目标通常是 PowerPoint + 微软雅黑，度量存在差异。在测量
# 环境下余量不足 1pt 的行，换字体后就会溢出，因此宁可标出来。低估会静默交付
# 压字版面，高估只是提示把文案改短或把框放宽，代价小得多。
#
# 与 4.1 的实测对比（7 个已确认真实溢出的行）：4.1 只抓住 1 个，本版抓住 7 个。
# 已针对目标字体完成标定的团队可用 --width-safety 调低。
WIDTH_SAFETY = 1.05

WIDTH_COEF = {
    "full": 1.000,
    "amb": 1.000,
    "digit": 0.636,
    "narrow": 0.317,
    "wide": 0.928,
    "upper": 0.720,
    "lower": 0.615,
    "space": 0.317,
}

IDEOGRAPHIC_SPACE = "\u3000"


def char_class(char: str) -> str:
    """把字符归入宽度类别。

    关键修正：east_asian_width 对 ①—⑳、—、·、…、“” 返回 'A'(Ambiguous)，
    4.1 让它们落进拉丁分支按 0.54 估算，而这些字符在中文字体里按全宽出字
    （实测该批字形宽度呈双峰，p90 已达 1.0）。含此类字符的行平均被低估约
    23pt，接近一个 20pt 字，是"预检通过但真实渲染多出一行"的主因。
    """
    if char.isspace() and char != IDEOGRAPHIC_SPACE:
        return "space"
    code = ord(char)
    if (
        char == IDEOGRAPHIC_SPACE
        or 0x3400 <= code <= 0x9FFF
        or 0xF900 <= code <= 0xFAFF
        or 0x3040 <= code <= 0x30FF
        or unicodedata.east_asian_width(char) in {"W", "F"}
    ):
        return "full"
    if unicodedata.east_asian_width(char) == "A" and (code > 0x2000 or code == 0x00B7):
        return "amb"
    if char.isdigit():
        return "digit"
    if char in "ilI1|.,:;'`":
        return "narrow"
    if char in "MW@#%&mw":
        return "wide"
    if char.isupper():
        return "upper"
    return "lower"


def char_width_pt(char: str, font_pt: float) -> float:
    if char == "\t":
        return font_pt * 1.3
    return font_pt * WIDTH_COEF[char_class(char)] * WIDTH_SAFETY


def text_width_pt(text: str, font_pt: float) -> float:
    return sum(char_width_pt(char, font_pt) for char in text)


def tokenize(text: str, keep_together: list[str]) -> list[str]:
    protected = sorted(
        {str(item) for item in keep_together if str(item)},
        key=len,
        reverse=True,
    )
    result: list[str] = []
    index = 0
    while index < len(text):
        matched = next(
            (phrase for phrase in protected if text.startswith(phrase, index)),
            None,
        )
        if matched:
            result.append(matched)
            index += len(matched)
            continue
        latin = LATIN_TOKEN_RE.match(text, index)
        if latin:
            result.append(latin.group(0))
            index = latin.end()
            continue
        result.append(text[index])
        index += 1
    return result


def wrap_paragraph(
    text: str,
    width_pt: float,
    font_pt: float,
    keep_together: list[str],
) -> tuple[list[str], list[str]]:
    if text == "":
        return [""], []
    tokens = tokenize(text, keep_together)
    lines: list[str] = []
    current: list[str] = []
    current_width = 0.0
    diagnostics: list[str] = []

    for token in tokens:
        token_width = text_width_pt(token, font_pt)
        if token_width > width_pt + 0.1:
            diagnostics.append(f"不可拆分词组过宽：{token}")
        candidate_width = current_width + token_width
        if current and candidate_width > width_pt + 0.1:
            if token and token[0] in LINE_START_FORBIDDEN:
                current.append(token)
                current_width = candidate_width
                diagnostics.append(f"为避免行首标点导致当前行轻微超宽：{token}")
                continue
            carry = ""
            if current[-1] and current[-1][-1] in LINE_END_FORBIDDEN:
                carry = current.pop()
            lines.append("".join(current).rstrip())
            current = ([carry] if carry else []) + [token]
            current_width = sum(text_width_pt(item, font_pt) for item in current)
        else:
            current.append(token)
            current_width = candidate_width

    if current or not lines:
        lines.append("".join(current).rstrip())
    return lines, diagnostics


def wrap_text(
    text: str,
    width_pt: float,
    font_pt: float,
    keep_together: list[str],
) -> tuple[list[str], list[str], int]:
    lines: list[str] = []
    diagnostics: list[str] = []
    paragraphs = text.replace("\r\n", "\n").replace("\r", "\n").split("\n")
    for paragraph in paragraphs:
        wrapped, notes = wrap_paragraph(
            paragraph,
            width_pt,
            font_pt,
            keep_together,
        )
        lines.extend(wrapped)
        diagnostics.extend(notes)
    return lines, diagnostics, max(0, len(paragraphs) - 1)


def issue(
    severity: str,
    code: str,
    detail: str,
    *,
    slide: int | None = None,
    region: str | None = None,
    measurements: dict[str, Any] | None = None,
) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "severity": severity,
        "code": code,
        "detail": detail,
    }
    if slide is not None:
        payload["slide"] = slide
    if region is not None:
        payload["region"] = region
    if measurements:
        payload["measurements"] = measurements
    return payload


def merged_defaults(contract: dict[str, Any], role: str) -> dict[str, Any]:
    defaults = contract.get("defaults")
    result: dict[str, Any] = {}
    if isinstance(defaults, dict):
        common = defaults.get("all")
        role_specific = defaults.get(role)
        if isinstance(common, dict):
            result.update(common)
        if isinstance(role_specific, dict):
            result.update(role_specific)
    return result


def read_margins(
    region: dict[str, Any],
    defaults: dict[str, Any],
    group: str,
) -> dict[str, float]:
    raw = region.get("margins_pt", defaults.get("margins_pt"))
    fallback = DEFAULT_PADDING_PT[group]
    if raw is None:
        return {key: fallback for key in ("top", "right", "bottom", "left")}
    if isinstance(raw, (int, float)) and not isinstance(raw, bool):
        value = as_number(raw, "margins_pt")
        return {key: value for key in ("top", "right", "bottom", "left")}
    if not isinstance(raw, dict):
        raise ValueError("margins_pt 必须是数字或包含 top/right/bottom/left 的对象。")
    return {
        key: as_number(raw.get(key, fallback), f"margins_pt.{key}")
        for key in ("top", "right", "bottom", "left")
    }


def rect_overlap(a: dict[str, float], b: dict[str, float]) -> tuple[float, float]:
    overlap_x = min(a["right"], b["right"]) - max(a["left"], b["left"])
    overlap_y = min(a["bottom"], b["bottom"]) - max(a["top"], b["top"])
    return overlap_x, overlap_y


def overlap_allowed(a: dict[str, Any], b: dict[str, Any]) -> bool:
    if a.get("allow_overlap") is True or b.get("allow_overlap") is True:
        return True
    a_allowed = {str(value) for value in a.get("allow_overlap_with", [])}
    b_allowed = {str(value) for value in b.get("allow_overlap_with", [])}
    return b["id"] in a_allowed or a["id"] in b_allowed


def validate_region(
    contract: dict[str, Any],
    slide_number: int,
    region: dict[str, Any],
    canvas: dict[str, float],
) -> tuple[dict[str, Any] | None, list[dict[str, Any]]]:
    findings: list[dict[str, Any]] = []
    region_id = str(region.get("id", "")).strip()
    if not region_id:
        findings.append(issue("error", "REGION_ID_MISSING", "文字区域缺少 id。", slide=slide_number))
        return None, findings
    role = str(region.get("role", "body")).strip() or "body"
    group = role_group(role)
    defaults = merged_defaults(contract, role)
    text_value = region.get("text", "")
    if not isinstance(text_value, str):
        findings.append(
            issue("error", "TEXT_NOT_STRING", "text 必须是字符串。", slide=slide_number, region=region_id)
        )
        return None, findings
    text = text_value.strip()
    if not text and region.get("required", True) is not False:
        findings.append(
            issue("error", "REQUIRED_TEXT_EMPTY", "必需文字区域为空。", slide=slide_number, region=region_id)
        )

    box = region.get("box")
    if not isinstance(box, dict):
        findings.append(
            issue("error", "BOX_MISSING", "文字区域必须提供 box。", slide=slide_number, region=region_id)
        )
        return None, findings
    try:
        x = as_number(box.get("x_pt"), "box.x_pt")
        y = as_number(box.get("y_pt"), "box.y_pt")
        width = as_number(box.get("width_pt"), "box.width_pt")
        height = as_number(box.get("height_pt"), "box.height_pt")
    except ValueError as exc:
        findings.append(issue("error", "BOX_INVALID", str(exc), slide=slide_number, region=region_id))
        return None, findings
    if width <= 0 or height <= 0:
        findings.append(
            issue("error", "BOX_NONPOSITIVE", "文字区域宽高必须大于 0。", slide=slide_number, region=region_id)
        )
        return None, findings

    try:
        font_pt = as_number(region.get("font_pt", defaults.get("font_pt")), "font_pt")
    except ValueError as exc:
        findings.append(issue("error", "FONT_SIZE_MISSING", str(exc), slide=slide_number, region=region_id))
        return None, findings
    scenario = str(contract.get("scenario", "live"))
    required_floor = SCENARIO_MINIMUMS[scenario][group]
    configured_floor = region.get("min_font_pt", defaults.get("min_font_pt", required_floor))
    try:
        min_font_pt = as_number(configured_floor, "min_font_pt")
    except ValueError as exc:
        findings.append(issue("error", "FONT_FLOOR_INVALID", str(exc), slide=slide_number, region=region_id))
        min_font_pt = required_floor
    if min_font_pt < required_floor - 0.05:
        findings.append(
            issue(
                "error",
                "FONT_FLOOR_BELOW_SCENARIO",
                "区域字号下限低于场景和角色要求。",
                slide=slide_number,
                region=region_id,
                measurements={"configured_pt": min_font_pt, "required_pt": required_floor, "role": role},
            )
        )
    effective_floor = max(required_floor, min_font_pt)
    if font_pt < effective_floor - 0.05:
        findings.append(
            issue(
                "error",
                "FONT_SIZE_TOO_SMALL",
                "计划字号低于有效字号下限。",
                slide=slide_number,
                region=region_id,
                measurements={"font_pt": font_pt, "required_pt": effective_floor, "role": role},
            )
        )

    try:
        margins = read_margins(region, defaults, group)
    except ValueError as exc:
        findings.append(issue("error", "MARGINS_INVALID", str(exc), slide=slide_number, region=region_id))
        margins = {key: DEFAULT_PADDING_PT[group] for key in ("top", "right", "bottom", "left")}
    minimum_padding = as_number(
        region.get("min_padding_pt", defaults.get("min_padding_pt", DEFAULT_PADDING_PT[group])),
        "min_padding_pt",
    )
    if region.get("visible_frame") is True:
        for side, value in margins.items():
            if value < minimum_padding - 0.05:
                findings.append(
                    issue(
                        "error",
                        "FRAME_CLEARANCE_LOW",
                        f"可见框的 {side} 内边距低于约定净空。",
                        slide=slide_number,
                        region=region_id,
                        measurements={"measured_pt": value, "required_pt": minimum_padding},
                    )
                )

    usable_width = width - margins["left"] - margins["right"]
    usable_height = height - margins["top"] - margins["bottom"]
    if usable_width <= 0 or usable_height <= 0:
        findings.append(
            issue(
                "error",
                "USABLE_AREA_NONPOSITIVE",
                "扣除内边距后没有可用文字区域。",
                slide=slide_number,
                region=region_id,
            )
        )
        return None, findings

    max_lines_value = region.get(
        "max_lines",
        defaults.get("max_lines", DEFAULT_MAX_LINES.get(role, DEFAULT_MAX_LINES["body"])),
    )
    try:
        max_lines = int(max_lines_value)
    except (TypeError, ValueError):
        max_lines = 0
    if max_lines < 1:
        findings.append(
            issue("error", "MAX_LINES_INVALID", "max_lines 必须是正整数。", slide=slide_number, region=region_id)
        )
        max_lines = 1
    line_spacing = as_number(region.get("line_spacing", defaults.get("line_spacing", 1.15)), "line_spacing")
    paragraph_spacing = as_number(
        region.get("paragraph_spacing_pt", defaults.get("paragraph_spacing_pt", font_pt * 0.25)),
        "paragraph_spacing_pt",
    )
    max_fill_ratio = as_number(
        region.get("max_fill_ratio", defaults.get("max_fill_ratio", 0.82)),
        "max_fill_ratio",
    )
    if not 0.4 <= max_fill_ratio <= 0.95:
        findings.append(
            issue(
                "error",
                "MAX_FILL_RATIO_INVALID",
                "max_fill_ratio 必须位于 0.40–0.95，避免无安全余量或过度保守。",
                slide=slide_number,
                region=region_id,
            )
        )
        max_fill_ratio = min(0.95, max(0.4, max_fill_ratio))
    keep_together = region.get("keep_together", [])
    if not isinstance(keep_together, list):
        findings.append(
            issue("error", "KEEP_TOGETHER_INVALID", "keep_together 必须是数组。", slide=slide_number, region=region_id)
        )
        keep_together = []

    lines, wrap_notes, paragraph_breaks = wrap_text(
        text,
        usable_width,
        font_pt,
        [str(item) for item in keep_together],
    )
    line_height = font_pt * line_spacing
    estimated_height = len(lines) * line_height + paragraph_breaks * paragraph_spacing
    longest_width = max((text_width_pt(line, font_pt) for line in lines), default=0.0)
    fill_ratio = estimated_height / usable_height if usable_height else math.inf

    if len(lines) > max_lines:
        findings.append(
            issue(
                "error",
                "MAX_LINES_EXCEEDED",
                "估算换行数超过区域最大行数。",
                slide=slide_number,
                region=region_id,
                measurements={"estimated_lines": len(lines), "max_lines": max_lines},
            )
        )
    if longest_width > usable_width + 0.5:
        findings.append(
            issue(
                "error",
                "TEXT_WIDTH_OVERFLOW_ESTIMATED",
                "估算文字宽度超过可用宽度。",
                slide=slide_number,
                region=region_id,
                measurements={"estimated_pt": round(longest_width, 2), "available_pt": round(usable_width, 2)},
            )
        )
    if fill_ratio > max_fill_ratio + 0.001:
        findings.append(
            issue(
                "error",
                "TEXT_FILL_RATIO_HIGH",
                "估算文字高度超过最大填充比例，缺少可吸收渲染差异的安全余量。",
                slide=slide_number,
                region=region_id,
                measurements={
                    "fill_ratio": round(fill_ratio, 4),
                    "maximum": max_fill_ratio,
                    "estimated_height_pt": round(estimated_height, 2),
                    "available_height_pt": round(usable_height, 2),
                },
            )
        )
    if fill_ratio < 0.16 and region.get("visible_frame") is True and len(text) < 80:
        findings.append(
            issue(
                "warning",
                "EXCESSIVE_EMPTY_FRAME",
                "可见框远大于文字内容，可能形成假留白或容器感。",
                slide=slide_number,
                region=region_id,
                measurements={"fill_ratio": round(fill_ratio, 4)},
            )
        )

    visible_lines = ["".join(VISIBLE_RE.findall(line)) for line in lines]
    if len(lines) > 1 and visible_lines:
        orphan_count = len(visible_lines[-1])
        if 0 < orphan_count <= 3:
            severity = "error" if role in {"title", "section-title", "cover-title", "card-title", "label"} else "warning"
            findings.append(
                issue(
                    severity,
                    "ORPHAN_LINE",
                    "最后一行只剩少量文字，应改写、调整宽度或换版式。",
                    slide=slide_number,
                    region=region_id,
                    measurements={"last_line": lines[-1], "visible_characters": orphan_count},
                )
            )
    for index, line in enumerate(lines, 1):
        stripped = line.strip()
        if stripped and stripped[0] in LINE_START_FORBIDDEN:
            findings.append(
                issue(
                    "error",
                    "FORBIDDEN_LINE_START",
                    "出现不应位于行首的标点。",
                    slide=slide_number,
                    region=region_id,
                    measurements={"line": index, "text": stripped},
                )
            )
        if stripped and stripped[-1] in LINE_END_FORBIDDEN:
            findings.append(
                issue(
                    "error",
                    "FORBIDDEN_LINE_END",
                    "出现不应位于行尾的开括号或开引号。",
                    slide=slide_number,
                    region=region_id,
                    measurements={"line": index, "text": stripped},
                )
            )
    for note in wrap_notes:
        findings.append(
            issue("warning", "WRAP_DIAGNOSTIC", note, slide=slide_number, region=region_id)
        )

    policy = region.get("overflow_policy", defaults.get("overflow_policy"))
    if not isinstance(policy, list) or not policy:
        findings.append(
            issue(
                "error",
                "OVERFLOW_POLICY_MISSING",
                "必须声明 overflow_policy，且最后一步为 block_release。",
                slide=slide_number,
                region=region_id,
            )
        )
        policy = []
    else:
        normalized_policy = [str(item) for item in policy]
        unknown = [item for item in normalized_policy if item not in CANONICAL_OVERFLOW_POLICY]
        if unknown or normalized_policy[-1] != "block_release":
            findings.append(
                issue(
                    "error",
                    "OVERFLOW_POLICY_INVALID",
                    "overflow_policy 含未知动作，或最后一步不是 block_release。",
                    slide=slide_number,
                    region=region_id,
                    measurements={"policy": normalized_policy, "unknown": unknown},
                )
            )

    safe_margin = canvas["safe_margin_pt"]
    if region.get("respect_safe_area", True) is not False:
        if (
            x < safe_margin - 0.1
            or y < safe_margin - 0.1
            or x + width > canvas["width_pt"] - safe_margin + 0.1
            or y + height > canvas["height_pt"] - safe_margin + 0.1
        ):
            findings.append(
                issue(
                    "error",
                    "TEXT_REGION_OUTSIDE_SAFE_AREA",
                    "文字区域超出页面安全区。",
                    slide=slide_number,
                    region=region_id,
                    measurements={"box": box, "safe_margin_pt": safe_margin},
                )
            )

    min_gap = as_number(
        region.get("min_gap_pt", defaults.get("min_gap_pt", DEFAULT_GAP_PT[group])),
        "min_gap_pt",
    )
    resolved = {
        "id": region_id,
        "role": role,
        "role_group": group,
        "font_pt": font_pt,
        "min_font_pt": effective_floor,
        "max_lines": max_lines,
        "estimated_lines": lines,
        "estimated_line_count": len(lines),
        "estimated_height_pt": round(estimated_height, 2),
        "height_fill_ratio": round(fill_ratio, 4),
        "margins_pt": margins,
        "min_gap_pt": min_gap,
        "allow_overlap": bool(region.get("allow_overlap", False)),
        "allow_overlap_with": region.get("allow_overlap_with", []),
        "left": x,
        "top": y,
        "right": x + width,
        "bottom": y + height,
        "width": width,
        "height": height,
    }
    return resolved, findings


def validate_contract(path: Path) -> dict[str, Any]:
    raw = json.loads(path.read_text(encoding="utf-8-sig"))
    if not isinstance(raw, dict):
        raise ValueError("契约顶层必须是 JSON 对象。")
    if raw.get("schema_version") != CONTRACT_SCHEMA_VERSION:
        raise ValueError(
            f"schema_version 必须是 {CONTRACT_SCHEMA_VERSION!r}。"
        )
    scenario = str(raw.get("scenario", ""))
    if scenario not in SCENARIO_MINIMUMS:
        raise ValueError(
            f"scenario 必须是 {', '.join(SCENARIO_MINIMUMS)} 之一。"
        )
    canvas_raw = raw.get("canvas")
    if not isinstance(canvas_raw, dict):
        raise ValueError("必须提供 canvas。")
    canvas = {
        "width_pt": as_number(canvas_raw.get("width_pt"), "canvas.width_pt"),
        "height_pt": as_number(canvas_raw.get("height_pt"), "canvas.height_pt"),
        "safe_margin_pt": as_number(
            canvas_raw.get("safe_margin_pt", 36.0),
            "canvas.safe_margin_pt",
        ),
    }
    if canvas["width_pt"] <= 0 or canvas["height_pt"] <= 0:
        raise ValueError("画布宽高必须大于 0。")
    slides = raw.get("slides")
    if not isinstance(slides, list) or not slides:
        raise ValueError("slides 必须是非空数组。")

    findings: list[dict[str, Any]] = []
    slide_reports: list[dict[str, Any]] = []
    seen_slides: set[int] = set()
    for slide in slides:
        if not isinstance(slide, dict):
            findings.append(issue("error", "SLIDE_NOT_OBJECT", "slides 中存在非对象条目。"))
            continue
        try:
            slide_number = int(slide.get("slide"))
        except (TypeError, ValueError):
            findings.append(issue("error", "SLIDE_NUMBER_INVALID", "slide 必须是正整数。"))
            continue
        if slide_number < 1 or slide_number in seen_slides:
            findings.append(
                issue("error", "SLIDE_NUMBER_DUPLICATE_OR_INVALID", "页码必须正数且不重复。", slide=slide_number)
            )
            continue
        seen_slides.add(slide_number)
        regions = slide.get("regions")
        if not isinstance(regions, list) or not regions:
            findings.append(
                issue("error", "REGIONS_MISSING", "每页必须提供非空 regions。", slide=slide_number)
            )
            continue
        resolved_regions: list[dict[str, Any]] = []
        region_ids: set[str] = set()
        for region in regions:
            if not isinstance(region, dict):
                findings.append(issue("error", "REGION_NOT_OBJECT", "regions 中存在非对象条目。", slide=slide_number))
                continue
            resolved, region_findings = validate_region(
                raw,
                slide_number,
                region,
                canvas,
            )
            findings.extend(region_findings)
            if resolved:
                if resolved["id"] in region_ids:
                    findings.append(
                        issue(
                            "error",
                            "REGION_ID_DUPLICATE",
                            "同一页的文字区域 id 不得重复。",
                            slide=slide_number,
                            region=resolved["id"],
                        )
                    )
                region_ids.add(resolved["id"])
                resolved_regions.append(resolved)

        for index, first in enumerate(resolved_regions):
            for second in resolved_regions[index + 1 :]:
                overlap_x, overlap_y = rect_overlap(first, second)
                if overlap_x > 0.5 and overlap_y > 0.5:
                    if not overlap_allowed(first, second):
                        findings.append(
                            issue(
                                "error",
                                "TEXT_REGION_OVERLAP",
                                "两个文字区域发生非预期重叠。",
                                slide=slide_number,
                                region=f"{first['id']} ↔ {second['id']}",
                                measurements={
                                    "overlap_width_pt": round(overlap_x, 2),
                                    "overlap_height_pt": round(overlap_y, 2),
                                },
                            )
                        )
                    continue
                required_gap = max(first["min_gap_pt"], second["min_gap_pt"])
                vertical_projection = max(
                    0.0,
                    min(first["bottom"], second["bottom"]) - max(first["top"], second["top"]),
                )
                horizontal_projection = max(
                    0.0,
                    min(first["right"], second["right"]) - max(first["left"], second["left"]),
                )
                vertical_ratio = vertical_projection / max(
                    1.0,
                    min(first["height"], second["height"]),
                )
                horizontal_ratio = horizontal_projection / max(
                    1.0,
                    min(first["width"], second["width"]),
                )
                horizontal_gap = max(
                    second["left"] - first["right"],
                    first["left"] - second["right"],
                )
                vertical_gap = max(
                    second["top"] - first["bottom"],
                    first["top"] - second["bottom"],
                )
                actual_gap: float | None = None
                axis = ""
                if vertical_ratio >= 0.25 and horizontal_gap >= 0:
                    actual_gap = horizontal_gap
                    axis = "horizontal"
                elif horizontal_ratio >= 0.25 and vertical_gap >= 0:
                    actual_gap = vertical_gap
                    axis = "vertical"
                if actual_gap is not None and actual_gap < required_gap - 0.05:
                    findings.append(
                        issue(
                            "error",
                            "TEXT_REGION_GAP_LOW",
                            "相邻文字区域间距低于契约下限。",
                            slide=slide_number,
                            region=f"{first['id']} ↔ {second['id']}",
                            measurements={
                                "axis": axis,
                                "measured_pt": round(actual_gap, 2),
                                "required_pt": round(required_gap, 2),
                            },
                        )
                    )

        slide_reports.append(
            {
                "slide": slide_number,
                "region_count": len(resolved_regions),
                "regions": resolved_regions,
                "error_count": sum(
                    1
                    for item in findings
                    if item.get("slide") == slide_number and item["severity"] == "error"
                ),
                "warning_count": sum(
                    1
                    for item in findings
                    if item.get("slide") == slide_number and item["severity"] == "warning"
                ),
            }
        )

    errors = [item for item in findings if item["severity"] == "error"]
    warnings = [item for item in findings if item["severity"] == "warning"]
    return {
        "layout": str(path.resolve()),
        "scenario": scenario,
        "canvas": canvas,
        "minimum_font_pt": SCENARIO_MINIMUMS[scenario],
        "slide_count": len(slide_reports),
        "region_count": sum(item["region_count"] for item in slide_reports),
        "slides": slide_reports,
        "error_count": len(errors),
        "warning_count": len(warnings),
        "findings": findings,
        "fits": not errors,
    }


def example_contract() -> dict[str, Any]:
    return {
        "schema_version": CONTRACT_SCHEMA_VERSION,
        "scenario": "large-venue",
        "canvas": {
            "width_pt": 960,
            "height_pt": 540,
            "safe_margin_pt": 36,
        },
        "defaults": {
            "all": {
                "max_fill_ratio": 0.82,
                "overflow_policy": [
                    "rewrite",
                    "change_layout",
                    "reallocate_space",
                    "enlarge_region",
                    "split_slide",
                    "reduce_font_within_floor",
                    "block_release",
                ],
            }
        },
        "slides": [
            {
                "slide": 1,
                "regions": [
                    {
                        "id": "s01.title",
                        "role": "title",
                        "text": "先完成排版预检，再批量生成整套演示",
                        "box": {
                            "x_pt": 54,
                            "y_pt": 48,
                            "width_pt": 852,
                            "height_pt": 92,
                        },
                        "font_pt": 36,
                        "min_font_pt": 30,
                        "max_lines": 2,
                        "line_spacing": 1.12,
                        "margins_pt": {
                            "top": 12,
                            "right": 14,
                            "bottom": 12,
                            "left": 14,
                        },
                        "min_gap_pt": 20,
                        "max_fill_ratio": 0.82,
                        "visible_frame": False,
                        "keep_together": ["排版预检"],
                    },
                    {
                        "id": "s01.body",
                        "role": "body",
                        "text": "所有文字区域都先声明字号、行数、内边距、相邻净空和溢出策略。任何硬门失败时停止整册构建。",
                        "box": {
                            "x_pt": 54,
                            "y_pt": 176,
                            "width_pt": 600,
                            "height_pt": 170,
                        },
                        "font_pt": 22,
                        "min_font_pt": 20,
                        "max_lines": 6,
                        "line_spacing": 1.25,
                        "margins_pt": 10,
                        "min_gap_pt": 16,
                        "max_fill_ratio": 0.82,
                        "visible_frame": False,
                        "keep_together": ["PowerPoint"],
                    },
                ],
            }
        ],
    }


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Estimate whether each text fits its region before the deck is built."
    )
    parser.add_argument("contract", nargs="?", type=Path, help="Layout file (JSON) listing the text regions.")
    parser.add_argument(
        "--width-safety", type=float, default=None,
        help="Character-width safety factor (default 1.05).")
    parser.add_argument("--output", type=Path, help="Write the per-region result as JSON.")
    parser.add_argument(
        "--write-example",
        type=Path,
        help="Write an example layout file to edit, then exit.",
    )
    args = parser.parse_args()
    if getattr(args, "width_safety", None):
        globals()["WIDTH_SAFETY"] = float(args.width_safety)

    if args.write_example:
        args.write_example.parent.mkdir(parents=True, exist_ok=True)
        args.write_example.write_text(
            json.dumps(example_contract(), ensure_ascii=False, indent=2),
            encoding="utf-8",
        )
        print(f"Example written: {args.write_example}")
        return 0
    if args.contract is None:
        parser.error("give a layout file, or use --write-example")
    try:
        report = validate_contract(args.contract)
    except Exception as exc:
        print(f"Could not read the layout file: {exc}", file=sys.stderr)
        return 2
    payload = json.dumps(report, ensure_ascii=False, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(payload, encoding="utf-8")
    print(
        f"{report['slide_count']} slides, {report['region_count']} text regions: "
        f"{report['error_count']} do not fit, {report['warning_count']} are tight."
    )
    return 0 if report["fits"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
