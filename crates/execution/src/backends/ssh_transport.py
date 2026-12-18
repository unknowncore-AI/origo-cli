import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def main():
    request = json.load(sys.stdin)
    known_hosts = Path(request["known_hosts_file"])
    known_hosts.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="origo-ssh-") as directory:
        credential = Path(directory) / "credential"
        credential.write_text(request["credential"], encoding="utf-8")
        credential.chmod(0o600)
        environment = {name: value for name, value in os.environ.items()
                       if name in {"PATH", "HOME", "LANG", "LC_ALL", "TMPDIR"}}
        command = [
            "ssh", "-F", "/dev/null", "-T",
            "-o", "ConnectTimeout=5", "-o", "ServerAliveInterval=5",
            "-o", "ServerAliveCountMax=2", "-o", "IdentitiesOnly=yes",
            "-o", "IdentityAgent=none", "-o", "StrictHostKeyChecking=accept-new",
            "-o", "GlobalKnownHostsFile=/dev/null",
            "-o", "UserKnownHostsFile=" + str(known_hosts),
        ]
        if request["authentication"] == "password":
            askpass = Path(directory) / "askpass"
            askpass.write_text(
                "#!" + sys.executable + "\nfrom pathlib import Path\nimport sys\n"
                "sys.stdout.buffer.write(Path(__file__).with_name('credential').read_bytes() + b'\\n')\n",
                encoding="utf-8",
            )
            askpass.chmod(0o700)
            environment.update(SSH_ASKPASS=str(askpass), SSH_ASKPASS_REQUIRE="force", DISPLAY=":0")
            command.extend(["-o", "BatchMode=no", "-o", "PreferredAuthentications=password",
                            "-o", "PubkeyAuthentication=no", "-o", "KbdInteractiveAuthentication=no",
                            "-o", "NumberOfPasswordPrompts=1"])
        elif request["authentication"] == "private_key":
            command.extend(["-o", "BatchMode=yes", "-i", str(credential)])
        else:
            print(json.dumps({"error": "Unsupported SSH authentication method"}))
            return 1
        command.extend(["-p", str(request["port"]), "-l", request["username"],
                        "--", request["host"], request["command"]])
        try:
            return subprocess.run(
                command, input=json.dumps(request["payload"]).encode("utf-8"),
                env=environment, timeout=14,
            ).returncode
        except subprocess.TimeoutExpired:
            print(json.dumps({"error": "SSH control connection timed out; the original remote job was not restarted or cancelled"}))
            return 1
        except OSError as error:
            print(json.dumps({"error": "SSH transport could not start: " + str(error)}))
            return 1


if __name__ == "__main__":
    raise SystemExit(main())
