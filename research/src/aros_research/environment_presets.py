"""On-demand scientific software using the existing environment preparer."""
from __future__ import annotations

import json
import os
from pathlib import Path
import platform
import shutil
import sys
import tarfile
from typing import Mapping, Any
from zipfile import BadZipFile, ZipFile

from .environment_download import download as _download
from .environments import (
    PreparationError, _REQUEST_FIELDS, _installation_lock, _preparation_signature,
    _prepare_python, _run, _strings, _text, _write_json,
)
from .toolchain_environments import prepare_toolchain


SCIENCE_REQUIREMENTS = ("numpy", "scipy", "sympy", "matplotlib", "pandas")
TINYTEX_RELEASE = "2026.11"
# Change this revision for a new package composition; installed versions stay fixed.
TEX_PRESET_VERSION = "1"
TEX_REPOSITORY = "https://tlnet.yihui.org"
TEX_PACKAGES = (
    "latexmk", "latex-bin", "luatex", "luaotfload", "luatexja", "xetex",
    "ctex", "revtex", "siunitx", "pgfplots", "booktabs", "multirow",
    "makecell", "threeparttable", "setspace", "microtype", "caption", "enumitem",
    "float", "listings", "titlesec", "fancyhdr", "xurl", "bookmark", "cleveref",
    "tcolorbox", "algorithm2e", "needspace", "adjustbox", "tocloft", "natbib",
    "tex-gyre", "tex-gyre-math", "lm", "lm-math", "fontspec", "mathtools",
    "abstract", "eso-pic",
    "colortbl", "tikzfill", "pdfcol", "varwidth", "listingsutf8",
    "ifoddpage", "relsize", "textcase", "lineno",
)
TEX_FONTS = ({
    "id": "fandol", "version": "0.4",
    "url": "https://mirrors.ustc.edu.cn/CTAN/obsolete/fonts/fandol.zip",
    "files": {
        "fandol/FandolSong-Regular.otf": "fonts/opentype/public/fandol/FandolSong-Regular.otf",
        "fandol/FandolSong-Bold.otf": "fonts/opentype/public/fandol/FandolSong-Bold.otf",
        "fandol/FandolHei-Regular.otf": "fonts/opentype/public/fandol/FandolHei-Regular.otf",
        "fandol/FandolHei-Bold.otf": "fonts/opentype/public/fandol/FandolHei-Bold.otf",
        "fandol/FandolKai-Regular.otf": "fonts/opentype/public/fandol/FandolKai-Regular.otf",
        "fandol/FandolFang-Regular.otf": "fonts/opentype/public/fandol/FandolFang-Regular.otf",
        "fandol/README": "doc/fonts/fandol/README",
        "fandol/COPYING": "doc/fonts/fandol/COPYING",
    },
},)


def tinytex_asset(system: str, machine: str) -> str:
    """Match TinyTeX's published native archives, not a shell installer."""
    arch = machine.lower()
    if system == "Windows" and arch in {"amd64", "x86_64"}:
        target, extension = "windows", "exe"
    elif system == "Darwin" and arch in {"arm64", "aarch64", "x86_64", "amd64"}:
        target, extension = "darwin", "tar.xz"
    elif system == "Linux" and arch in {"arm64", "aarch64", "x86_64", "amd64"}:
        arch = "arm64" if arch in {"arm64", "aarch64"} else "x86_64"
        target, extension = "linux-" + arch, "tar.xz"
        if platform.libc_ver()[0] == "musl":
            if arch != "x86_64":
                raise ValueError("TinyTeX has no prebuilt Linux musl ARM64 archive")
            target = "linuxmusl-x86_64"
    else:
        raise ValueError(f"No TinyTeX preset for {system} {machine}; register an installed toolchain")
    return f"TinyTeX-1-{target}-v{TINYTEX_RELEASE}.{extension}"


def _tex_command(bin_dir: Path, name: str) -> list[str]:
    if os.name == "nt":
        if name == "tlmgr":
            return [str(bin_dir.parent.parent / "tlpkg/tlperl/bin/perl.exe"),
                    str(bin_dir.parent.parent / "texmf-dist/scripts/texlive/tlmgr.pl")]
        return [str(bin_dir / (name + ".exe"))]
    return [str(bin_dir / name)]


def _tex_bin(root: Path) -> Path:
    candidates = [path for path in (root / "bin").iterdir() if path.is_dir()]
    if len(candidates) != 1:
        raise PreparationError("The TinyTeX archive must contain one native binary directory")
    return candidates[0]


def _tex_environment(bin_dir: Path) -> dict[str, str]:
    env = os.environ.copy()
    for key in list(env):
        if key.startswith("TEXMF") or key in {"TEXINPUTS", "BIBINPUTS", "BSTINPUTS"}:
            del env[key]
    env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
    return env


def _install_tex_fonts(install: Path, cache: Path, bin_dir: Path, env: dict[str, str]) -> None:
    local = install / "texmf-local"
    for font in TEX_FONTS:
        archive = cache / f"{font['id']}-{font['version']}.zip"
        _download(font["url"], archive)
        try:
            with ZipFile(archive) as bundle:
                for source, relative in font["files"].items():
                    destination = local / relative
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    temporary = destination.with_suffix(destination.suffix + ".partial")
                    with bundle.open(source) as content, temporary.open("wb") as target:
                        shutil.copyfileobj(content, target)
                    temporary.replace(destination)
        except (BadZipFile, KeyError) as error:
            raise PreparationError(f"Cannot install {font['id']} fonts from {font['url']}: {error}") from error
    _run([*_tex_command(bin_dir, "mktexlsr"), str(local)], "TeX font registration", env=env)


def _install_tex(software: Path, cache: Path, *, offline: bool) -> Path:
    asset = tinytex_asset(platform.system(), platform.machine())
    platform_id = asset.removeprefix("TinyTeX-1-").split("-v", 1)[0]
    version = f"tinytex-{TINYTEX_RELEASE}-templates-{TEX_PRESET_VERSION}"
    root = software / "research-tex" / version / platform_id
    with _installation_lock(root.parent / (platform_id + ".lock")):
        if (root / "prepared.json").is_file():
            return root
        if offline:
            raise PreparationError("The research-tex preset is not installed; no_index prevents downloading it")
        if os.name != "nt" and shutil.which("perl") is None:
            raise PreparationError("TinyTeX needs Perl; install the platform's Perl and retry preparation")
        archive = cache / asset
        cache.mkdir(parents=True, exist_ok=True)
        _download(f"https://github.com/rstudio/tinytex-releases/releases/download/v{TINYTEX_RELEASE}/{asset}", archive)
        staging = root.parent / ("." + platform_id + ".preparing")
        staging.mkdir(exist_ok=True)
        extracted = staging / "extracted"
        if not extracted.exists():
            if os.name == "nt":
                _run([str(archive), "-y", "-o" + str(staging)], "TinyTeX extraction", cwd=staging)
            else:
                with tarfile.open(archive) as bundle:
                    bundle.extractall(staging, filter="data")
            extracted.touch()
        installations = [p for p in staging.iterdir() if (p / "bin").is_dir()]
        if len(installations) != 1:
            raise PreparationError("Cannot locate TinyTeX's installation in its archive")
        install = installations[0]
        bin_dir = _tex_bin(install)
        env = _tex_environment(bin_dir)
        manager = _tex_command(bin_dir, "tlmgr")
        _run([*manager, "option", "repository", TEX_REPOSITORY], "TeX repository selection", env=env)
        _run([*manager, "option", "docfiles", "0"], "TeX package configuration", env=env)
        _run([*manager, "option", "srcfiles", "0"], "TeX package configuration", env=env)
        _run([*manager, "update", "--self"], "TeX package manager setup", env=env)
        _run([*manager, "install", *TEX_PACKAGES], "TeX template dependency installation", env=env)
        _install_tex_fonts(install, cache, bin_dir, env)
        _run([*manager, "postaction", "install", "script", "xetex"], "XeTeX setup", env=env)
        packages = _run([*manager, "info", "--only-installed", "--data", "name,localrev,lcat-version"],
                        "TeX dependency inventory", env=env, capture=True)
        (install / "packages.lock").write_text(packages, encoding="utf-8")
        _write_json(install / "prepared.json", {
            "preset": "research-tex", "preset_version": TEX_PRESET_VERSION,
            "release": TINYTEX_RELEASE, "asset": asset, "repository": TEX_REPOSITORY,
            "fonts": list(TEX_FONTS),
        })
        install.replace(root)
        extracted.unlink()
        staging.rmdir()
    return root


def _prepare_tex(request: Mapping[str, Any]) -> dict:
    if request.get("base_python") or request.get("shared_base") or request.get("requirements") or request.get("requirements_files") or request.get("find_links"):
        raise ValueError("research-tex does not accept Python dependencies or a Python base")
    software = Path(_text(request.get("software_dir"), "software_dir")).resolve()
    cache = Path(_text(request.get("cache_dir"), "cache_dir")).resolve()
    if software.is_relative_to(Path(request["destination"]).resolve()):
        raise ValueError("The environment destination must not contain the shared software installation")
    root = _install_tex(software, cache, offline=request.get("no_index", False))
    bin_dir = _tex_bin(root)
    suffix = ".exe" if os.name == "nt" else ""
    programs = {name: (bin_dir / (name + suffix)).relative_to(root).as_posix()
                for name in ("latexmk", "lualatex", "xelatex", "pdflatex", "bibtex", "kpsewhich")}
    return prepare_toolchain({
        "kind": "toolchain", "id": request["id"], "version": request["version"],
        "destination": request["destination"], "root": str(root),
        **{key: request[key] for key in ("backend_id", "image_id") if key in request},
        "executables": programs, "path_entries": [bin_dir.relative_to(root).as_posix()],
        "writable_environment": {
            "TEXMFHOME": "texmf-home", "TEXMFVAR": "texmf-var",
            "TEXMFCONFIG": "texmf-config", "TEXMFCACHE": "texmf-var",
        },
    })


def prepare_preset(request: Mapping[str, Any]) -> dict:
    """Prepare once at a destination; reuse the exact published request there."""
    unknown = set(request) - _REQUEST_FIELDS - {"preset", "software_dir"}
    if unknown:
        raise ValueError(f"Unknown environment request fields: {', '.join(sorted(unknown))}")
    preset = request.get("preset")
    if preset not in {"scientific-python", "research-tex"}:
        raise ValueError("preset must be scientific-python or research-tex")
    destination = Path(_text(request.get("destination"), "destination")).resolve()
    for field in ("id", "version"):
        _text(request.get(field), field)
    if not isinstance(request.get("no_index", False), bool):
        raise ValueError("no_index must be a boolean")
    if preset == "scientific-python":
        python_request = {key: value for key, value in request.items() if key not in {"preset", "software_dir"}}
        python_request["requirements"] = [*SCIENCE_REQUIREMENTS, *_strings(request, "requirements")]
        return _prepare_python(python_request, preparation_request=request)
    signature = _preparation_signature(request)
    saved_request = destination / "preparation-request.json"
    with _installation_lock(destination.parent / (destination.name + ".lock")):
        if saved_request.is_file():
            if json.loads(saved_request.read_text(encoding="utf-8")) != signature:
                raise ValueError("This destination was prepared with a different request; select a new version and destination")
            return json.loads((destination / "environment-config.json").read_text(encoding="utf-8"))
        if destination.exists():
            raise FileExistsError(f"The environment destination already exists without a completed preset: {destination}")
        definition = _prepare_tex(request)
        _write_json(saved_request, signature)
        return definition
