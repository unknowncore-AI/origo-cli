"""Explicit Universe bundle transport; the Rust repository owns all state writes.

HTTP endpoints are supplied by the caller, never discovered or published here.
The authenticated Host binds scope and owns staging paths for HTTP requests.
"""
from __future__ import annotations

from contextlib import contextmanager
import hashlib
import http.client
import json
import os
from pathlib import Path
import tempfile
from typing import Any, Iterable, Mapping
from urllib.parse import urlsplit

from .client import ObjectRef, UniverseClient, UniverseConflict, UniverseError

BUFFER_BYTES = 64 * 1024
BUNDLE_MEDIA_TYPE = "application/vnd.aros.universe-bundle+tar"
JSON_LIMIT = 16 * 1024 * 1024


class UniverseExchangeClient(UniverseClient):
    """Local CLI exchange plus origin-aware history; existing reads also work."""

    def export_bundle(
        self, refs: Iterable[ObjectRef], destination: str | Path, *,
        scope: Mapping[str, str] | None = None,
    ) -> dict[str, Any]:
        return self.request({"op": "export_bundle", "scope": self._scope(scope),
                             "refs": list(refs), "destination": str(Path(destination).absolute())})

    def import_bundle(
        self, source_path: str | Path, *, command_id: str, bundle_sha256: str,
        scope: Mapping[str, str] | None = None,
    ) -> dict[str, Any]:
        return self.request({"op": "import_bundle", "scope": self._scope(scope),
                             "source_path": str(Path(source_path).absolute()),
                             "command_id": command_id, "bundle_sha256": bundle_sha256})

    def bundle_refs(
        self, command_id: str, *, cursor: str | None = None, limit: int = 100,
        scope: Mapping[str, str] | None = None,
    ) -> dict[str, Any]:
        return self.request({"op": "bundle_refs", "scope": self._scope(scope),
                             "command_id": command_id, "cursor": cursor, "limit": limit})

class BundleHTTPClient:
    """Streaming client for A's Host routes, not an HTTP server or scheduler.

    base_url is the explicit authenticated bundle endpoint, e.g.
    https://peer.example/universe/bundles. Configuration headers stay in memory;
    redirects are rejected and remote error bodies are not echoed.
    """

    def __init__(
        self, base_url: str, *, headers: Mapping[str, str] | None = None,
        timeout: float = 120, max_bytes: int = 10 * 1024**3,
    ):
        endpoint = urlsplit(base_url)
        if (endpoint.scheme not in {"http", "https"} or not endpoint.hostname
                or endpoint.username is not None or endpoint.password is not None
                or endpoint.query or endpoint.fragment):
            raise ValueError("provide an HTTP(S) base endpoint without credentials, query or fragment")
        if timeout <= 0 or max_bytes <= 0:
            raise ValueError("timeout and max_bytes must be positive")
        self._endpoint = endpoint
        self._headers = dict(headers or {})
        reserved = {"host", "content-length", "transfer-encoding", "content-type",
                    "x-universe-bundle-sha256", "x-universe-command-id"}
        if any(key.lower() in reserved for key in self._headers):
            raise ValueError("configuration cannot replace bundle protocol headers")
        self.timeout = timeout
        self.max_bytes = max_bytes

    @contextmanager
    def _connection(self):
        kind = http.client.HTTPSConnection if self._endpoint.scheme == "https" else http.client.HTTPConnection
        connection = kind(self._endpoint.hostname, self._endpoint.port,
                          timeout=self.timeout, blocksize=BUFFER_BYTES)
        try:
            yield connection
        except (OSError, http.client.HTTPException, ValueError):
            # Endpoints, proxy errors and provider response bodies can contain
            # credentials. Preserve a useful code without copying those values.
            raise UniverseError("transport_error", "bundle HTTP transport failed") from None
        finally:
            connection.close()

    def _path(self, suffix: str) -> str:
        return self._endpoint.path.rstrip("/") + "/" + suffix

    @staticmethod
    def _status(response: http.client.HTTPResponse) -> None:
        if not 200 <= response.status < 300:
            code = "conflict" if response.status == 409 else "transport_error"
            kind = UniverseConflict if code == "conflict" else UniverseError
            raise kind(code, f"bundle HTTP request returned status {response.status}")

    @classmethod
    def _json(cls, response: http.client.HTTPResponse, *, envelope: bool = True) -> dict[str, Any]:
        cls._status(response)
        data = response.read(JSON_LIMIT + 1)
        if len(data) > JSON_LIMIT:
            raise UniverseError("transport_error", "bundle receipt exceeds 16 MiB")
        try:
            value = json.loads(data)
        except (ValueError, UnicodeError):
            raise UniverseError("transport_error", "bundle endpoint returned invalid JSON") from None
        if not envelope:
            if not isinstance(value, dict):
                raise UniverseError("transport_error", "bundle endpoint did not return a reference page")
            return value
        if not isinstance(value, dict) or value.get("ok") is not True or not isinstance(value.get("result"), dict):
            raise UniverseError("transport_error", "bundle endpoint did not return a success receipt")
        return value["result"]

    def bundle_refs(
        self, command_id: str, *, cursor: str | None = None, limit: int = 100,
        project_id: str | None = None,
    ) -> dict[str, Any]:
        payload = {"command_id": command_id, "limit": limit}
        if cursor is not None:
            payload["cursor"] = cursor
        if project_id is not None:
            payload["project_id"] = project_id
        with self._connection() as connection:
            connection.request("POST", self._path("refs"), body=json.dumps(payload).encode("utf-8"),
                               headers={**self._headers, "Content-Type": "application/json"})
            return self._json(connection.getresponse(), envelope=False)

    def prepare_export(self, refs: Iterable[ObjectRef]) -> dict[str, Any]:
        """POST /export -> {bundle_sha256, size_bytes, refs, ...}; no file paths."""
        refs = list(refs)
        if not 1 <= len(refs) <= 10_000:
            raise ValueError("select 1..10000 exact version refs")
        payload = json.dumps({"refs": refs}).encode("utf-8")
        with self._connection() as connection:
            connection.request("POST", self._path("export"), body=payload,
                               headers={**self._headers, "Content-Type": "application/json"})
            receipt = self._json(connection.getresponse())
        _digest(receipt.get("bundle_sha256"))
        size = receipt.get("size_bytes")
        if type(size) is not int or not 0 < size <= self.max_bytes or receipt.get("refs") != refs:
            raise UniverseError("integrity_error", "export receipt does not match selected refs or size limit")
        return receipt

    def download(self, bundle_sha256: str, destination: str | Path) -> dict[str, Any]:
        """GET /<sha256>, verify while streaming, install without overwriting."""
        _digest(bundle_sha256)
        destination = Path(destination).absolute()
        staged = None
        try:
            with self._connection() as connection:
                connection.request("GET", self._path(bundle_sha256), headers=self._headers)
                response = connection.getresponse()
                self._status(response)
                advertised = response.getheader("X-Universe-Bundle-SHA256")
                if advertised is not None and advertised != bundle_sha256:
                    raise UniverseError("integrity_error", "download response has a different digest pin")
                length = response.getheader("Content-Length")
                length = int(length) if length is not None else None
                if length is not None and not 0 <= length <= self.max_bytes:
                    raise UniverseError("integrity_error", "download exceeds configured size limit")
                with tempfile.NamedTemporaryFile(dir=destination.parent, prefix=".universe-", delete=False) as output:
                    staged = Path(output.name)
                    hasher = hashlib.sha256()
                    size = 0
                    while chunk := response.read(BUFFER_BYTES):
                        size += len(chunk)
                        if size > self.max_bytes:
                            raise UniverseError("integrity_error", "download exceeds configured size limit")
                        output.write(chunk)
                        hasher.update(chunk)
                    if (length is not None and length != size) or hasher.hexdigest() != bundle_sha256:
                        raise UniverseError("integrity_error", "download bytes do not match requested digest/size")
                    output.flush()
                    os.fsync(output.fileno())
            try:
                os.link(staged, destination)
            except FileExistsError:
                if destination.is_symlink() or not destination.is_file():
                    raise UniverseConflict("conflict", "download destination already exists") from None
                with destination.open("rb") as existing:
                    if _hash_file(existing) != (bundle_sha256, size):
                        raise UniverseConflict("conflict", "download destination already holds different bytes")
            _sync_directory(destination.parent)
            return {"destination": str(destination), "bundle_sha256": bundle_sha256, "size_bytes": size}
        finally:
            if staged is not None:
                staged.unlink(missing_ok=True)

    def upload(self, source_path: str | Path, *, command_id: str, bundle_sha256: str) -> dict[str, Any]:
        """POST /import with raw tar, digest/command headers; Host binds scope."""
        _digest(bundle_sha256)
        if not command_id.strip() or len(command_id) > 512 or not command_id.isascii() or any(ord(c) < 32 or ord(c) == 127 for c in command_id):
            raise ValueError("HTTP command_id must be 1..512 printable ASCII characters")
        with Path(source_path).open("rb") as source:
            digest, size = _hash_file(source)
            if digest != bundle_sha256 or size > self.max_bytes:
                raise UniverseError("integrity_error", "upload source does not match digest pin or size limit")
            source.seek(0)
            with self._connection() as connection:
                connection.request("POST", self._path("import"), body=source, headers={
                    **self._headers, "Content-Type": BUNDLE_MEDIA_TYPE, "Content-Length": str(size),
                    "X-Universe-Bundle-SHA256": bundle_sha256, "X-Universe-Command-ID": command_id,
                })
                receipt = self._json(connection.getresponse())
            if receipt.get("bundle_sha256") != bundle_sha256:
                raise UniverseError("integrity_error", "import receipt has a different digest pin")
            return receipt


def _digest(value: Any) -> None:
    if not isinstance(value, str) or len(value) != 64 or any(c not in "0123456789abcdef" for c in value):
        raise ValueError("a lowercase SHA-256 bundle pin is required")


def _hash_file(source) -> tuple[str, int]:
    hasher = hashlib.sha256()
    size = 0
    while chunk := source.read(BUFFER_BYTES):
        hasher.update(chunk)
        size += len(chunk)
    return hasher.hexdigest(), size


def _sync_directory(path: Path) -> None:
    if os.name == "posix":
        descriptor = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(descriptor)
        finally:
            os.close(descriptor)
