import json
from pathlib import Path
import runpy
import sys


def module_command(module: str, *arguments: str) -> list[str]:
    paths = sys.path if sys.flags.isolated else [str(Path(__file__).resolve().parent.parent)]
    if not sys.flags.isolated and (protocol := sys.modules.get("aros_protocol")) is not None:
        paths = [*paths, str(Path(protocol.__file__).resolve().parent)]
    cwd = Path.cwd().resolve()
    roots = list(dict.fromkeys(str(Path(path).absolute()) for path in paths
                              if path and Path(path).resolve() != cwd))
    return [sys.executable, "-I", "-B", "-u", "-X", "utf8", str(Path(__file__).resolve()),
            json.dumps(roots), module, *arguments]


if __name__ == "__main__":
    sys.path[:0] = json.loads(sys.argv[1])
    sys.argv = sys.argv[2:]
    runpy.run_module(sys.argv[0], run_name="__main__", alter_sys=True)
