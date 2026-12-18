"""Read the HTTP/1 request framing used by the Rust host and local clients."""
from http.client import HTTPException, parse_headers


class BodyError(ValueError):
    def __init__(self, message, *, status=400):
        super().__init__(message)
        self.status = status


def _exact(stream, length):
    try:
        data = stream.read(length)
    except OverflowError as exc:
        raise BodyError("Request length exceeds the supported size") from exc
    if len(data) != length:
        raise BodyError("Request body ended before its declared length")
    return data


class _Trailers:
    def __init__(self, stream):
        self.stream = stream

    def readline(self, size):
        line = self.stream.readline(size)
        if not line:
            raise BodyError("Request ended before its trailer terminator")
        return line


def read_body(stream, headers):
    lengths = headers.get_all("Content-Length", [])
    encodings = headers.get_all("Transfer-Encoding", [])
    if lengths and encodings:
        raise BodyError("Content-Length and Transfer-Encoding cannot be combined")
    if lengths:
        if len(lengths) != 1 or not lengths[0].isascii() or not lengths[0].isdigit():
            raise BodyError("Content-Length must be one nonnegative decimal integer")
        try:
            length = int(lengths[0])
        except ValueError as exc:
            raise BodyError("Content-Length exceeds the supported size") from exc
        return _exact(stream, length)
    if not encodings:
        return b""
    if ",".join(encodings).strip().lower() != "chunked":
        raise BodyError("Only chunked Transfer-Encoding is supported", status=501)
    chunks = bytearray()
    while True:
        line = stream.readline(65537)
        if len(line) > 65536 or not line.endswith(b"\r\n"):
            raise BodyError("Invalid chunk-size line")
        size = line[:-2].split(b";", 1)[0]
        if not size or any(char not in b"0123456789abcdefABCDEF" for char in size):
            raise BodyError("Chunk size must be a hexadecimal integer")
        length = int(size, 16)
        if not length:
            try:
                parse_headers(_Trailers(stream))
            except HTTPException as exc:
                raise BodyError("Invalid request trailers") from exc
            return bytes(chunks)
        chunks.extend(_exact(stream, length))
        if _exact(stream, 2) != b"\r\n":
            raise BodyError("Chunk data must end with CRLF")
