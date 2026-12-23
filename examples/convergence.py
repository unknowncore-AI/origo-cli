"""Run a four-step Qiushi Engine CLI session with a local, deterministic model endpoint."""
import json
import math
import os
import re
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

GOAL = "Estimate the order of classical RK4 for y' = -y, y(0) = 1, at t = 1."


def error(n):
    h = 1 / n
    factor = 1 - h + h**2 / 2 - h**3 / 6 + h**4 / 24
    return abs(factor**n - math.exp(-1))


errors = [error(n) for n in (16, 32, 64)]
orders = [math.log2(a / b) for a, b in zip(errors, errors[1:])]
steps = [
    "Double the step count twice and compare with exp(-1).",
    "For this equation one RK4 step multiplies y by 1 - h + h²/2 - h³/6 + h⁴/24.",
    "Absolute errors at 16, 32 and 64 steps: " + ", ".join(f"{e:.6g}" for e in errors),
    f"The observed orders are {orders[0]:.3f} and {orders[1]:.3f}, approaching four.",
]


def reply(messages):
    system = next(m["content"] for m in messages if m["role"] == "system")
    if system.startswith("You are Tracer,"):
        return dict(summary=steps[0], focus=GOAL, phases=[], next=[])
    identity = system.partition("# Current identity\n")[2]
    if not identity:
        return dict(summary=steps[-1], working_memory=GOAL)
    actor = json.JSONDecoder().raw_decode(identity)[0]["actor"]
    if actor == "SessionSpirit":
        result = {"Method": "Spirit-Response", "artifacts": [], "message": steps[-1]}
        for message in reversed(messages):
            text = message["content"]
            if message["role"] != "user" or not isinstance(text, str):
                continue
            core = re.match(r"Core Step \d+ \(Agent(\d)", text)
            if core:
                i = int(core[1])
                if "End candidate" in text:
                    result.update(completion="complete", completion_reason=steps[-1])
                else:
                    next_step = (dict(state="End") if i == 4 else
                                 dict(state="Continue", agent=f"Agent{i+1}", phase="Execute"))
                    result.update(message=steps[i-1], understanding=steps[i-1], handoff=next_step)
                break
        return result
    i = int(actor[-1])
    relay = dict(state="End" if i == 4 else "Process", tx_task=steps[i-1],
                 rx_task=steps[i % 4], rx_agent=f"Agent{i % 4 + 1}", rx_stage="Execute")
    return {"Method": "Meta-Trace", "Deep-Reasoning": steps[i-1],
            "Cell-Relay": relay, "message": steps[i-1], "artifacts": []}


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_json(self, data):
        body = json.dumps(data).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.send_json({"data": [{"id": "rk4"}]})

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        message = dict(role="assistant", content=json.dumps(reply(request["messages"])))
        self.send_json({"choices": [dict(message=message, finish_reason="stop")]})


def study(directory, port):
    env = {k: v for k, v in os.environ.items() if not k.startswith("ORIGO_")}
    env["ORIGO_DATA_DIR"] = directory

    def qiushi(*args, **kwargs):
        return subprocess.check_output(["qiushi", *args], env=env, text=True, **kwargs)

    try:
        qiushi("models", "connect", "custom", "--connection", "local", "--model", "rk4",
              "--base-url", f"http://127.0.0.1:{port}/v1", "--key-stdin", input="local\n")
        result = json.loads(qiushi("run", GOAL, "--max-steps", "4", "--wait", "--json"))
        session = json.loads(qiushi("session", "show", result["id"], "--json"))
        if len(session["steps"]) != 4 or steps[-1] not in json.dumps(session):
            raise RuntimeError("The four steps did not deliver the numerical result.")
        print(qiushi("sessions").strip())
        print(qiushi("status").strip())
        print(*steps, sep="\n")
    finally:
        qiushi("service", "down")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        study(directory, server.server_port)
