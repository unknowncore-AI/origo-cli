"""Render native layouts inside an ordinary supervised execution, without models.

LibreOffice and TeX remain installed capabilities, not bundled dependencies.
The source directory supplies adjacent TeX inputs; generated files and the
LibreOffice profile belong to this job. PDF pages use the existing reader.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

from ._pdf_source import _signature, prepare_source
from ._storage import atomic_json


class RenderError(Exception):
    def __init__(self, code, message, missing=()):
        super().__init__(message)
        self.code, self.missing = code, list(missing)


def program(names, registered):
    for name in names:
        candidate = registered.get(name) or shutil.which(name)
        if candidate and Path(candidate).is_file():
            return str(candidate)
    # GUI launchers need not inherit a terminal's PATH. These are native
    # installation locations, while registered toolchains take precedence.
    candidates = []
    if 'soffice' in names:
        candidates.append(Path('/Applications/LibreOffice.app/Contents/MacOS/soffice'))
        for variable in ('PROGRAMFILES', 'PROGRAMFILES(X86)'):
            if os.environ.get(variable):
                candidates.append(Path(os.environ[variable]) / 'LibreOffice/program/soffice.exe')
    else:
        candidates.extend(Path('/Library/TeX/texbin') / name for name in names)
    return next((str(path) for path in candidates if path.is_file()), None)


def capture(source, destination):
    digest = hashlib.sha256()
    with source.open('rb') as reader, destination.open('xb') as writer:
        before = os.fstat(reader.fileno())
        while chunk := reader.read(1024 * 1024):
            digest.update(chunk)
            writer.write(chunk)
        after = os.fstat(reader.fileno())
    if _signature(before) != _signature(after):
        raise RenderError('source_changed', 'Source changed while preparing the layout; request a new preview')
    return digest.hexdigest()


def run(command, cwd, env):
    print('Rendering with ' + Path(command[0]).name, flush=True)
    # Inherit stdout/stderr and the supervisor's process group: logs stream
    # through Execution, and cancellation covers the formatter and children.
    outcome = subprocess.run(command, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                             creationflags=subprocess.CREATE_NO_WINDOW if os.name == 'nt' else 0,
                             check=False)
    if outcome.returncode:
        raise RenderError('formatter_failed', f'{Path(command[0]).name} exited {outcome.returncode}; see execution output')


def render(request):
    directory, source = Path(request['directory']), Path(request['source_path'])
    work = directory / 'output'
    work.mkdir()
    staged = directory / source.name
    revision = capture(source, staged)
    registered = request.get('program_paths', {})
    extension = request['extension']
    env = dict(os.environ)
    if extension in ('ppt', 'pptx', 'odp', 'doc', 'docx', 'odt', 'rtf', 'xls', 'xlsx', 'ods'):
        renderer = program(('libreoffice', 'soffice'), registered)
        if not renderer:
            raise RenderError('missing_dependency', 'Install LibreOffice or select a registered LibreOffice toolchain to preview document layouts', ['LibreOffice'])
        profile = directory / 'libreoffice-profile'
        command = [renderer, '-env:UserInstallation=' + profile.as_uri(), '--headless',
                   '--convert-to', 'pdf', '--outdir', str(work), str(staged)]
    else:
        with staged.open('rb') as stream:
            header = stream.read(4096).decode('utf-8', errors='replace')
        directive = re.search(r'^\s*%\s*!\s*TEX\s+program\s*=\s*(pdflatex|xelatex|lualatex)\b', header, re.I | re.M)
        engine = directive.group(1).lower() if directive else 'pdflatex'
        engine_program = program((engine,), registered)
        if not engine_program:
            raise RenderError('missing_dependency', f'Install {engine} or select a registered TeX toolchain', [engine])
        env['PATH'] = str(Path(engine_program).parent) + os.pathsep + env.get('PATH', '')
        renderer = program(('latexmk',), registered)
        options = ['-interaction=nonstopmode', '-halt-on-error', '-file-line-error', '-no-shell-escape']
        if renderer:
            # latexmk runs a command string. Pin the discovered executable even
            # when its registered filename differs from the conventional engine.
            executable = subprocess.list2cmdline([engine_program]) if os.name == 'nt' else shlex.quote(engine_program)
            engine_option = {'pdflatex': 'pdflatex', 'xelatex': 'pdfxelatex', 'lualatex': 'pdflualatex'}[engine]
            command = [renderer, {'pdflatex': '-pdf', 'xelatex': '-pdfxe', 'lualatex': '-pdflua'}[engine],
                       '-' + engine_option + '=' + executable + ' %O %S',
                       *options, '-outdir=' + str(work), str(staged)]
        else:
            renderer = engine_program
            command = [renderer, *options, '-output-directory=' + str(work), str(staged)]
        env['TEXMFOUTPUT'] = str(work)
        # Recursive TeX lookup keeps images, bibliography and input files next
        # to the source available, including when latexmk enters its output dir.
        env['TEXINPUTS'] = str(source.parent) + os.pathsep + env.get('TEXINPUTS', '')
        env['BIBINPUTS'] = str(source.parent) + os.pathsep + env.get('BIBINPUTS', '')
    run(command, source.parent, env)
    pdf = work / (source.stem + '.pdf')
    if not pdf.is_file():
        raise RenderError('pdf_missing', 'Formatter finished without producing its expected PDF; see execution output')
    with pdf.open('rb') as reader:
        if reader.read(5) != b'%PDF-':
            raise RenderError('invalid_pdf', 'Formatter output is not a PDF document')
    cache = Path(request['pdf_cache'])
    cache.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=cache, prefix='pdf-source-') as staging:
        record, _ = prepare_source({'source_path': str(pdf), 'output_dir': str(cache), 'staging': staging})
    # A derived PDF has no workspace-relative original PDF. Its original
    # presentation/TeX identity is carried by this render receipt instead.
    metadata = cache / '.pdf-sources' / (record['id'] + '.json')
    saved = json.loads(metadata.read_text(encoding='utf-8'))
    saved['original_path'] = None
    atomic_json(metadata, saved)
    return {'state': 'completed', 'pdf_source_id': record['id'], 'source_revision': revision,
            'source_path': request['source_name'], 'renderer': Path(renderer).name}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--request-file', type=Path)
    args = parser.parse_args()
    request = json.loads(args.request_file.read_text(encoding='utf-8')) if args.request_file else json.load(sys.stdin)
    try:
        result = render(request)
    except RenderError as error:
        result = {'state': 'unavailable' if error.code == 'missing_dependency' else 'failed',
                  'error': {'code': error.code, 'message': str(error)}}
        if error.missing:
            result['missing_dependencies'] = error.missing
    except (OSError, ValueError) as error:
        result = {'state': 'failed', 'error': {'code': 'render_failed', 'message': str(error)}}
    atomic_json(Path(request['directory']) / 'result.json', result)
    if result['state'] != 'completed':
        print(result['error']['message'], flush=True)
        raise SystemExit(1)
    print('PDF layout ready', flush=True)


if __name__ == '__main__':
    main()
