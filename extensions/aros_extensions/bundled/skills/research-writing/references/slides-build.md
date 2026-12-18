# Building slides

The tools are in the `slides/` folder of this Skill. `<skill-dir>` below is the
folder of this Skill's `SKILL.md`, as returned by `extensions.read`. Keep the
research working directory as the current directory and write the deck there.

## PPTX

**New deck.** Build with `slides/pptx_builder.py`, a thin layer over
python-pptx that sets Latin and East Asian fonts together, turns automatic
shrinking off and writes whole-number geometry. Positions are in points on a
960 x 540 slide.

```python
import sys; sys.path.insert(0, "<skill-dir>/slides")
from pptx_builder import (new_presentation, add_blank_slide, add_text_region,
    add_picture_region, add_speaker_notes, make_region, make_contract,
    build_from_contract, bg, rect, rrect, oval, arrow_r, hairline, bbox)

prs = new_presentation(960, 540)
slide = add_blank_slide(prs)
bg(slide, "F4F2EC", 960, 540)
title = make_region("s01.title", "title",
                    "After 50 cycles the delaminated area is 16%,\ndown from 31%",
                    54, 48, 852, font_pt=30, scenario="live")
add_text_region(slide, title, 1)
add_picture_region(slide, "figures/area.png", 54, 150, 560, 320,
                   fit="contain", alt_text="Delaminated area by group")
add_speaker_notes(slide, "Say the number and what it is compared with.")
prs.save("deck.pptx")
```

- `make_region(id, role, text, x, y, w, font_pt=..., scenario=...)` describes
  one text box. Break a long text yourself with `\n`: the height is computed
  from the lines you give, and nothing wraps or shrinks by itself. `role` is
  one of title, cover-title, section-title, body, callout, label, caption,
  annotation, footer, source, page-number. `scenario` is `large-venue`, `live`,
  `hybrid` or `reading` and sets the minimum font size.
- `make_contract(slides, 960, 540, scenario=...)` collects the regions of all
  slides into one layout file; `build_from_contract(layout, decor_for_slide,
  notes_for_slide)` builds the whole deck from it. Draw backgrounds and panels
  in `decor_for_slide`, so text always sits on top.
- `bbox(regions, ids)` returns the box around several text regions; size a
  panel from it instead of typing its coordinates.

**Starting point.** `python <skill-dir>/slides/pptx_starter.py --output
deck.pptx --contract layout_contract.json` writes a four-slide deck and its
layout file. For a customized deck, copy the complete `slides/` folder into
the Session's `scripts/` area, then edit its `pptx_starter.py` and `theme.json`.
Keep `pptx_builder.py` beside them. Run the copied script from the research
working directory so output and figure paths stay relative to the project.

**Existing deck or an institutional template.** Edit it in place with
python-pptx on a copy. Find objects by shape name, placeholder type or their
text, not by coordinates. Keep the master, layouts and theme. Preserve page
count and order when the assignment requires them; otherwise restructure or
split a crowded slide. Under a fixed page count, shorten or rearrange content.

PptxGenJS is a sound alternative when the project already uses JavaScript;
avoid `#` or 8-digit colours and reused option objects there.

## Will the text fit?

```sh
python <skill-dir>/slides/text_fit.py layout_contract.json --output fit.json
```

Run it on the layout file before building. It wraps each text at its font size
and lists the regions that overflow, overlap, or use a font below the minimum
for the setting. Fix by shortening the text, widening the region or splitting
the slide. Do not shrink the font below the minimum.

## Look at the pages

```sh
python <skill-dir>/slides/render_pages.py deck.pptx renders
```

This writes `renders/slide-001.png` and so on through LibreOffice. Open each
image with the image reader and look: is anything cut off, overlapping,
unreadable, misaligned, or missing a glyph? Creating the images is not looking
at them. LibreOffice differs slightly from PowerPoint in spacing and font
fallback and does not show animations; say so when PowerPoint fidelity matters
and it could not be confirmed.

On Windows with PowerPoint installed, use its native renderer:

```powershell
powershell -NoProfile -File "<skill-dir>/slides/render_powerpoint.ps1" -Pptx deck.pptx -OutDir renders
```

It uses an already open deck or opens the file read-only, and writes the same
numbered PNGs. It leaves existing presentations open without saving changes.

Two measurements help where the eye is unsure:

```sh
python <skill-dir>/slides/measure_render.py deck.pptx layout_contract.json --output measure.json
python <skill-dir>/slides/contrast.py deck.pptx layout_contract.json --output contrast.json
```

The first reads where the text actually landed in the rendering and lists text
that runs past its region. The second computes the contrast between each text
and the fill under it; light text that runs off its dark panel is invisible on
a projector. Both need the layout file. After a change, look again only at the
slides it touched.

## HTML

`slides/presentation.html` is a self-contained starter: one file, relative
assets, keyboard navigation, a print style. Keep fonts and scripts local; fix
the slide ratio; each slide must show completely without scrolling. Reveal.js
or Quarto are fine when their features are needed. Look at the result in a real
browser at the size it will be shown.

## LaTeX Beamer

`slides/presentation-beamer.tex` is a 16:9 bilingual starter. Use XeLaTeX for
Chinese or mixed text. One conclusion per frame; keep only the steps of a
derivation the audience needs and move the full proof to an appendix. Do not
answer an overfull frame with `\tiny` or `\resizebox`; split it. Compile as for
a manuscript ([TeX environment and build](tex-environment.md)) and look at the
PDF pages.

## Figures, formulas and data

- Draw charts from data with a script and keep the script with the deck. Export
  SVG, PDF or a high-resolution PNG. Use a native PPTX chart only when the
  audience must edit the numbers.
- Keep a formula's LaTeX source. In PPTX place it as a vector (SVG or EMF); in
  HTML render it with a local MathJax or KaTeX.
- The same number, term and conclusion must read the same in every format made
  from one talk.

## What is needed on the machine

python-pptx and Pillow to build; LibreOffice (`soffice`) and `pdftoppm` to
render; pdfplumber for `measure_render.py`; a browser for HTML; TeX for Beamer.
Probe only what the task needs. `slides/environment-request.example.json`
prepares the Python packages through `job`. When a renderer is missing, deliver
the editable deck and say which pages could not be looked at.

## Deliver

The deck in its main format, with the script and figures needed to rebuild it.
Say in a sentence what was made and anything the reader should know before
using it: a font that may fall back, pages not viewed in PowerPoint.
