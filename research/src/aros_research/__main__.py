"""Research service entry point; credentials remain in the Harness environment."""
from __future__ import annotations

import argparse
import ipaddress
import logging
import json
import os
from pathlib import Path
import signal
import sys
import time

from .api import ResearchApplication, ResearchHTTPServer
from .client import HttpHarnessClient
from .maintenance import Maintenance, serve_until_shutdown
from .process_protection import protect_current_process
from .worker import ResearchWorker
from .storage import StorageConfig
from .storage.transfer import assert_import_complete


def main(argv=None):
    parser = argparse.ArgumentParser(description="Qiushi Engine research domains")
    commands = parser.add_subparsers(dest="command", required=True)
    serve = commands.add_parser("serve", help="Serve persistent research domains over the Rust host")
    serve.add_argument("--data-dir", type=Path, required=True)
    serve.add_argument("--harness", default="http://127.0.0.1:8780")
    serve.add_argument("--listen", default="127.0.0.1:8781")
    serve.add_argument("--workers", type=int, default=16)
    serve.add_argument("--background-workers", type=int, help="Concurrent material, memory and learning operations; defaults to --workers")
    serve.add_argument("--interval", type=float, default=1.0)
    serve.add_argument("--universe", help="Path to the Rust aros-universe executable")
    migrate = commands.add_parser("import-v08", help="Copy a v08 Session into an idle new-format Session without changing its source")
    migrate.add_argument("source", type=Path)
    migrate.add_argument("--data-dir", type=Path, required=True)
    migrate.add_argument("--workspace-root", type=Path, required=True)
    migrate.add_argument("--user", required=True)
    migrate.add_argument("--workspace-id", required=True)
    migrate.add_argument("--project")
    migrate.add_argument("--base-url", required=True)
    migrate.add_argument("--model", required=True)
    migrate.add_argument("--command-id", required=True)
    migrate.add_argument("--session-id")
    migrate.add_argument("--max-steps", type=int, help="Optional cumulative Step limit; omitted means no Step cap")
    migrate.add_argument("--max-total-tokens", type=int)
    libraries = commands.add_parser("import-v08-libraries", help="Import selected v08 knowledge and capability packages without starting research")
    libraries.add_argument("source", type=Path)
    libraries.add_argument("--data-dir", type=Path, required=True)
    libraries.add_argument("--workspace-root", type=Path, required=True)
    libraries.add_argument("--user", required=True)
    libraries.add_argument("--workspace-id", required=True)
    libraries.add_argument("--project")
    libraries.add_argument("--command-id", required=True)
    libraries.add_argument("--collections", nargs="+", choices=("Knowledge", "Skills", "MCP", "Plugins"), default=["Knowledge", "Skills", "MCP", "Plugins"])
    libraries.add_argument("--destination", help="Archive directory relative to the new workspace")
    libraries.add_argument("--universe", default="aros-universe")
    account_import = commands.add_parser("import-v08-request", help="Import a server-bound request from standard input")
    account_import.add_argument("--data-dir", type=Path, required=True)
    account_import.add_argument("--workspace-root", type=Path, required=True)
    account_import.add_argument("--user", required=True)
    account_import.add_argument("--workspace-id", required=True)
    account_import.add_argument("--universe", default="aros-universe")
    args = parser.parse_args(argv)
    if args.command == "serve":
        protect_current_process()
    storage = StorageConfig.from_environment()
    if args.command in {"import-v08", "import-v08-libraries", "import-v08-request"}:
        assert_import_complete(args.data_dir, storage)
    if args.command == "import-v08-request":
        request = json.load(sys.stdin)
        kind = request.pop("kind")
        scope = {"user_id": args.user, "workspace_id": args.workspace_id}
        if project := request.pop("project", None):
            scope["project_id"] = project
        if kind == "session":
            from .core import ResearchService
            from .database import connect
            from .legacy import import_v08
            db = connect(storage.target(args.data_dir / "research.sqlite", "research"))
            try:
                result = import_v08(ResearchService(db, None), scope=scope,
                    workspace_root=args.workspace_root, **request)
                result = {key: result[key] for key in ("id", "status", "working_directory", "budget")}
            finally:
                db.close()
        elif kind == "libraries":
            from .knowledge import UniverseClient
            from .legacy_libraries import LibraryImport
            universe = UniverseClient(args.data_dir / "universe", executable=args.universe, storage=storage)
            importer = LibraryImport(args.data_dir, universe, storage=storage)
            try:
                result = importer.run(workspace_root=args.workspace_root, scope=scope, **request)
            finally:
                importer.close()
        else:
            raise ValueError("Select a session or libraries import")
        print(json.dumps(result, ensure_ascii=False))
        return
    if args.command == "import-v08-libraries":
        from .knowledge import UniverseClient
        from .legacy_libraries import LibraryImport
        scope = {"user_id": args.user, "workspace_id": args.workspace_id}
        if args.project:
            scope["project_id"] = args.project
        universe = UniverseClient(args.data_dir / "universe", executable=args.universe, storage=storage)
        importer = LibraryImport(args.data_dir, universe, storage=storage)
        try:
            print(json.dumps(importer.run(args.source, workspace_root=args.workspace_root, scope=scope,
                command_id=args.command_id, collections=args.collections, destination=args.destination), ensure_ascii=False))
        finally:
            importer.close()
        return
    if args.command == "import-v08":
        from .core import ResearchService
        from .database import connect
        from .legacy import import_v08
        db = connect(storage.target(args.data_dir / "research.sqlite", "research"))
        try:
            scope = {"user_id": args.user, "workspace_id": args.workspace_id}
            if args.project:
                scope["project_id"] = args.project
            result = import_v08(ResearchService(db, None), args.source, scope=scope,
                workspace_root=args.workspace_root, model={"base_url": args.base_url, "model": args.model},
                command_id=args.command_id, max_steps=args.max_steps, max_total_tokens=args.max_total_tokens,
                session_id=args.session_id)
            print(json.dumps({key: result[key] for key in ("id", "status", "working_directory", "budget")}, ensure_ascii=False))
        finally:
            db.close()
        return
    host, separator, port = args.listen.rpartition(":")
    if not separator or not ipaddress.ip_address(host).is_loopback:
        parser.error("The local research adapter listens on loopback; use the product host for remote access")
    if args.workers < 1 or (args.background_workers is not None and args.background_workers < 1) or args.interval <= 0:
        parser.error("workers and interval must be positive")
    logging.Formatter.converter = time.gmtime
    logging.basicConfig(level=logging.INFO,
        format="%(asctime)s.%(msecs)03dZ %(levelname)s %(name)s [pid=%(process)d thread=%(threadName)s]: %(message)s",
        datefmt="%Y-%m-%dT%H:%M:%S")
    application = ResearchApplication(args.data_dir, HttpHarnessClient(args.harness),
                                      universe_executable=args.universe, storage=storage)
    def initialize():
        from .extensions import prepare_defaults
        prepare_defaults(application.gateway.capabilities()["workspace_root"], application.gateway)

    maintenance = Maintenance()
    worker = ResearchWorker(application, workers=args.workers, background_workers=args.background_workers,
                            interval=args.interval, maintenance=maintenance)
    application.wake = worker.wake
    server = ResearchHTTPServer((host, int(port)), application, maintenance=maintenance)
    previous = {}
    for name in ("SIGINT", "SIGTERM", "SIGBREAK"):
        if hasattr(signal, name):
            signum = getattr(signal, name)
            previous[signum] = signal.signal(signum, lambda *_: maintenance.begin_shutdown())
    logging.getLogger(__name__).info(
        "Research API listening at http://%s:%s; parent_pid=%s python=%s base_python=%s",
        *server.server_address, os.getppid(), sys.executable,
        getattr(sys, "_base_executable", sys.executable))
    try:
        serve_until_shutdown(server, worker, initialize=initialize)
    finally:
        for signum, handler in previous.items():
            signal.signal(signum, handler)


if __name__ == "__main__":
    main()
