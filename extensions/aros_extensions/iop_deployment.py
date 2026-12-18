"""Deploy the publisher's IOP Runtime and generate its native AROS connector."""
from __future__ import annotations

from contextlib import contextmanager
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

from .packages import PackageError
from .registry import _secret
from .release_packages import archive_root
from .source_packages import _configure_servers


_UPGRADE_HANDOFF = """
import json, runpy, sys
from ai4instruments.iop.config import home_path, InstanceLock
home = home_path(None)
config = home / 'config.json'
if config.exists() and int(json.loads(config.read_text(encoding='utf-8')).get('port', 8765)) == 0:
    # Port zero is assigned only when the service starts. Its own instance lock
    # distinguishes an offline laboratory from a service still starting.
    lock = InstanceLock(home)
    lock.close()
else:
    runpy.run_path(sys.argv[1], run_name='__main__')
"""


def platform_name():
    system = {"Windows": "windows", "Darwin": "macos", "Linux": "linux"}.get(platform.system())
    machine = platform.machine().lower()
    arch = {"amd64": "x86_64", "x86_64": "x86_64", "aarch64": "arm64", "arm64": "arm64"}.get(machine)
    if not system or not arch:
        raise PackageError("IOP publishes Windows/macOS/Linux x86_64 and ARM64; select an existing or SSH installation on this host")
    return system + "-" + arch


def process_path(path):
    """Keep the same file, using the spelling Windows PowerShell understands."""
    path = Path(path)
    if os.name != "nt":
        return path
    spelling = str(path)
    if spelling[:8].upper() == "\\\\?\\UNC\\":
        candidate = Path("\\\\" + spelling[8:])
    elif re.match(r"^\\\\\?\\[A-Za-z]:\\", spelling):
        candidate = Path(spelling[4:])
    else:
        return path
    # Do not retarget verbatim-only names (for example a trailing dot).
    if candidate.samefile(path):
        return candidate
    raise PackageError("the installation path has no equivalent Windows process path")


@contextmanager
def installation_lock(path):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a+b") as stream:
        if os.name == "nt":
            import msvcrt
            stream.seek(0)
            if not stream.read(1):
                stream.write(b"0")
                stream.flush()
            stream.seek(0)
            try:
                msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
            except OSError as error:
                raise PackageError("IOP installation is already running on this host; retry when it completes") from error
            try:
                yield
            finally:
                stream.seek(0)
                msvcrt.locking(stream.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            import fcntl
            try:
                fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as error:
                raise PackageError("IOP installation is already running on this host; retry when it completes") from error
            try:
                yield
            finally:
                fcntl.flock(stream, fcntl.LOCK_UN)


def _command(argv, *, env, log):
    log.parent.mkdir(parents=True, exist_ok=True)
    try:
        with log.open("ab") as output:
            start = output.tell()
            result = subprocess.run(argv, env={**env, "PYTHONUTF8": "1", "PYTHONIOENCODING": "utf-8"}, stdin=subprocess.DEVNULL, stdout=output,
                                    stderr=subprocess.STDOUT, timeout=600,
                                    creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        if result.returncode:
            with log.open("rb") as output:
                output.seek(max(start, log.stat().st_size - 6000))
                tail = output.read().decode("utf-8", errors="replace")
            raise PackageError(f"IOP setup failed; log: {log}\n{tail}")
    except subprocess.TimeoutExpired as error:
        raise PackageError(f"IOP setup exceeded ten minutes; log: {log}") from error
    except OSError as error:
        raise PackageError(f"IOP setup could not start: {error}; log: {log}") from error


def bundled_windows_python(source, prefix):
    """Unpack IOP's interpreter without Windows tar.exe's ANSI path conversion."""
    archive = source / "runtime/python.tar.gz"
    if not archive.is_file():
        return None
    destination = prefix / "runtime/python"
    python = destination / "python.exe"
    if not python.is_file():
        destination.parent.mkdir(parents=True, exist_ok=True)
        try:
            with tempfile.TemporaryDirectory(prefix="python-", dir=destination.parent) as temporary:
                with tarfile.open(archive) as bundle:
                    bundle.extractall(temporary, filter="data")
                extracted = Path(temporary) / "python"
                if not (extracted / "python.exe").is_file():
                    raise PackageError("IOP's bundled archive has no Windows Python interpreter")
                extracted.rename(destination)
        except (OSError, tarfile.TarError) as error:
            raise PackageError("Could not unpack IOP's bundled Python: " + str(error)) from error
    return process_path(python)


def prepare_runtime(store, locator):
    target = platform_name()
    version = locator["version"]
    asset = locator["assets"].get(f"IOP-{version}-{target}.zip")
    if not asset:
        raise PackageError(f"IOP {version} has no published distribution for {target}")
    prefix = store.working_root / "System/software/iop" / (version + "-" + target)
    python = prefix / ("venv/Scripts/python.exe" if os.name == "nt" else "venv/bin/python")
    marker = prefix / "aros-installation.json"
    with installation_lock(prefix / ".install.lock"):
        if marker.is_file() and python.is_file():
            saved = json.loads(marker.read_text(encoding="utf-8"))
            same_id = ("asset_id" not in saved or "asset_id" not in asset
                       or saved["asset_id"] == asset["asset_id"])
            if same_id and saved.get("url") == asset["url"]:
                return process_path(python)
            raise PackageError("the published IOP asset changed; choose a new release instead of replacing a running installation")
        source = archive_root(store.root / ".sources", asset, timeout=600, max_bytes=2 * 1024**3)
        env = {key: value for key, value in os.environ.items()
               if key not in {"IOP_PYTHON", "IOP_ENDPOINT", "IOP_TOKEN", "PYTHONHOME", "PYTHONPATH", "VIRTUAL_ENV"}}
        prefix = process_path(prefix)
        # A failed pip install can leave Python without IOP. The publisher's
        # upgrade check imports IOP, so restart only an unpublished venv.
        if not marker.is_file() and (prefix / "venv").is_dir():
            shutil.rmtree(prefix / "venv")
        env.update(IOP_INSTALL_DIR=str(prefix), IOP_AGENT="1", IOP_DESKTOP="0")
        if os.name == "nt":
            bundled = bundled_windows_python(source, prefix)
            if bundled:
                env["IOP_PYTHON"] = str(bundled)
                wheels = source / "runtime/wheels"
                if wheels.is_dir():
                    env.update(PIP_NO_INDEX="1", PIP_FIND_LINKS=process_path(wheels).as_uri())
            env["AROS_IOP_INSTALL_SCRIPT"] = str(process_path(source / "install.ps1"))
            command = ["powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command",
                       "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); "
                       "$OutputEncoding=[Console]::OutputEncoding; & $env:AROS_IOP_INSTALL_SCRIPT"]
        else:
            command = ["sh", str(source / "install.sh")]
        # The upstream installer also initializes a default laboratory. Keep
        # that separate from the user's real laboratory, initialized below.
        with tempfile.TemporaryDirectory(prefix="iop-setup-") as temporary:
            env["IOP_HOME"] = temporary
            _command(command, env=env, log=prefix / "install.log")
        if not python.is_file():
            raise PackageError("IOP installer finished without its expected interpreter")
        marker.write_text(json.dumps({**asset, "version": version, "python": str(python)}, indent=2) + "\n", encoding="utf-8")
    return process_path(python)


def prepare_plugin(store, locator, destination, name, configuration):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", name):
        raise PackageError("provide a simple laboratory package name")
    mode = configuration.get("deployment", "local")
    if mode not in {"local", "existing", "remote", "ssh"}:
        raise PackageError("IOP deployment must be local, existing, remote or ssh")
    home = "" if mode == "remote" else configuration.get("lab_home", "").strip()
    if mode == "remote":
        endpoint = configuration.get("endpoint", "").strip()
        if not endpoint:
            raise PackageError("remote deployment requires the IOP service endpoint")
        token = _secret(configuration.get("IOP_TOKEN", ""))
    if mode == "existing" or mode == "remote" and configuration.get("iop_python"):
        python = Path(configuration.get("iop_python", "")).expanduser()
        if not python.is_absolute() or not python.is_file():
            raise PackageError("provide the absolute installed IOP Python path on this execution host")
    elif mode == "ssh":
        host = configuration.get("ssh_host", "").strip()
        if not re.fullmatch(r"(?:[A-Za-z0-9_][\w.-]*@)?[A-Za-z0-9_][\w.-]*", host, re.ASCII):
            raise PackageError("SSH deployment requires a configured host or user@host")
        if not shutil.which("ssh"):
            raise PackageError("SSH deployment requires an OpenSSH client on this execution host")
    else:
        python = prepare_runtime(store, locator)
    if mode == "local":
        home = home or str(store.working_root / "System/state/iop" / name)
        home = str(Path(home).expanduser().absolute())
        # The official init preserves an existing config. A new laboratory
        # asks the OS for a free port instead of competing for port 8765.
        env = {key: value for key, value in os.environ.items()
               if not key.startswith("IOP_") and key not in {"PYTHONHOME", "PYTHONPATH", "VIRTUAL_ENV"}}
        _command([str(python), "-m", "ai4instruments.iop", "--home", home, "init", "--port", "0"],
                 env=env, log=store.root / ".sources" / (name + "-setup.log"))
    connectors = [asset for filename, asset in locator["assets"].items() if re.fullmatch(r"IOP-Connect-[0-9.]+\.zip", filename)]
    if len(connectors) != 1:
        raise PackageError("the IOP release must contain one standalone Connect archive")
    connector = archive_root(store.root / ".sources", connectors[0])
    with tempfile.TemporaryDirectory(prefix="iop-connect-", dir=destination.parent) as temporary:
        output = Path(temporary) / "connection"
        command = [sys.executable, str(connector / "install.py"), "--name", name, "--output", str(output)]
        if mode == "ssh":
            command += ["--ssh", host, "--remote-iop", configuration.get("remote_iop") or "iop"]
        elif mode == "remote":
            command += ["--remote", endpoint, "--token-env", "IOP_TOKEN", "--iop-python", str(python)]
        else:
            command += ["--local", "--iop-python", str(python)]
        if home:
            command += ["--lab-home", home]
        env = {key: value for key, value in os.environ.items() if not key.startswith("IOP_")}
        env.update(PYTHONUTF8="1", PYTHONIOENCODING="utf-8")
        try:
            result = subprocess.run(command, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                                    encoding="utf-8", timeout=60, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            if result.returncode:
                raise PackageError("IOP connector generation failed: " + result.stderr[-2000:])
            generated = Path(json.loads(result.stdout)["research_os"])
            if not generated.resolve().is_relative_to(output.resolve()):
                raise PackageError("IOP connector output is outside its generation directory")
            shutil.copytree(generated, destination)
        except (OSError, ValueError, subprocess.TimeoutExpired) as error:
            raise PackageError("IOP connector could not be generated: " + str(error)) from error

    if mode == "remote":
        manifest_path = destination / "plugin.json"
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        manifest["mcpServers"] = _configure_servers(manifest["mcpServers"], {"IOP_TOKEN": token})
        manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    previous = configuration.get("iop_python")
    if mode == "local" and previous:
        previous = process_path(previous)
        managed = process_path(store.working_root) / "System/software/iop"
        if previous != python and previous.is_relative_to(managed):
            # Use the publisher's normal upgrade handoff. It leaves accepted
            # experiments running and stops only an idle service. The new
            # connector then starts the selected runtime with the same lab.
            asset = locator["assets"][f"IOP-{locator['version']}-{platform_name()}.zip"]
            source = archive_root(store.root / ".sources", asset, timeout=600, max_bytes=2 * 1024**3)
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith("IOP_") and key not in {"PYTHONHOME", "PYTHONPATH", "VIRTUAL_ENV"}}
            env["IOP_HOME"] = home
            _command([str(previous), "-c", _UPGRADE_HANDOFF, str(process_path(source / "scripts/prepare_iop_upgrade.py"))],
                     env=env, log=store.root / ".sources" / (name + "-setup.log"))

