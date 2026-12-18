# -*- coding: utf-8 -*-
"""Build an editable PPTX with python-pptx so that the usual mistakes cannot happen.

Text goes in through one function that sets both the Latin and the East Asian
font, turns automatic shrinking off and splits paragraphs on newlines. Geometry
is given in points on a 960 x 540 canvas and written as whole EMU.

    from pptx_builder import new_presentation, add_blank_slide, add_text_region
    from pptx_builder import make_region, make_contract, build_from_contract
    from pptx_builder import rect, rrect, oval, arrow_r, arrow_d, tri_r, bg, hairline

    prs = new_presentation(960, 540)
    slide = add_blank_slide(prs)
    bg(slide, "F4F2EC", 960, 540)
    title = make_region("s01.title", "title", "The coating halves delamination",
                        54, 48, 852, font_pt=31)
    add_text_region(slide, title, 1)
    prs.save("deck.pptx")

A layout file (make_contract) lists every text region of every slide with its
text, position, width and font size. text_fit.py reads the same file to
estimate whether each text fits its region before the deck is built.
"""

from __future__ import annotations

import math
import re
from pathlib import Path
from typing import Iterable, Optional

from pptx import Presentation
from pptx.enum.shapes import MSO_SHAPE
from pptx.enum.text import MSO_ANCHOR, PP_ALIGN
from pptx.dml.color import RGBColor
from pptx.oxml.ns import qn
from pptx.util import Emu, Pt

EMU_PER_PT = 12700

ALIGN = {"l": PP_ALIGN.LEFT, "c": PP_ALIGN.CENTER, "r": PP_ALIGN.RIGHT,
         "j": PP_ALIGN.JUSTIFY}
ANCHOR = {"t": MSO_ANCHOR.TOP, "m": MSO_ANCHOR.MIDDLE, "b": MSO_ANCHOR.BOTTOM}


# ---------------------------------------------------------------- 几何边界
def emu_int(value: float) -> int:
    """OOXML geometry uses finite integer EMU values."""
    number = float(value)
    if not math.isfinite(number):
        raise ValueError(f"几何值必须是有限数字，收到 {value!r}。")
    return int(round(number))


def E(pt_value: float) -> Emu:
    """点 → EMU，整数化。"""
    return Emu(emu_int(float(pt_value) * EMU_PER_PT))


def C(hex_color: str) -> RGBColor:
    """'16416E' 或 '#16416E' → RGBColor。"""
    text = str(hex_color).lstrip("#").strip()
    if len(text) != 6:
        raise ValueError(f"颜色必须是 6 位十六进制，收到 {hex_color!r}。")
    return RGBColor.from_string(text.upper())


# ---------------------------------------------------------------- 演示文稿
def new_presentation(width_pt: float = 960.0, height_pt: float = 540.0) -> Presentation:
    """Keep the declared slide format consistent with its dimensions."""
    prs = Presentation()
    prs.slide_width = E(width_pt)
    prs.slide_height = E(height_pt)
    set_slide_size_type(prs)
    return prs


def set_slide_size_type(prs: Presentation) -> None:
    sldSz = prs._element.find(qn("p:sldSz"))
    if sldSz is None:
        return
    ratio = float(prs.slide_width) / float(prs.slide_height)
    if abs(ratio - 16.0 / 9.0) < 0.01:
        sldSz.set("type", "screen16x9")
    elif abs(ratio - 4.0 / 3.0) < 0.01:
        sldSz.set("type", "screen4x3")
    else:
        sldSz.set("type", "custom")


def add_blank_slide(prs: Presentation):
    """空白版式。不用占位符版式，避免继承主题字号与文本框。"""
    return prs.slides.add_slide(prs.slide_layouts[6])


# ---------------------------------------------------------------- 统一文字组件
def _apply_font(run, font_pt: float, bold: bool, color: str,
                latin: str, east_asian: str) -> None:
    """设置字体，并双设 <a:ea>。

    只设 font.name 时 python-pptx 只写 <a:latin>。PowerPoint 遇到中文会回落到
    宋体，与设计稿完全不同。必须显式补写 <a:ea>，这是中文交付的硬红线。
    """
    font = run.font
    font.size = Pt(font_pt)
    font.bold = bool(bold)
    font.color.rgb = C(color)
    font.name = latin
    rPr = run._r.get_or_add_rPr()
    for tag, typeface in (("a:latin", latin), ("a:ea", east_asian), ("a:cs", latin)):
        node = rPr.find(qn(tag))
        if node is None:
            node = rPr.makeelement(qn(tag), {})
            rPr.append(node)
        node.set("typeface", typeface)


def add_text_region(slide, region: dict, slide_no: int,
                    font_latin: str = "Microsoft YaHei",
                    font_east_asian: str = "微软雅黑"):
    """唯一的可见文字入口。消费一条文字区域契约，产出一个文本框。

    region 至少needed id / role / text / box{x_pt,y_pt,width_pt,height_pt}
    / font_pt，可选 margins_pt / line_spacing / max_lines / style。
    style 支持 color / bold / align(l,c,r,j) / anchor(t,m,b)。

    自动完成：qa.<role>.<slide>.<id> 命名、关闭自动缩放、按 \\n 分段、
    行距与段后距、字体双设、阴影不继承。
    """
    box = region["box"]
    style = region.get("style") or {}
    margins = region.get("margins_pt") or {}

    shape = slide.shapes.add_textbox(
        E(box["x_pt"]), E(box["y_pt"]), E(box["width_pt"]), E(box["height_pt"]))
    region_id = str(region["id"]).split(".")[-1]
    shape.name = f"qa.{region['role']}.{slide_no}.{region_id}"
    if shape.shadow is not None:
        shape.shadow.inherit = False

    frame = shape.text_frame
    frame.word_wrap = True
    try:
        from pptx.enum.text import MSO_AUTO_SIZE
        frame.auto_size = MSO_AUTO_SIZE.NONE      # 禁止自动缩字，字号必须可预测
    except Exception:
        pass
    frame.margin_left = E(margins.get("left", 0))
    frame.margin_right = E(margins.get("right", 0))
    frame.margin_top = E(margins.get("top", 0))
    frame.margin_bottom = E(margins.get("bottom", 0))
    frame.vertical_anchor = ANCHOR.get(style.get("anchor", "t"), MSO_ANCHOR.TOP)

    font_pt = float(region["font_pt"])
    line_spacing = float(region.get("line_spacing", 1.2))
    lines = str(region["text"]).split("\n")

    for index, line in enumerate(lines):
        para = frame.paragraphs[0] if index == 0 else frame.add_paragraph()
        para.alignment = ALIGN.get(style.get("align", "l"), PP_ALIGN.LEFT)
        para.line_spacing = line_spacing
        run = para.add_run()
        run.text = line
        _apply_font(run, font_pt, style.get("bold", False),
                    style.get("color", "1E1E1E"), font_latin, font_east_asian)
    return shape


def add_speaker_notes(slide, text: str) -> None:
    """讲者备注入口。大型培训与 15 页以上交付要求整册齐全。"""
    slide.notes_slide.notes_text_frame.text = str(text)


# ---------------------------------------------------------------- 图片组件
def _image_size(path: Path) -> tuple[float, float]:
    """Return intrinsic image dimensions without changing the asset."""
    if path.suffix.lower() == ".svg":
        source = path.read_text(encoding="utf-8", errors="replace")[:16384]
        view_box = re.search(
            r"\bviewBox\s*=\s*['\"]\s*[-+0-9.eE]+\s+[-+0-9.eE]+\s+"
            r"([-+0-9.eE]+)\s+([-+0-9.eE]+)",
            source,
        )
        if view_box:
            return float(view_box.group(1)), float(view_box.group(2))
        width = re.search(r"\bwidth\s*=\s*['\"]([0-9.]+)", source)
        height = re.search(r"\bheight\s*=\s*['\"]([0-9.]+)", source)
        if width and height:
            return float(width.group(1)), float(height.group(1))
        raise ValueError(f"SVG 缺少可解析的 viewBox 或宽高：{path}")
    try:
        from PIL import Image

        with Image.open(path) as image:
            return float(image.width), float(image.height)
    except Exception as exc:
        raise ValueError(f"无法读取图片尺寸：{path}: {exc}") from exc


def _set_picture_identity(picture, name: str, alt_text: str) -> None:
    """Set stable OOXML identity and accessibility text on a picture."""
    picture.name = name
    try:
        nodes = picture._element.xpath("./p:nvPicPr/p:cNvPr")
        if nodes:
            nodes[0].set("descr", alt_text)
    except Exception:
        # Older python-pptx releases still preserve picture.name. Accessibility
        # text is verified in the target PowerPoint when this path is unavailable.
        pass


def add_picture_region(
    slide,
    path: str | Path,
    x: float,
    y: float,
    w: float,
    h: float,
    *,
    fit: str = "cover",
    focal_x: float = 0.5,
    focal_y: float = 0.5,
    name: str = "qa.image.evidence",
    alt_text: str,
    matte: str | None = None,
):
    """Add an undistorted local image using cover or contain geometry.

    ``cover`` fills the requested frame and crops around the normalized focal
    point. ``contain`` keeps the complete image and centers it inside the frame.
    Stretching is intentionally unsupported. The asset must already exist; this
    helper never downloads files or installs codecs.
    """
    source = Path(path)
    if not source.is_file():
        raise FileNotFoundError(f"图片不存在：{source}")
    if fit not in {"cover", "contain"}:
        raise ValueError("fit 只能是 cover 或 contain；不允许拉伸图片。")
    if not alt_text.strip():
        raise ValueError("图片必须提供准确的 alt_text。")
    if w <= 0 or h <= 0:
        raise ValueError("图片区域宽高必须为正数。")
    if not 0 <= focal_x <= 1 or not 0 <= focal_y <= 1:
        raise ValueError("focal_x/focal_y 必须在 0–1 之间。")

    source_w, source_h = _image_size(source)
    if source_w <= 0 or source_h <= 0:
        raise ValueError(f"图片尺寸无效：{source}")
    source_ratio = source_w / source_h
    box_ratio = float(w) / float(h)

    if matte is not None:
        rect(slide, x, y, w, h, fill=matte, name=f"{name}.matte")

    if fit == "contain":
        if source_ratio >= box_ratio:
            draw_w = float(w)
            draw_h = draw_w / source_ratio
        else:
            draw_h = float(h)
            draw_w = draw_h * source_ratio
        draw_x = float(x) + (float(w) - draw_w) * focal_x
        draw_y = float(y) + (float(h) - draw_h) * focal_y
        picture = slide.shapes.add_picture(
            str(source), E(draw_x), E(draw_y), width=E(draw_w), height=E(draw_h)
        )
    else:
        picture = slide.shapes.add_picture(
            str(source), E(x), E(y), width=E(w), height=E(h)
        )
        if source_ratio > box_ratio:
            visible = box_ratio / source_ratio
            total_crop = 1.0 - visible
            left = min(max(focal_x - visible / 2.0, 0.0), total_crop)
            picture.crop_left = left
            picture.crop_right = total_crop - left
        elif source_ratio < box_ratio:
            visible = source_ratio / box_ratio
            total_crop = 1.0 - visible
            top = min(max(focal_y - visible / 2.0, 0.0), total_crop)
            picture.crop_top = top
            picture.crop_bottom = total_crop - top

    _set_picture_identity(picture, name, alt_text.strip())
    return picture


# ---------------------------------------------------------------- 装饰图元
def shape_at(slide, shape_type, x, y, w, h, fill=None, line=None, lw=1.0,
             name=None):
    shape = slide.shapes.add_shape(shape_type, E(x), E(y), E(w), E(h))
    if shape.shadow is not None:
        shape.shadow.inherit = False
    for effect in shape._element.iter(qn("a:effectRef")):
        effect.set("idx", "0")
    if fill is None:
        shape.fill.background()
    else:
        shape.fill.solid()
        shape.fill.fore_color.rgb = C(fill)
    if line is None:
        shape.line.fill.background()
    else:
        shape.line.color.rgb = C(line)
        shape.line.width = Pt(lw)
    if name:
        shape.name = name
    shape.text_frame.word_wrap = True
    return shape


def rect(slide, x, y, w, h, **kw):
    return shape_at(slide, MSO_SHAPE.RECTANGLE, x, y, w, h, **kw)


def rrect(slide, x, y, w, h, radius: float = 0.2, **kw):
    shape = shape_at(slide, MSO_SHAPE.ROUNDED_RECTANGLE, x, y, w, h, **kw)
    try:
        shape.adjustments[0] = float(radius)
    except Exception:
        pass
    return shape


def oval(slide, x, y, w, h, **kw):
    return shape_at(slide, MSO_SHAPE.OVAL, x, y, w, h, **kw)


def arrow_r(slide, x, y, w, h, **kw):
    return shape_at(slide, MSO_SHAPE.RIGHT_ARROW, x, y, w, h, **kw)


def arrow_d(slide, x, y, w, h, **kw):
    return shape_at(slide, MSO_SHAPE.DOWN_ARROW, x, y, w, h, **kw)


def arrow_u(slide, x, y, w, h, **kw):
    return shape_at(slide, MSO_SHAPE.UP_ARROW, x, y, w, h, **kw)


def tri_r(slide, x, y, w, h, **kw):
    """右向三角，用作流程指向。比连接线安全：不碰 <a:tailEnd>。"""
    return shape_at(slide, MSO_SHAPE.ISOSCELES_TRIANGLE, x, y, w, h, **kw)


def bg(slide, color: str, width_pt: float = 960.0, height_pt: float = 540.0):
    """满版背景。必须最先调用，否则会盖住已画内容。"""
    return rect(slide, 0, 0, width_pt, height_pt, fill=color, name="qa.bleed.background")


def hairline(slide, x, y, w, color="D6D0C6", name="qa.decor.rule"):
    return rect(slide, x, y, w, 1, fill=color, name=name)


# ---------------------------------------------------------------- 构建驱动
def build_from_contract(contract: dict, decor_for_slide=None, notes_for_slide=None,
                        font_latin: str = "Microsoft YaHei",
                        font_east_asian: str = "微软雅黑") -> Presentation:
    """按契约构建整册。

    decor_for_slide(slide, slide_no, regions_by_id) 在文字之前调用，用于画装饰。
    notes_for_slide(slide_no) 返回该页讲者备注字符串或 None。

    z 序：python-pptx 后添加的元素在上层，所以先装饰后文字，文字永远压在装饰之上。
    """
    canvas = contract.get("canvas", {})
    prs = new_presentation(canvas.get("width_pt", 960.0), canvas.get("height_pt", 540.0))

    for page in contract["slides"]:
        slide_no = int(page["slide"])
        slide = add_blank_slide(prs)
        regions = {r["id"]: r for r in page["regions"]}

        if decor_for_slide is not None:
            decor_for_slide(slide, slide_no, regions)

        for region in page["regions"]:
            add_text_region(slide, region, slide_no,
                            font_latin=font_latin, font_east_asian=font_east_asian)

        if notes_for_slide is not None:
            note = notes_for_slide(slide_no)
            if note:
                add_speaker_notes(slide, note)

    return prs


def bbox(regions: dict, ids: Iterable[str], pad: float = 14.0):
    """取若干文字区域的外接框，用于让装饰底板自动包住文字。

    直接手写底板坐标是「文字溢出色块」事故的主要来源：文字换行后变高，
    底板高度却是写死的。用这个函数让底板跟着文字走。
    """
    boxes = [regions[i]["box"] for i in ids]
    x0 = min(b["x_pt"] for b in boxes) - pad
    y0 = min(b["y_pt"] for b in boxes) - pad
    x1 = max(b["x_pt"] + b["width_pt"] for b in boxes) + pad
    y1 = max(b["y_pt"] + b["height_pt"] for b in boxes) + pad
    return x0, y0, x1 - x0, y1 - y0


# ---------------------------------------------------------------- 契约构造
SCENARIO_MINIMUMS = {
    "large-venue": {"title": 30.0, "body": 20.0, "label": 16.0, "footer": 10.0},
    "live": {"title": 28.0, "body": 18.0, "label": 14.0, "footer": 9.0},
    "hybrid": {"title": 26.0, "body": 16.0, "label": 12.0, "footer": 9.0},
    "reading": {"title": 24.0, "body": 14.0, "label": 11.0, "footer": 8.0},
}

ROLE_GROUPS = {
    "title": "title", "section-title": "title", "cover-title": "title",
    "body": "body", "card-title": "body", "callout": "body", "quote": "body",
    "code": "label", "label": "label", "caption": "label",
    "annotation": "label", "chart-label": "label",
    "footer": "footer", "source": "footer", "page-number": "footer",
}

# 容量升级阶梯。顺序即优先级：先改写，最后才在下限内微调字号。
# 必须以 block_release 结尾，否则预检判 OVERFLOW_POLICY_INVALID。
CANONICAL_OVERFLOW_POLICY = [
    "rewrite", "change_layout", "reallocate_space",
    "enlarge_region", "split_slide", "reduce_font_within_floor", "block_release",
]


def make_region(region_id, role, text, x, y, w, h=None, font_pt=20.0,
                scenario="large-venue", line_spacing=1.25, margins=(4, 8, 4, 8),
                color="16202B", bold=False, align="l", anchor="t",
                max_fill_ratio=0.82, min_gap_pt=None):
    """生成一条合规的文字区域契约。

    自动处理三件最容易写错的事：
      1. min_font_pt 按场景与角色组取下限（large-venue：标题 30 / 正文 20 /
         标注 16 / 页脚 10）；
      2. 框高自动抬到容量下限。写死框高是 TEXT_FILL_RATIO_HIGH 的主要来源 ——
         传 h=None 即按行数、行距、内边距和填充比例反算；
      3. overflow_policy 使用规范动作集并以 block_release 结尾。

    margins 顺序为 (top, right, bottom, left)。
    """
    group = ROLE_GROUPS.get(role, "body")
    floor = SCENARIO_MINIMUMS[scenario][group]
    lines = str(text).split("\n")
    top, right, bottom, left = margins

    # 预检把段落之间的额外间距也计入估算高度，这里必须一致，否则多段文字
    # 会在 TEXT_FILL_RATIO_HIGH 上失败。
    text_h = (len(lines) * float(font_pt) * float(line_spacing)
              + max(0, len(lines) - 1) * float(font_pt) * 0.25)
    capacity_h = text_h / float(max_fill_ratio) + top + bottom
    height = capacity_h if h is None else max(float(h), capacity_h)

    if min_gap_pt is None:
        min_gap_pt = {"title": 18, "body": 12, "label": 8, "footer": 6}[group]

    return {
        "id": region_id,
        "role": role,
        "text": text,
        "box": {"x_pt": float(x), "y_pt": float(y),
                "width_pt": float(w), "height_pt": round(height, 2)},
        "font_pt": float(font_pt),
        "min_font_pt": floor,
        "max_lines": len(lines),
        "margins_pt": {"top": top, "right": right, "bottom": bottom, "left": left},
        "line_spacing": float(line_spacing),
        "max_fill_ratio": float(max_fill_ratio),
        "min_gap_pt": min_gap_pt,
        "overflow_policy": list(CANONICAL_OVERFLOW_POLICY),
        "style": {"color": str(color).lstrip("#").upper(), "bold": bool(bold),
                  "align": align, "anchor": anchor},
    }


def make_contract(slides, canvas_w=960.0, canvas_h=540.0, scenario="large-venue"):
    """把 [{"slide": n, "regions": [...]}, ...] 包成完整契约。"""
    return {
        "schema_version": "ppt-layout-contract/1.0",
        "scenario": scenario,
        "canvas": {"width_pt": float(canvas_w), "height_pt": float(canvas_h)},
        "slides": slides,
    }
