"""Fetch repository versions as ordinary package files, without running them."""
from __future__ import annotations

import hashlib
from http.client import HTTPException
import json
import os
from pathlib import Path, PurePosixPath, PureWindowsPath
import re
import shutil
import signal
import stat
import subprocess
import tarfile
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.parse import quote, unquote, urlsplit, urlunsplit
from urllib.request import Request, urlopen
import zipfile

from .packages import PackageError, PackageUnavailable


class RepositoryMetadataTooLarge(PackageError):
    """Discovery must use the complete archive when an index cannot be read."""


class SourceCacheMiss(LookupError):
    pass


def metadata_unavailable(error):
    """A public download can still work when metadata cannot be used."""
    if isinstance(error, RepositoryMetadataTooLarge):
        return True
    if isinstance(error, HTTPError):
        return error.code in {403, 429} or 500 <= error.code < 600
    if isinstance(error, (URLError, TimeoutError, ConnectionError, HTTPException)):
        return True
    return bool(error.__cause__ and metadata_unavailable(error.__cause__))


class RepositoryCache:
    def __init__(self, root: Path, *, timeout: float = 45, max_bytes: int = 128 * 1024 * 1024,
                 ttl: float = 1800, workspace: Path | None = None, source_workspace: str | None = None,
                 cache_only: bool = False):
        self.root = Path(root)
        self.timeout, self.max_bytes, self.ttl = timeout, max_bytes, ttl
        self.workspace = Path(workspace) if workspace is not None else None
        self.cache_only = cache_only
        self.source_workspace = self._source_path(source_workspace) if source_workspace is not None else None
        if not self.cache_only:
            self.root.mkdir(parents=True, exist_ok=True)

    @staticmethod
    def _source_path(value):
        if value.startswith("\\\\?\\UNC\\"):
            value = "\\\\" + value[8:]
        elif value.startswith("\\\\?\\"):
            value = value[4:]
        return PureWindowsPath(value) if PureWindowsPath(value).is_absolute() else Path(value)

    def local_path(self, url: str) -> Path:
        parsed = urlsplit(url)
        value = unquote(parsed.path)
        if parsed.netloc and parsed.netloc != "localhost":
            value = "//" + unquote(parsed.netloc) + value
        elif re.match(r"^/[A-Za-z]:(?:/|$)", value):
            value = value[1:]
        source = self._source_path(value)
        if self.source_workspace is not None and self.workspace is not None:
            try:
                relative = source.relative_to(self.source_workspace)
            except ValueError as error:
                raise PackageError("local extension sources must be inside the research workspace") from error
            return self.workspace.joinpath(*relative.parts)
        return Path(source)

    def source_url(self, path: Path) -> str:
        if self.source_workspace is not None and self.workspace is not None:
            try:
                relative = path.relative_to(self.workspace)
            except ValueError as error:
                raise PackageError("local extension sources must be inside the research workspace") from error
            return self.source_workspace.joinpath(*relative.parts).as_uri()
        return path.as_uri()

    def resolve(self, url: str) -> dict:
        """Parse a repository link; GitHub ref/path ambiguity resolves on fetch."""
        url = str(url).strip()
        parsed = urlsplit(url)
        if PureWindowsPath(url).is_absolute():
            return {"repository": self._source_path(url).as_uri(), "path": "", "url": url}
        if not parsed.scheme:
            path = Path(url).expanduser().absolute()
            return {"repository": self.source_url(path), "path": "", "url": url}
        if parsed.scheme == "file":
            return {"repository": urlunsplit(parsed._replace(fragment="", query="")),
                    "ref": unquote(parsed.fragment) or None, "path": "", "url": url}
        if parsed.scheme not in {"https", "http", "ssh", "git"}:
            raise PackageError("provide a Git repository or a GitHub directory URL")
        if parsed.password or (parsed.username and parsed.scheme != "ssh"):
            raise PackageError("use a repository URL without embedded credentials")
        parts = [unquote(part) for part in parsed.path.strip("/").split("/") if part]
        if parsed.hostname in {"github.com", "www.github.com"}:
            if len(parts) < 2:
                raise PackageError("GitHub URL requires an owner and repository")
            repository = "https://github.com/" + parts[0] + "/" + parts[1].removesuffix(".git")
            value = {"repository": repository, "path": "", "url": url}
            if len(parts) > 2:
                if parts[2] not in {"tree", "blob"} or len(parts) < 4:
                    raise PackageError("use the GitHub repository or directory link")
                value.update(ref=parts[3], path="/".join(parts[4:]),
                             _github_tail=parts[3:], _github_blob=parts[2] == "blob")
            elif parsed.fragment:
                value["ref"] = unquote(parsed.fragment)
            return value
        return {"repository": urlunsplit(parsed._replace(fragment="", query="")),
                "ref": unquote(parsed.fragment) or None, "path": "", "url": url}

    def snapshot(self, locator: dict, *, refresh: bool = False) -> dict:
        locator = self._local_locator(locator)
        repository = locator["repository"]
        ref = locator.get("revision") or locator.get("ref") or "HEAD"
        path = self._relative(locator.get("path", ""))
        key = hashlib.sha256(json.dumps([ref, path, locator.get("_github_tail")]).encode()).hexdigest()
        cache = self.root / hashlib.sha256(repository.encode()).hexdigest()
        selected = cache / (key + ".json")
        cached = self._read(selected)
        fixed = bool(re.fullmatch(r"[0-9a-fA-F]{40,64}", str(ref)))
        if fixed and (cache / ref).is_dir():
            return self._result(locator, cache / ref, ref, path)
        if cached and (self.cache_only or fixed or not refresh and time.time() - cached["fetched_at"] < self.ttl):
            root = cache / cached["revision"]
            if root.is_dir():
                return self._result(locator, root, cached["revision"], cached["path"])
        if self.cache_only:
            raise SourceCacheMiss(repository)
        cache.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="fetch-", dir=cache) as temporary:
            temporary = Path(temporary)
            exported = temporary / "files"
            exported.mkdir()
            if urlsplit(repository).hostname == "github.com":
                revision, path = self._github(locator, ref, path, cache, temporary, exported, fixed)
            else:
                revision, path = self._git_repository(repository, ref, path, temporary, exported)
            target = cache / revision
            if not target.exists():
                try:
                    exported.rename(target)
                except OSError:
                    if not target.is_dir():
                        raise
            value = {"revision": revision, "path": path, "fetched_at": time.time()}
            self._write(selected, value)
        return self._result(locator, target, revision, path)

    def _local_locator(self, locator):
        parsed = urlsplit(locator["repository"])
        if parsed.scheme != "file":
            return locator
        directory = self.local_path(locator["repository"])
        root = next((parent for parent in (directory, *directory.parents)
                     if (parent / ".git").exists()), directory)
        path = self._relative((directory.relative_to(root) / locator.get("path", "")).as_posix())
        return {**locator, "repository": self.source_url(root), "path": path}

    def _result(self, locator, root, revision, path):
        selected = root / path
        if selected.is_file():
            path = selected.parent.relative_to(root).as_posix()
            path = "" if path == "." else path
        elif not selected.is_dir():
            raise PackageError(f"repository directory does not exist: {path}")
        return {"repository": locator["repository"], "revision": revision, "root": root,
                "path": path, "url": locator.get("url", locator["repository"])}

    def _github(self, locator, ref, path, cache, temporary, exported, fixed):
        slug = urlsplit(locator["repository"]).path.strip("/")
        archive = temporary / "source.zip"
        revision = None
        try:
            try:
                revision, path = self._github_version(locator, ref, path, fixed)
            except (PackageError, HTTPError) as error:
                if not metadata_unavailable(error):
                    raise
                revision, path = self._github_archive_version(locator, ref, path, archive)
            if (cache / revision).is_dir():
                return revision, path
            if not archive.is_file():
                self._download(f"https://codeload.github.com/{slug}/zip/" + quote(revision, safe=""), archive)
        except (PackageError, HTTPError) as error:
            if (not metadata_unavailable(error) or shutil.which("git") is None
                    or revision is None and locator.get("_github_tail")):
                raise
            return self._git_repository(locator["repository"], revision or ref, path, temporary, exported)
        self._extract(archive, exported, strip_root=True)
        return revision, path

    def _github_archive_version(self, locator, ref, path, archive):
        slug = urlsplit(locator["repository"]).path.strip("/")
        tail = locator.get("_github_tail")
        candidates = [(ref, path)] if not tail else [
            ("/".join(tail[:length]), "/".join(tail[length:]))
            for length in range(1, len(tail) + 1)]
        for candidate, candidate_path in candidates:
            try:
                self._download(f"https://codeload.github.com/{slug}/zip/" + quote(candidate, safe=""), archive)
            except (PackageError, HTTPError) as error:
                cause = error.__cause__ if isinstance(error, PackageError) else error
                if tail and isinstance(cause, HTTPError) and cause.code == 404:
                    continue
                raise
            try:
                with zipfile.ZipFile(archive) as bundle:
                    revision = bundle.comment.decode("ascii").strip()
            except (zipfile.BadZipFile, UnicodeDecodeError) as error:
                raise PackageError("GitHub did not return a repository archive") from error
            # GitHub includes the exact commit in its Git-generated ZIP comment.
            # Keep that version so an install cannot silently follow a newer HEAD.
            if not re.fullmatch(r"[0-9a-f]{40,64}", revision):
                raise PackageError("GitHub archive does not identify its source commit")
            return revision, self._relative(candidate_path)
        raise PackageError("GitHub branch or version was not found")

    def _github_version(self, locator, ref, path, fixed):
        if fixed:
            return ref, path
        slug = urlsplit(locator["repository"]).path.strip("/")
        api = f"https://api.github.com/repos/{slug}"
        tail = locator.get("_github_tail") if not fixed else None
        candidates = [(ref, path)]
        if tail:
            candidates = [("/".join(tail[:length]), "/".join(tail[length:]))
                          for length in range(1, len(tail) + 1)]
        revision = None
        for candidate, candidate_path in candidates:
            try:
                # Resolving a version needs its identity, not changed files and
                # patches, which can make an otherwise small lookup enormous.
                info = self._json_url(api + "/commits/" + quote(candidate, safe=""), sha_only=True)
            except (HTTPError, PackageUnavailable) as error:
                cause = error.__cause__ if isinstance(error, PackageUnavailable) else error
                if isinstance(cause, HTTPError):
                    if cause.code in {404, 422}:
                        if tail:
                            continue
                        raise PackageError(f"repository version could not be read (HTTP {cause.code})") from cause
                    raise PackageUnavailable(f"repository version could not be read (HTTP {cause.code})") from cause
                raise
            revision, path = info["sha"], self._relative(candidate_path)
            break
        if revision is None:
            raise PackageError("GitHub branch or version was not found")
        return revision, path

    def fetch_archive(self, url: str, destination: Path) -> Path:
        """Download a ZIP/tar package into its complete, single-root destination."""
        destination = Path(destination)
        destination.mkdir(parents=True, exist_ok=True)
        if any(destination.iterdir()):
            raise PackageError("archive destination must be empty")
        with tempfile.TemporaryDirectory(prefix="archive-", dir=destination.parent) as temporary:
            archive = Path(temporary) / "package"
            extracted = Path(temporary) / "files"
            extracted.mkdir()
            self._download(url, archive)
            self._extract(archive, extracted)
            children = list(extracted.iterdir())
            package = children[0] if len(children) == 1 and children[0].is_dir() else extracted
            for child in package.iterdir():
                child.rename(destination / child.name)
        return destination

    def _extract(self, archive, exported, *, strip_root=False):
        if not zipfile.is_zipfile(archive):
            try:
                with tarfile.open(archive) as bundle:
                    total = 0
                    for item in bundle:
                        total += item.size
                        self._check_size(total)
                        relative = self._archive_path(item.name, strip_root=strip_root)
                        if relative is None:
                            continue
                        target = exported / relative
                        if item.isdir():
                            target.mkdir(parents=True, exist_ok=True)
                        elif item.isfile():
                            target.parent.mkdir(parents=True, exist_ok=True)
                            with bundle.extractfile(item) as source, target.open("wb") as output:
                                shutil.copyfileobj(source, output)
                            target.chmod(0o755 if item.mode & 0o111 else 0o644)
                        else:
                            raise PackageError("repository contains a link or special file: " + str(relative))
                return
            except tarfile.TarError as error:
                raise PackageError("package download is not a ZIP or tar archive") from error
        try:
            with zipfile.ZipFile(archive) as bundle:
                entries = bundle.infolist()
                self._check_size(sum(item.file_size for item in entries))
                for item in entries:
                    relative = self._archive_path(item.filename, strip_root=strip_root)
                    if relative is None:
                        continue
                    mode = item.external_attr >> 16
                    if stat.S_ISLNK(mode):
                        raise PackageError("repository contains a symbolic link: " + str(relative))
                    target = exported / relative
                    if item.is_dir():
                        target.mkdir(parents=True, exist_ok=True)
                    else:
                        target.parent.mkdir(parents=True, exist_ok=True)
                        with bundle.open(item) as source, target.open("wb") as output:
                            shutil.copyfileobj(source, output)
                        target.chmod(0o755 if mode & 0o111 else 0o644)
        except zipfile.BadZipFile as error:
            raise PackageError("repository download is not a ZIP archive") from error

    def _git_repository(self, repository, ref, path, temporary, exported):
        if shutil.which("git") is None:
            raise PackageError("Git is required for this repository host; GitHub links work without it")
        git_root = temporary / "repository.git"
        self._git(["init", "--bare", str(git_root)], temporary)
        if urlsplit(repository).scheme == "file":
            repository = self.local_path(repository).as_uri()
        self._git(["fetch", "--quiet", "--depth=1", "--no-tags", repository, ref], git_root, bounded=True)
        revision = self._git(["rev-parse", "FETCH_HEAD"], git_root).decode().strip()
        archive = temporary / "source.tar"
        self._git(["archive", "--format=tar", "--output=" + str(archive), revision], git_root,
                  bounded=True, watch=temporary)
        self._extract(archive, exported)
        return revision, path

    def _git(self, arguments, cwd, *, bounded=False, watch=None):
        environment = {**os.environ, "GIT_TERMINAL_PROMPT": "0"}
        command = ["git", "-c", "core.hooksPath=" + os.devnull, *arguments]
        try:
            if not bounded:
                result = subprocess.run(command, cwd=cwd, env=environment, capture_output=True, timeout=self.timeout)
            else:
                with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors:
                    process = subprocess.Popen(command, cwd=cwd, env=environment, stdout=output, stderr=errors,
                                               start_new_session=os.name != "nt")
                    deadline = time.monotonic() + self.timeout
                    try:
                        while process.poll() is None:
                            if time.monotonic() >= deadline:
                                raise PackageError("repository download timed out")
                            self._check_size(self._directory_size(Path(watch or cwd)))
                            time.sleep(0.05)
                        output.seek(0)
                        errors.seek(0)
                        result = subprocess.CompletedProcess(command, process.returncode, output.read(), errors.read(8192))
                    finally:
                        if process.poll() is None:
                            if os.name == "nt":
                                subprocess.run(["taskkill", "/F", "/T", "/PID", str(process.pid)], capture_output=True)
                            else:
                                os.killpg(process.pid, signal.SIGKILL)
                            process.wait()
            if result.returncode:
                message = result.stderr.decode("utf-8", errors="replace").strip()
                raise PackageError("repository could not be read: " + message[:1000])
            return result.stdout
        except subprocess.TimeoutExpired as error:
            raise PackageError("repository operation timed out") from error

    def _json_url(self, url, *, max_bytes=1024 * 1024, sha_only=False):
        if self.cache_only:
            raise SourceCacheMiss(url)
        accept = "application/vnd.github.sha" if sha_only else "application/vnd.github+json"
        request = Request(url, headers={"Accept": accept, "User-Agent": "Agentic-Research-OS"})
        try:
            with urlopen(request, timeout=self.timeout) as response:
                content = response.read(max_bytes + 1)
        except (OSError, HTTPException) as error:
            raise PackageUnavailable("repository metadata could not be read: " + str(error)) from error
        if len(content) > max_bytes:
            raise RepositoryMetadataTooLarge("repository metadata is too large")
        try:
            return {"sha": content.decode("ascii").strip()} if sha_only else json.loads(content)
        except ValueError as error:
            raise PackageError("repository metadata could not be read: " + str(error)) from error

    def _download(self, url, target):
        if self.cache_only:
            raise SourceCacheMiss(url)
        request = Request(url, headers={"User-Agent": "Agentic-Research-OS"})
        deadline = time.monotonic() + self.timeout
        total = 0
        try:
            response = urlopen(request, timeout=self.timeout)
        except (OSError, HTTPException) as error:
            if urlsplit(url).scheme == "file":
                raise
            raise PackageUnavailable("repository download failed: " + str(error)) from error
        with response, target.open("wb") as output:
            while True:
                try:
                    chunk = response.read(64 * 1024)
                except (OSError, HTTPException) as error:
                    if urlsplit(url).scheme == "file":
                        raise
                    raise PackageUnavailable("repository download failed: " + str(error)) from error
                if not chunk:
                    break
                total += len(chunk)
                self._check_size(total)
                if time.monotonic() > deadline:
                    raise PackageUnavailable("repository download timed out")
                output.write(chunk)

    def _check_size(self, size):
        if size > self.max_bytes:
            raise PackageError("repository exceeds the download size limit")

    @staticmethod
    def _directory_size(root):
        total = 0
        for item in root.rglob("*"):
            try:
                total += item.stat().st_size if item.is_file() else 0
            except FileNotFoundError:
                pass  # Git renames its temporary pack and lock files during fetch.
        return total

    @staticmethod
    def _relative(path):
        path = str(path).replace("\\", "/")
        value = PurePosixPath(path)
        if value.is_absolute() or ".." in value.parts or any(":" in part for part in value.parts):
            raise PackageError("repository path must stay inside its directory")
        return "" if value.as_posix() == "." else value.as_posix()

    @classmethod
    def _archive_path(cls, path, *, strip_root=False):
        value = PurePosixPath(cls._relative(path))
        parts = value.parts[1:] if strip_root else value.parts
        if not parts or ".git" in parts:
            return None
        return PurePosixPath(*parts)

    @staticmethod
    def _read(path):
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except (FileNotFoundError, ValueError):
            return None

    @staticmethod
    def _write(path, value):
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as output:
            json.dump(value, output)
        os.replace(output.name, path)


def fetch_archive(url: str, destination: Path, *, timeout: float = 45,
                  max_bytes: int = 128 * 1024 * 1024) -> Path:
    return RepositoryCache(Path(destination).parent, timeout=timeout, max_bytes=max_bytes).fetch_archive(url, destination)

