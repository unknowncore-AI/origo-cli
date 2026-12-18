from __future__ import annotations

from dataclasses import dataclass
import json
import os
from pathlib import Path
import re


DOMAINS = frozenset({"research", "ttcs", "dreaming", "knowledge", "long_memory", "continuation", "libraries"})


class StorageConfigurationError(ValueError):
    """Invalid or incomplete server-owned storage configuration, without secrets."""


@dataclass(frozen=True)
class StorageConfig:
    kind: str = "sqlite"
    connection_ref: str | None = None
    namespace: str | None = None
    tls_mode: str = "verify-full"
    tls_ca_file: str | None = None
    connect_timeout_ms: int = 5000
    operation_timeout_ms: int = 30000
    deployment_id: str | None = None

    def __post_init__(self):
        if self.kind not in {"sqlite", "postgres"}:
            raise StorageConfigurationError("Storage kind must be sqlite or postgres")
        if self.kind == "postgres":
            if not isinstance(self.connection_ref, str) or not re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*", self.connection_ref):
                raise StorageConfigurationError("connection_ref must name an environment variable")
            if not isinstance(self.namespace, str) or not re.fullmatch(r"aros_[0-9a-f]{32}", self.namespace):
                raise StorageConfigurationError("PostgreSQL requires the server-derived owner namespace")
        if self.tls_mode not in {"verify-full", "disable"}:
            raise StorageConfigurationError("Choose an explicit PostgreSQL TLS mode")
        for value in (self.connect_timeout_ms, self.operation_timeout_ms):
            if type(value) is not int or value <= 0:
                raise StorageConfigurationError("Storage timeouts must be positive milliseconds")

    @classmethod
    def from_environment(cls):
        value = os.environ.get("AROS_RESEARCH_STORAGE_JSON")
        if not value:
            return cls()
        try:
            payload = json.loads(value)
            if not isinstance(payload, dict):
                raise ValueError
            return cls(**payload)
        except (TypeError, ValueError):
            raise StorageConfigurationError("Invalid AROS_RESEARCH_STORAGE_JSON configuration") from None

    def target(self, path: str | Path, domain: str = "research"):
        return DatabaseTarget(Path(path), self, domain)


@dataclass(frozen=True)
class DatabaseTarget:
    local_path: Path
    storage: StorageConfig = StorageConfig()
    domain: str = "research"

    def __post_init__(self):
        object.__setattr__(self, "local_path", Path(self.local_path))
        if self.domain not in DOMAINS:
            raise StorageConfigurationError("Unknown Research storage domain")

    @property
    def schema(self):
        return f"{self.storage.namespace}_{self.domain}" if self.storage.kind == "postgres" else None


def local_path(target: DatabaseTarget | str | Path) -> Path:
    return target.local_path if isinstance(target, DatabaseTarget) else Path(target)
