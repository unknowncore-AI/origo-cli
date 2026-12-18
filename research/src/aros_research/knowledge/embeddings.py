"""Versioned CPU embeddings and metered remote inference through the Harness.

This module owns inference and lossless source fragmentation, not an index or a
credential store. Optional local-model packages are imported only when selected.
"""
from __future__ import annotations

from collections import OrderedDict
from copy import deepcopy
from hashlib import sha256
from http.client import HTTPException
from importlib.metadata import version
import json
import math
from pathlib import Path
import re
import threading
from urllib.error import URLError
from urllib.parse import urlsplit

from ..client import HarnessError
from .download import normalize_url


DEFAULT_MODEL = "sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2"
DEFAULT_MODEL_REVISION = "faf4aa4225822f3bc6376869cb1164e8e3feedd0"
MODEL_REPOSITORY = "Qdrant/paraphrase-multilingual-MiniLM-L12-v2-onnx-Q"
MODEL_FILE = "model_optimized.onnx"
MODEL_FILES = (MODEL_FILE, "config.json", "tokenizer.json", "tokenizer_config.json", "special_tokens_map.json")
BATCH_SIZE = 32
_LOCAL_WINDOW_CHARACTERS = 2048
_ENGINES: OrderedDict[tuple[str, str], LocalEngine] = OrderedDict()
_ENGINES_LOCK = threading.Lock()


class EmbeddingError(ValueError):
    def __init__(self, code: str, message: str, *, retryable=False, receipt=None):
        super().__init__(message)
        self.code = code
        self.retryable = retryable
        self.receipt = receipt or {}


def _integer(config, name, default=None, *, maximum=None, minimum=1):
    value = config.get(name)
    if value is None:
        value = default
    if type(value) is not int or value < minimum or (maximum is not None and value > maximum):
        bound = f" through {maximum}" if maximum is not None else " or greater"
        raise EmbeddingError("configuration", f"{name} must be an integer from {minimum}{bound}")
    return value


def _texts(texts):
    if isinstance(texts, str):
        raise EmbeddingError("input", "embed expects a sequence of texts")
    result = list(texts)
    if any(not isinstance(text, str) or not text for text in result):
        raise EmbeddingError("input", "Embedding inputs must be nonempty strings")
    return result


def _vectors(values, count, dimensions):
    if not isinstance(values, list) or len(values) != count:
        raise EmbeddingError("response_shape", "Embedding count differs from input count")
    result = []
    for vector in values:
        if not isinstance(vector, list) or not vector or (dimensions is not None and len(vector) != dimensions):
            raise EmbeddingError("response_shape", "Embedding dimensions differ from the configured model")
        if dimensions is None:
            dimensions = len(vector)
        try:
            valid = all(not isinstance(value, bool) and isinstance(value, (int, float)) and math.isfinite(value) for value in vector)
        except OverflowError:
            valid = False
        if not valid:
            raise EmbeddingError("response_shape", "Embedding values must be finite numbers")
        result.append([float(value) for value in vector])
    return result, dimensions


def _boundary(text, end):
    """Prefer a nearby sentence/word boundary without dropping source characters."""
    if end == len(text):
        return end
    for position in range(end - 1, max(0, end * 3 // 4) - 1, -1):
        if text[position].isspace() or text[position] in ".!?;。！？；":
            return position + 1
    return end


class LocalEngine:
    def __init__(self, config, cache_dir):
        model = config.get("model") or DEFAULT_MODEL
        if model != DEFAULT_MODEL:
            raise EmbeddingError("configuration", "Local embeddings require a supported model profile")
        revision = config.get("model_revision") or DEFAULT_MODEL_REVISION
        if not isinstance(revision, str) or not re.fullmatch(r"[0-9a-f]{40}", revision):
            raise EmbeddingError("configuration", "Local model_revision must be an exact source commit SHA")
        self.dimensions = _integer(config, "dimensions", 384)
        if self.dimensions != 384:
            raise EmbeddingError("configuration", "The local multilingual MiniLM model has 384 dimensions")
        self.max_input_tokens = _integer(config, "max_input_tokens", 128, minimum=8, maximum=128)
        self.threads = _integer(config, "threads", 4, maximum=8)
        try:
            from fastembed import TextEmbedding
            from huggingface_hub import snapshot_download
            from tokenizers import Tokenizer
            import onnxruntime
        except ImportError:
            raise EmbeddingError("dependency", "Local embeddings require the knowledge-semantic package extra") from None

        # The anonymous, revision-pinned download never consults a user's token.
        # First try the exact cache snapshot, so normal startup works offline.
        download = dict(repo_id=MODEL_REPOSITORY, revision=revision, cache_dir=str(cache_dir),
                        token=False, allow_patterns=list(MODEL_FILES), max_workers=2)
        try:
            try:
                snapshot = Path(snapshot_download(**download, local_files_only=True))
                if not all((snapshot / name).is_file() for name in MODEL_FILES):
                    raise FileNotFoundError
            except (OSError, ValueError):
                snapshot = Path(snapshot_download(**download))
            onnxruntime.disable_telemetry_events()
            self._model = TextEmbedding(model_name=model, cache_dir=str(cache_dir),
                specific_model_path=str(snapshot), local_files_only=True, threads=self.threads,
                providers=["CPUExecutionProvider"], cuda=False)
        except Exception:
            raise EmbeddingError("model_load", "The pinned local embedding model could not be downloaded or loaded") from None

        # Clone the *loaded* tokenizer including its special tokens. Turn off
        # truncation both for validation and inference, so a regression cannot
        # silently publish vectors for only a prefix of a cited fragment.
        inference_tokenizer = self._model.model.tokenizer
        inference_tokenizer.no_truncation()
        self._padding = inference_tokenizer.padding
        self._tokenizer = Tokenizer.from_str(inference_tokenizer.to_str())
        self._tokenizer.no_padding()
        self._lock = threading.Lock()
        self.identity = {
            "adapter": "aros.knowledge.embeddings", "adapter_version": 1, "provider": "local", "model": model,
            "source_repository": MODEL_REPOSITORY, "source_revision": revision, "model_file": MODEL_FILE,
            "tokenizer_revision": revision, "dimensions": self.dimensions, "pooling": "attention_mask_mean",
            "normalization": "none", "prefixes": {"query": "", "document": ""},
            "fragmentation": {"version": 1, "max_input_tokens": self.max_input_tokens,
                              "window_characters": _LOCAL_WINDOW_CHARACTERS, "offset_unit": "unicode_codepoint"},
        }
        self.runtime = {
            "execution_provider": "CPUExecutionProvider", "threads": self.threads,
            "tokenizer_parallelism": False,
            "packages": {name: version(name) for name in ("fastembed", "onnxruntime", "tokenizers", "numpy")},
        }

    def _token_count(self, text):
        return len(self._tokenizer.encode(text).ids)

    def fragments(self, text: str, query: bool = False):
        if not isinstance(text, str):
            raise EmbeddingError("input", "Fragmentation requires a string")
        start = 0
        while start < len(text):
            window = text[start:start + _LOCAL_WINDOW_CHARACTERS]
            encoded = self._tokenizer.encode(window)
            end = len(window)
            if len(encoded.ids) > self.max_input_tokens:
                # Offsets are Python Unicode character positions, not byte offsets.
                budget = self.max_input_tokens - self._tokenizer.num_special_tokens_to_add(False)
                offsets = self._tokenizer.encode(window, add_special_tokens=False).offsets
                end = max(1, offsets[budget][0])
                # Re-tokenizing a prefix may change a final subword. Always check
                # the exact substring that will be sent to inference.
                while end > 0 and self._token_count(window[:end]) > self.max_input_tokens:
                    end -= 1
                if not end:
                    raise EmbeddingError("input_limit", "A source character exceeds the configured token limit")
            boundary = _boundary(window, end)
            if boundary != end and self._token_count(window[:boundary]) <= self.max_input_tokens:
                end = boundary
            yield {"start": start, "end": start + end, "text": text[start:start + end]}
            start += end

    def embed(self, texts, query: bool = False) -> list[list[float]]:
        texts = _texts(texts)
        if any(self._token_count(text) > self.max_input_tokens for text in texts):
            raise EmbeddingError("input_limit", "Embedding input exceeds the model token limit; use fragments first")
        result = []
        # A cached engine can be used concurrently; one bounded CPU inference at
        # a time also bounds threads and prevents concurrent tokenizer mutation.
        with self._lock:
            for start in range(0, len(texts), BATCH_SIZE):
                batch = texts[start:start + BATCH_SIZE]
                try:
                    values = self._infer_batch(batch)
                except Exception:
                    raise EmbeddingError("inference", "Local embedding inference failed") from None
                vectors, _ = _vectors(values, len(batch), self.dimensions)
                result.extend(vectors)
        return result

    def _infer_batch(self, batch):
        import numpy as np

        # FastEmbed's encode_batch uses a process-wide Rayon thread pool. Encode
        # serially here so the CPU bound does not depend on global environment
        # variables or another tokenizer's first use in this process.
        encoded = [self._tokenizer.encode(text) for text in batch]
        length = max(len(item.ids) for item in encoded)
        for item in encoded:
            item.pad(length, direction=self._padding["direction"], pad_id=self._padding["pad_id"],
                     pad_type_id=self._padding["pad_type_id"], pad_token=self._padding["pad_token"])
        masks = np.asarray([item.attention_mask for item in encoded], dtype=np.int64)
        values = {"input_ids": np.asarray([item.ids for item in encoded], dtype=np.int64),
                  "attention_mask": masks,
                  "token_type_ids": np.asarray([item.type_ids for item in encoded], dtype=np.int64)}
        session = self._model.model.model
        output = session.run(None, {node.name: values[node.name] for node in session.get_inputs()})[0]
        # This pinned sentence-transformer profile specifies attention-mask mean
        # pooling, without normalization or query/document prefixes.
        weights = masks[:, :, None]
        pooled = (output * weights).sum(axis=1) / np.maximum(weights.sum(axis=1), 1)
        return pooled.astype(output.dtype, copy=False).tolist()


class OpenAICompatibleEngine:
    def __init__(self, config, gateway=None):
        self.model = config.get("model")
        if not isinstance(self.model, str) or not self.model.strip():
            raise EmbeddingError("configuration", "Remote embedding model is required")
        if config.get("max_input_tokens") is not None:
            raise EmbeddingError("configuration", "Remote embeddings use max_input_characters; their tokenizer is not known")
        self.max_input_characters = _integer(config, "max_input_characters", maximum=1_000_000)
        self.dimensions = None if config.get("dimensions") is None else _integer(config, "dimensions", maximum=65536)
        try:
            base = config.get("base_url")
            if not isinstance(base, str) or urlsplit(base).query or urlsplit(base).fragment:
                raise ValueError
            base = normalize_url(base).rstrip("/")
        except ValueError:
            raise EmbeddingError("configuration", "Remote base_url must be a credential-free HTTP(S) API base URL") from None
        self._configuration = {key: deepcopy(value) for key, value in config.items() if key != "threads"}
        self._gateway = gateway
        self.receipts = []
        self.identity = {
            "adapter": "aros.knowledge.embeddings", "adapter_version": 1, "provider": "openai_compatible",
            "model": self.model, "base_url": base, "model_revision": config.get("model_revision"),
            "revision_scope": "configured_provider", "credential_ref": config.get("credential_ref"),
            "dimensions": self.dimensions, "normalization": "provider", "prefixes": {"query": "", "document": ""},
            "fragmentation": {"version": 1, "max_input_characters": self.max_input_characters,
                              "offset_unit": "unicode_codepoint"},
        }

    def fragments(self, text: str, query: bool = False):
        if not isinstance(text, str):
            raise EmbeddingError("input", "Fragmentation requires a string")
        start = 0
        while start < len(text):
            window = text[start:start + self.max_input_characters + 1]
            end = _boundary(window, min(len(window), self.max_input_characters))
            yield {"start": start, "end": start + end, "text": text[start:start + end]}
            start += end

    def embed(self, texts, query: bool = False, *, scope=None, operation_id=None,
              budget_group_id=None, sources=None, retry=None, retry_once=False) -> list[list[float]]:
        texts = _texts(texts)
        if any(len(text) > self.max_input_characters for text in texts):
            raise EmbeddingError("input_limit", "Embedding input exceeds max_input_characters; use fragments first")
        self.receipts = []
        if not texts:
            return []
        if self._gateway is None:
            raise EmbeddingError("gateway_missing", "Remote embeddings require the connected Harness")
        if not scope or not operation_id or not budget_group_id:
            raise EmbeddingError("configuration", "Remote embeddings require their scope, operation and Knowledge allowance")
        if sources is not None and len(sources) != len(texts):
            raise EmbeddingError("input", "Embedding source locations must match the input count")
        result, dimensions = [], self.dimensions
        retries = int(retry_once)
        for start in range(0, len(texts), BATCH_SIZE):
            batch = texts[start:start + BATCH_SIZE]
            request = {"scope": scope, "operation_id": operation_id, "purpose": "query" if query else "index",
                       "budget_group_id": budget_group_id, "configuration": self._configuration, "input": batch}
            # The receipt freezes its billing configuration as well as the exact
            # input. Pricing does not enter vector/index identity. Source ranges
            # distinguish equal prose at different retained index locations.
            locations = sources[start:start + BATCH_SIZE] if sources is not None else None
            fingerprint = json.dumps([request, locations], sort_keys=True, ensure_ascii=False,
                                     separators=(",", ":"), allow_nan=False).encode("utf-8")
            request["command_id"] = "knowledge-embedding:" + sha256(fingerprint).hexdigest()
            if (retry and (retry.get("retryable") is True or retry.get("explicit_retry_revision"))
                    and retry.get("command_id") == request["command_id"]
                    and retry.get("attempt_id")):
                request["retry_attempt_id"] = retry["attempt_id"]
            response = self._request(request)
            if (response.get("status") in {"failed", "interrupted"} and retries
                    and response.get("attempt_id") and (response.get("error") or {}).get("retryable") is True):
                retries -= 1
                response = self._request({**request, "retry_attempt_id": response["attempt_id"]})
            receipt = {key: response[key] for key in ("command_id", "operation_id", "status", "attempt_id") if key in response}
            if response.get("status") != "completed":
                error = response.get("error") or {}
                raise EmbeddingError(error.get("code", "response_shape"),
                    error.get("message", "Harness did not complete the embedding operation"),
                    retryable=error.get("retryable") is True, receipt=receipt)
            try:
                vectors, dimensions = _vectors(response.get("embeddings"), len(batch), dimensions)
            except EmbeddingError as error:
                error.receipt = receipt
                raise
            self.receipts.append(receipt)
            result.extend(vectors)
        return result

    def _request(self, request):
        try:
            response = self._gateway.embeddings(request)
        except HarnessError as error:
            raise EmbeddingError(error.error.get("code", "harness_error"), str(error),
                retryable=error.error.get("retryable") is True,
                receipt={"command_id": request["command_id"], "operation_id": request["operation_id"]}) from None
        except (OSError, URLError, HTTPException):
            # A disconnected RPC may already have completed in the Harness.
            # Re-submit the command; only a retained failed attempt authorizes
            # a new physical provider request.
            raise EmbeddingError("transport", "Embedding Harness connection failed", retryable=True,
                receipt={"command_id": request["command_id"], "operation_id": request["operation_id"]}) from None
        except (ValueError, UnicodeError):
            raise EmbeddingError("response_shape", "Embedding Harness returned invalid JSON") from None
        if (not isinstance(response, dict) or response.get("command_id") != request["command_id"]
                or response.get("operation_id") != request["operation_id"]
                or response.get("status") not in {"completed", "failed", "interrupted", "waiting"}):
            raise EmbeddingError("response_shape", "Embedding Harness returned an invalid receipt")
        return response


def create_engine(config, cache_dir, *, gateway=None):
    """Create an inference adapter; cache at most two exact local configurations.

    Remote calls require the owning Harness gateway; credentials, attempts and
    usage stay there. ``cache_dir`` contains public local-model assets.
    """
    config = dict(config)
    if "api_key" in config:
        raise EmbeddingError("configuration", "Use a saved credential reference, not an inline embedding key")
    provider = config.get("provider", "local")
    if provider == "openai_compatible":
        return OpenAICompatibleEngine(config, gateway)
    if provider != "local":
        raise EmbeddingError("configuration", "Unknown embedding provider")
    config.pop("pricing", None)
    cache_dir = Path(cache_dir).expanduser().resolve()
    key = (str(cache_dir), json.dumps(config, sort_keys=True, ensure_ascii=False, allow_nan=False))
    with _ENGINES_LOCK:
        engine = _ENGINES.get(key)
        if engine is None:
            engine = LocalEngine(config, cache_dir)
            _ENGINES[key] = engine
            while len(_ENGINES) > 2:
                _ENGINES.popitem(last=False)
        _ENGINES.move_to_end(key)
        return engine
