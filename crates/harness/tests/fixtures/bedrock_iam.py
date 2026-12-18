"""Independent SigV4 verifier and local STS/Bedrock peer. Synthetic keys only."""
import argparse
import datetime
import hashlib
import hmac
import json
import struct
import threading
import time
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qsl, quote, urlsplit

parser = argparse.ArgumentParser()
parser.add_argument("--state", required=True)
parser.add_argument("--region", required=True)
parser.add_argument("--short-first", action="store_true")
parser.add_argument("--delay", type=float, default=0)
parser.add_argument("--reject-first", action="store_true")
args = parser.parse_args()
root = Path(args.state)
root.mkdir(parents=True, exist_ok=True)
lock = threading.Lock()
state = {"calls": [], "roles": 0, "errors": []}


def save():
    (root / "state.json").write_text(json.dumps(state))


def frame(kind, data):
    headers = b""
    for key, value in ((":message-type", "event"), (":event-type", kind), (":content-type", "application/json")):
        key, value = key.encode(), value.encode()
        headers += bytes([len(key)]) + key + b"\x07" + struct.pack(">H", len(value)) + value
    payload = json.dumps(data).encode()
    prelude = struct.pack(">II", len(headers) + len(payload) + 16, len(headers))
    body = prelude + struct.pack(">I", zlib.crc32(prelude)) + headers + payload
    return body + struct.pack(">I", zlib.crc32(body))


def credentials(access):
    if access == "fixture-env":
        return "fixture-secret", "fixture-env-session"
    if access == "fixture-profile":
        return "fixture-secret", "fixture-profile-session"
    if access.startswith("fixture-role-"):
        return "fixture-role-secret", "fixture-role-session-" + access.rsplit("-", 1)[1]
    raise AssertionError("unexpected fixture identity")


def verify(handler, payload, service):
    auth = handler.headers.get("Authorization", "")
    algorithm, fields = auth.split(" ", 1)
    assert algorithm == "AWS4-HMAC-SHA256", "expected SigV4"
    fields = dict(item.strip().split("=", 1) for item in fields.split(","))
    access, day, region, signing_service, terminal = fields["Credential"].split("/")
    assert region == args.region and signing_service == service and terminal == "aws4_request", f"wrong signing scope {region}/{signing_service}; expected {args.region}/{service}"
    secret, token = credentials(access)
    assert handler.headers.get("X-Amz-Security-Token") == token, "wrong session token"
    names = fields["SignedHeaders"].split(";")
    assert names == sorted(names) and "host" in names and "x-amz-date" in names
    assert "x-amz-security-token" in names, "session token must be signed"
    canonical_headers = "".join(name + ":" + " ".join(handler.headers[name].strip().split()) + "\n" for name in names)
    url = urlsplit(handler.path)
    canonical_query = "&".join(key + "=" + value for key, value in sorted((quote(key, safe="~"), quote(value, safe="~")) for key, value in parse_qsl(url.query, keep_blank_values=True)))
    payload_hash = hashlib.sha256(payload).hexdigest()
    if service == "bedrock":
        assert handler.headers["X-Amz-Content-Sha256"] == payload_hash, "payload changed after signing"
    canonical = "\n".join((handler.command, quote(url.path, safe="/~"), canonical_query, canonical_headers, fields["SignedHeaders"], payload_hash))
    scope = "/".join((day, region, service, "aws4_request"))
    to_sign = "\n".join((algorithm, handler.headers["X-Amz-Date"], scope, hashlib.sha256(canonical.encode()).hexdigest()))
    key = ("AWS4" + secret).encode()
    for part in (day, region, service, "aws4_request"):
        key = hmac.new(key, part.encode(), hashlib.sha256).digest()
    expected = hmac.new(key, to_sign.encode(), hashlib.sha256).hexdigest()
    assert hmac.compare_digest(expected, fields["Signature"]), "signature mismatch"
    return {"access": access, "region": region, "service": service, "path": handler.path}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send(self, code, data, content_type="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        try:
            self.wfile.write(data)
        except BrokenPipeError:
            pass

    def do_POST(self):
        payload = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        try:
            if self.path.rstrip("/") == "/sts":
                verify(self, payload, "sts")
                query = dict(parse_qsl(payload.decode()))
                assert query["Action"] == "AssumeRole"
                assert query["RoleArn"] == "arn:aws:iam::111111111111:role/fixture"
                with lock:
                    state["roles"] += 1
                    number = state["roles"]
                    save()
                time.sleep(args.delay)
                seconds = 30 if args.short_first and number == 1 else 3600
                expires = (datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=seconds)).strftime("%Y-%m-%dT%H:%M:%SZ")
                value = f'<AssumeRoleResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/"><AssumeRoleResult><AssumedRoleUser><Arn>arn:aws:sts::111111111111:assumed-role/fixture/session</Arn><AssumedRoleId>fixture:session</AssumedRoleId></AssumedRoleUser><Credentials><AccessKeyId>fixture-role-{number}</AccessKeyId><SecretAccessKey>fixture-role-secret</SecretAccessKey><SessionToken>fixture-role-session-{number}</SessionToken><Expiration>{expires}</Expiration></Credentials></AssumeRoleResult><ResponseMetadata><RequestId>fixture</RequestId></ResponseMetadata></AssumeRoleResponse>'
                self.send(200, value.encode(), "text/xml")
                return
            verified = verify(self, payload, "bedrock")
            assert self.path.startswith("/gateway/model/"), "configured endpoint prefix was lost"
            assert "%2F" in self.path, "model ARN slash must remain encoded"
            request = json.loads(payload)
            assert "messages" in request and "model" not in request and "stream" not in request
            assert "fixture-secret" not in payload.decode() and "fixture-role-secret" not in payload.decode()
            with lock:
                state["calls"].append(verified)
                number = len(state["calls"])
                save()
            if args.reject_first:
                if number == 1:
                    self.send(403, json.dumps({"__type": "ExpiredTokenException"}).encode())
                    return
                number -= 1
            blocks = [frame("messageStart", {"role": "assistant"})]
            if number == 1:
                blocks += [frame("contentBlockStart", {"contentBlockIndex": 0, "start": {"toolUse": {"toolUseId": "iam-call", "name": "write_file"}}}),
                           frame("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"toolUse": {"input": json.dumps({"path": "iam-result.txt", "content": "IAM tool completed"})}}}),
                           frame("contentBlockStop", {"contentBlockIndex": 0}), frame("messageStop", {"stopReason": "tool_use"})]
            else:
                assert request["messages"][-1]["content"][0]["toolResult"]["toolUseId"] == "iam-call"
                blocks += [frame("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": "研究完成"}}), frame("contentBlockStop", {"contentBlockIndex": 0}), frame("messageStop", {"stopReason": "end_turn"})]
            blocks.append(frame("metadata", {"usage": {"inputTokens": 3, "outputTokens": 2, "totalTokens": 5}}))
            self.send(200, b"".join(blocks), "application/vnd.amazon.eventstream")
        except Exception as error:
            with lock:
                state["errors"].append(str(error))
                save()
            self.send(400, json.dumps({"__type": "InvalidSignatureException", "message": "fixture rejected signature"}).encode())


save()
server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
url = "http://127.0.0.1:" + str(server.server_port)
print(json.dumps({"base": url + "/gateway?b=2&a=space%20value&a=1", "sts": url + "/sts"}), flush=True)
server.serve_forever()
