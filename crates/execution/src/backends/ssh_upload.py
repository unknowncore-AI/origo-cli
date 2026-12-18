def remote_upload_operation(root, state, payload):
    identifier = payload["upload_id"]
    if not identifier or len(identifier) > 160 or any(
        not (character.isascii() and (character.isalnum() or character in "-_"))
        for character in identifier
    ):
        raise ValueError("invalid remote upload identity")
    root = Path(root).resolve()
    state = Path(state).expanduser().resolve()
    if os.path.commonpath((root, state)) == str(root):
        raise ValueError("remote execution state must be outside remote workspace")
    directory = state / "file-uploads" / identifier
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (directory / "lock").open("a+b") as lock:
        fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
        record_path = directory / "upload.json"
        operation = payload["op"]
        if operation == "file_upload_begin":
            path, relative = remote_file_path(str(root), payload["path"])
            expected = payload.get("expected_sha256")
            if record_path.exists():
                record = load(str(record_path))
                if record["path"] != relative or record.get("expected_sha256") != expected:
                    raise ValueError("remote upload already has a different destination")
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                descriptor, temporary = tempfile.mkstemp(prefix=".origo-upload-", dir=path.parent)
                os.close(descriptor)
                record = {"path": relative, "temporary": temporary, "expected_sha256": expected}
                save(str(record_path), record)
            return {"receipt": record.get("receipt")}
        record = load(str(record_path))
        if record.get("receipt") is not None:
            return record["receipt"]
        temporary = Path(record["temporary"])
        if operation == "file_upload_abort":
            if record.get("pending_receipt") is not None:
                raise ValueError("remote upload publication is pending; its outcome must be preserved")
            temporary.unlink(missing_ok=True)
            record_path.unlink(missing_ok=True)
            return True
        if operation == "file_upload_chunk":
            data, offset = bytes(payload["data"]), payload["offset"]
            if len(data) > 1048576 or offset < 0:
                raise ValueError("remote upload chunk is out of range")
            with temporary.open("r+b") as destination:
                size = os.fstat(destination.fileno()).st_size
                if offset > size:
                    raise ValueError("remote upload is missing an earlier chunk")
                destination.seek(offset)
                if offset < size:
                    if destination.read(len(data)) != data:
                        raise ValueError("remote upload chunk conflicts with received data")
                else:
                    destination.write(data)
                    destination.flush()
                    os.fsync(destination.fileno())
            return {"next_offset": offset + len(data)}
        if operation == "file_upload_finish":
            path, relative = remote_file_path(str(root), record["path"])
            if not temporary.exists():
                receipt = record.get("pending_receipt")
                if receipt is None or not path.is_file():
                    raise ValueError("remote upload staging file is unavailable")
                digest = hashlib.sha256()
                with remote_regular_file(path) as source:
                    for block in iter(lambda: source.read(1048576), b""):
                        digest.update(block)
                if digest.hexdigest() != receipt["sha256"]:
                    raise ValueError("remote upload outcome changed after publication")
            else:
                digest = hashlib.sha256()
                with remote_regular_file(temporary) as source:
                    size = os.fstat(source.fileno()).st_size
                    for block in iter(lambda: source.read(1048576), b""):
                        digest.update(block)
                if size != payload["size_bytes"]:
                    raise ValueError("remote upload is incomplete")
                receipt = {"path": relative, "size_bytes": size, "sha256": digest.hexdigest()}
                descriptor = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
                try:
                    fcntl.flock(descriptor, fcntl.LOCK_EX)
                    conflict = remote_write_conflict(path, record.get("expected_sha256"))
                    if conflict is not None:
                        return conflict
                    record["pending_receipt"] = receipt
                    save(str(record_path), record)
                    os.replace(temporary, path)
                    os.fsync(descriptor)
                finally:
                    os.close(descriptor)
            record["receipt"] = receipt
            record.pop("pending_receipt", None)
            save(str(record_path), record)
            return receipt
    raise ValueError("unknown remote upload operation")
