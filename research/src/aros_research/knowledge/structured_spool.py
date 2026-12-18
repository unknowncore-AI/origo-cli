"""Disposable serialized JSON fields; no retained source or domain state."""
from decimal import Decimal
import json
import tempfile


_MEMORY_FIELD_BYTES = 256 * 1024
_ENCODER = json.JSONEncoder(ensure_ascii=False, separators=(",", ":"))


def _temporary(directory):
    return tempfile.SpooledTemporaryFile(max_size=_MEMORY_FIELD_BYTES, mode="w+b", dir=directory)


def _copy(source, start, end, output):
    source.seek(start)
    remaining = end - start
    while remaining:
        block = source.read(min(remaining, 65536))
        if not block:
            raise EOFError("Incomplete temporary JSON field")
        output.write(block)
        remaining -= len(block)


class Field:
    def __init__(self, data, size):
        self.data, self.size = data, size

    @classmethod
    def from_file(cls, stream):
        size = stream.tell()
        if size <= _MEMORY_FIELD_BYTES:
            stream.seek(0)
            data = stream.read()
            stream.close()
            return cls(data, size)
        stream.rollover()
        return cls(stream, size)

    @classmethod
    def from_value(cls, value, *, directory=None):
        if isinstance(value, str) and len(value) <= _MEMORY_FIELD_BYTES // 4:
            data = value.encode("utf-8")
            return cls(data, len(data))
        stream = _temporary(directory)
        try:
            chunks = (value[index:index + 65536] for index in range(0, len(value), 65536)) \
                if isinstance(value, str) else _ENCODER.iterencode(value)
            for chunk in chunks:
                stream.write(chunk.encode("utf-8"))
            return cls.from_file(stream)
        except BaseException:
            stream.close()
            raise

    @property
    def memory_bytes(self):
        return self.size if isinstance(self.data, bytes) else 0

    @property
    def disk_bytes(self):
        return 0 if isinstance(self.data, bytes) else self.size

    def read(self, offset, limit):
        if offset > self.size:
            raise ValueError("offset exceeds selected field size")
        if isinstance(self.data, bytes):
            return self.data[offset:offset + limit]
        self.data.seek(offset)
        return self.data.read(limit)

    def close(self):
        if not isinstance(self.data, bytes):
            self.data.close()


class JSONSpool:
    """Serialize ijson events without retaining array values or object values.

    Objects retain only their keys and byte ranges until closing, preserving
    json.loads' first key position and last duplicate value. Their temporary
    fragments are compacted before returning to the enclosing container.
    """
    def __init__(self, *, directory=None):
        self.directory = directory
        self.stream = _temporary(directory)
        self.frames = []

    def _begin(self):
        if self.frames and self.frames[-1]["kind"] == "start_array" and self.frames[-1]["count"]:
            self.stream.write(b",")
        return self.stream.tell()

    def _end(self, start):
        if self.frames:
            parent = self.frames[-1]
            if parent["kind"] == "start_map":
                parent["fields"][parent["key"]] = start, self.stream.tell()
            else:
                parent["count"] += 1

    def event(self, event, value):
        if event == "map_key":
            self.frames[-1]["key"] = value
        elif event in {"start_map", "start_array"}:
            start = self._begin()
            if event == "start_array":
                self.stream.write(b"[")
            self.frames.append({"kind": event, "start": start, "count": 0, "fields": {}, "key": None})
        elif event in {"end_map", "end_array"}:
            frame = self.frames.pop()
            if event == "end_array":
                self.stream.write(b"]")
            else:
                with _temporary(self.directory) as output:
                    output.write(b"{")
                    for ordinal, (key, (start, end)) in enumerate(frame["fields"].items()):
                        if ordinal:
                            output.write(b",")
                        output.write(_ENCODER.encode(key).encode("utf-8") + b":")
                        _copy(self.stream, start, end, output)
                    output.write(b"}")
                    end = output.tell()
                    self.stream.seek(frame["start"])
                    self.stream.truncate()
                    _copy(output, 0, end, self.stream)
            self._end(frame["start"])
        else:
            start = self._begin()
            value = float(value) if isinstance(value, Decimal) else value
            self.stream.write(_ENCODER.encode(value).encode("utf-8"))
            self._end(start)

    def finish(self):
        result = Field.from_file(self.stream)
        self.stream = None
        return result

    def close(self):
        if self.stream is not None:
            self.stream.close()
