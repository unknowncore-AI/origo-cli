#!/usr/bin/env python3
"""Render a PPTX to one PNG per slide through LibreOffice, so the pages can be looked at.

    python render_pages.py deck.pptx renders

LibreOffice differs slightly from PowerPoint in letter spacing, line height and
font fallback, and it does not render animations or SmartArt.
"""
from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def render(pptx: Path, out_dir: Path, dpi: int) -> list[Path]:
    out_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        profile = tmp_path / "lo-profile"
        profile.mkdir()
        proc = subprocess.run(
            ["soffice", f"-env:UserInstallation={profile.as_uri()}",
             "--headless", "--convert-to", "pdf", "--outdir", str(tmp_path), str(pptx)],
            capture_output=True, text=True, timeout=600,
        )
        pdfs = list(tmp_path.glob("*.pdf"))
        if proc.returncode != 0 or not pdfs:
            raise RuntimeError(f"soffice could not convert the file: {proc.stderr.strip() or proc.stdout.strip()}")
        proc = subprocess.run(
            ["pdftoppm", "-png", "-r", str(dpi), str(pdfs[0]), str(tmp_path / "page")],
            capture_output=True, text=True, timeout=600,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"pdftoppm failed: {proc.stderr.strip()}")
        pages = sorted(tmp_path.glob("page-*.png"),
                       key=lambda p: int(re.search(r"-(\d+)\.png$", p.name).group(1)))
        if not pages:
            raise RuntimeError("no page images were produced")
        for old in out_dir.glob("slide-*.png"):
            old.unlink()
        outputs = []
        for number, page in enumerate(pages, 1):
            target = out_dir / f"slide-{number:03d}.png"
            shutil.copyfile(page, target)
            outputs.append(target)
        return outputs


def main() -> int:
    parser = argparse.ArgumentParser(description="Render a PPTX to one PNG per slide through LibreOffice.")
    parser.add_argument("pptx", type=Path)
    parser.add_argument("out_dir", type=Path)
    parser.add_argument("--dpi", type=int, default=150)
    args = parser.parse_args()
    for program in ("soffice", "pdftoppm"):
        if shutil.which(program) is None:
            print(f"{program} is not available on this machine", file=sys.stderr)
            return 2
    try:
        pages = render(args.pptx, args.out_dir, args.dpi)
    except (RuntimeError, subprocess.TimeoutExpired) as error:
        print(str(error), file=sys.stderr)
        return 1
    for page in pages:
        print(page)
    return 0


if __name__ == "__main__":
    sys.exit(main())
