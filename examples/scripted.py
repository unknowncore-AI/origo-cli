"""Serve four scripted replies to a study in a temporary workspace."""
import json
import os
import re
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def reply(messages, goal, steps):
    system = next(m["content"] for m in messages if m["role"] == "system")
    if system.startswith("You are Tracer,"):
        return dict(summary=steps[0], focus=goal, phases=[], next=[])
    identity = system.partition("# Current identity\n")[2]
    if not identity:
        return dict(summary=steps[-1], working_memory=goal)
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
        self.send_json({"data": [{"id": self.server.model}]})

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        message = dict(role="assistant", content=json.dumps(
            reply(request["messages"], self.server.goal, self.server.steps)))
        self.send_json({"choices": [dict(message=message, finish_reason="stop")]})


def run_study(goal, steps, model, result=None, interactive=False):
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as server:
        server.goal, server.steps, server.model = goal, steps, model
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run_session(directory, server, result, interactive)
        finally:
            server.shutdown()


def run_session(directory, server, result, interactive):
    port = server.server_port
    steps = server.steps
    env = {k: v for k, v in os.environ.items() if not k.startswith("ORIGO_")}
    env["ORIGO_DATA_DIR"] = directory
    client = env.get("QIUSHI_EXAMPLE_CLIENT")

    def qiushi(*args, **kwargs):
        return subprocess.check_output(["qiushi", *args], executable=client, env=env, text=True, **kwargs)

    if interactive:
        print("Opening a temporary study with scripted replies and computed data…", flush=True)
    try:
        qiushi("models", "connect", "custom", "--connection", "local", "--model", server.model,
              "--base-url", f"http://127.0.0.1:{port}/v1", "--key-stdin", input="local\n")
        summary = json.loads(qiushi("run", server.goal, "--max-steps", "4", "--wait", "--json"))
        session = json.loads(qiushi("session", "show", summary["id"], "--json"))
        if len(session["steps"]) != 4 or steps[-1] not in json.dumps(session, ensure_ascii=False):
            raise RuntimeError("The four steps did not deliver the numerical result.")
        if result:
            name, data = result
            path = session["session_directory"] + "/deliverables/" + name
            qiushi("files", "write", path, "-", input=data)
        if interactive:
            command = ["qiushi", "chat", "--session", summary["id"]]
            if result:
                command.extend(["--result", name])
            subprocess.run(command, executable=client, env=env, check=True)
        else:
            print(qiushi("sessions").strip())
            print(qiushi("status").strip())
            print(*steps, sep="\n")
    finally:
        qiushi("service", "down")
