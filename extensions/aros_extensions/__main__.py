"""Select shipped packages for an explicit local workspace; no code is executed."""
from contextlib import closing
import argparse
import json
from pathlib import Path
import sys

from . import ExtensionStore, PackageError, bundled_catalog, install_bundle, workspace_installation_receipt, migrate_workspace_store, workspace_store
from .layout import store_relative_path


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("bundled", help="List complete packages included in this release")
    install = commands.add_parser("install-bundle")
    install.add_argument("bundle_id")
    install.add_argument("--workspace", required=True, type=Path)
    install.add_argument("--command-id", required=True)
    install.add_argument("--expected-revision")
    migration = commands.add_parser("migrate-workspace", help="Upgrade extension storage while retaining package identities")
    migration.add_argument("--workspace", required=True, type=Path)
    migration.add_argument("--defer-aliases", action="store_true")
    args = parser.parse_args()
    try:
        if args.action == "bundled":
            result = bundled_catalog()
        else:
            workspace = args.workspace.resolve(strict=True)
            if not workspace.is_dir():
                raise PackageError("workspace must be an existing directory")
            if args.action == "migrate-workspace":
                aliases = [] if args.defer_aliases else None
                root = migrate_workspace_store(workspace, directory_aliases=aliases)
                result = {"store_root": root.relative_to(workspace).as_posix()}
                if aliases is not None:
                    result["directory_aliases"] = aliases
                print(json.dumps(result))
                return 0
            root = workspace_store(workspace)
            with closing(ExtensionStore(root, working_root=workspace)) as store:
                result = install_bundle(store, args.bundle_id, operation_id=args.command_id,
                                        expected_revision=args.expected_revision)
            result = workspace_installation_receipt(result, store_root=store_relative_path(root))
        print(json.dumps(result, ensure_ascii=False, indent=2))
        return 0
    except (OSError, PackageError) as error:
        print(str(error), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
