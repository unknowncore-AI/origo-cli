import ast
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile


backend = Path(sys.argv[1])
namespace = {"os": os, "json": json, "hashlib": hashlib}
worker = ast.parse((backend / "ssh_worker.py").read_text())
worker.body = [node for node in worker.body if isinstance(node, ast.FunctionDef) and node.name in {"load", "save"}]
exec(compile(worker, str(backend / "ssh_worker.py"), "exec"), namespace)
exec((backend / "ssh_files.py").read_text(), namespace)
exec(Path(sys.argv[2]).read_text(), namespace)

with tempfile.TemporaryDirectory() as temporary:
    root = Path(temporary)
    workspace = root / "workspace"
    workspace.mkdir()
    state = root / "state"
    operation = namespace["remote_upload_operation"]

    def call(identifier, action, **payload):
        return operation(str(workspace), str(state), {"op": "file_upload_" + action, "upload_id": identifier, **payload})

    call("cancelled", "begin", path="cancelled.txt")
    staged = state / "file-uploads/cancelled/upload.json"
    pending_file = Path(json.loads(staged.read_text())["temporary"])
    call("cancelled", "chunk", offset=0, data=list(b"unpublished"))
    assert call("cancelled", "abort") is True
    assert not staged.exists()
    assert not pending_file.exists()
    assert not (workspace / "cancelled.txt").exists()

    data = b"published evidence"
    call("pending", "begin", path="published.txt")
    call("pending", "chunk", offset=0, data=list(data))
    save = namespace["save"]

    def interrupt_receipt(path, value):
        if value.get("receipt") is not None:
            raise OSError("receipt persistence interrupted")
        return save(path, value)

    namespace["save"] = interrupt_receipt
    try:
        call("pending", "finish", size_bytes=len(data))
    except OSError as error:
        assert str(error) == "receipt persistence interrupted"
    else:
        raise AssertionError("receipt interruption did not occur")
    namespace["save"] = save
    record_path = state / "file-uploads/pending/upload.json"
    retained = record_path.read_bytes()
    record = json.loads(retained)
    assert record["pending_receipt"]["size_bytes"] == len(data)
    assert not Path(record["temporary"]).exists()
    assert (workspace / "published.txt").read_bytes() == data
    try:
        call("pending", "abort")
    except ValueError as error:
        assert "publication is pending" in str(error)
    else:
        raise AssertionError("abort erased a pending publication receipt")
    assert record_path.read_bytes() == retained
    assert (workspace / "published.txt").read_bytes() == data
    receipt = call("pending", "finish", size_bytes=len(data))
    assert receipt == record["pending_receipt"]
    assert call("pending", "abort") == receipt
    assert json.loads(record_path.read_bytes())["receipt"] == receipt
    assert (workspace / "published.txt").read_bytes() == data

print("staging cancellation and pending publication recovery passed")
