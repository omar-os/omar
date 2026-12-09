#!/usr/bin/env python3
"""Test native CLI approval and terminal dismissal using a loopback model fixture."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
from urllib.request import urlopen

from approval_observers import BIN
from claude_workflow_contract import Mock as ClaudeMock


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        names = {tool.get("name") for tool in request.get("tools", [])}
        probe = "exec_command" in names and not self.server.issued.is_set()
        if probe:
            self.server.issued.set()
            arguments = {
                "cmd": "touch omar-permission-fixture",
                "sandbox_permissions": "require_escalated",
                "justification": "Allow creating the disposable approval fixture?",
            }
            item = {
                "id": "fc_probe",
                "call_id": "call_probe",
                "type": "function_call",
                "name": "exec_command",
                "arguments": json.dumps(arguments),
            }
        else:
            item = {
                "type": "message",
                "role": "assistant",
                "id": "msg_done",
                "status": "completed",
                "content": [{"type": "output_text", "text": "Done.", "annotations": []}],
            }
        response = {"id": "resp_probe" if probe else "resp_done", "output": []}
        events = [
            {"type": "response.created", "response": dict(response, status="in_progress")},
            {"type": "response.output_item.done", "output_index": 0, "item": item},
            {
                "type": "response.completed",
                "response": dict(
                    response,
                    output=[item],
                    status="completed",
                    usage={"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
                ),
            },
        ]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in events:
            self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())


def wait_for(read, description):
    deadline = time.monotonic() + 35
    while time.monotonic() < deadline:
        value = read()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError("Timed out waiting for " + description)


class ClaudeProvider(ClaudeMock):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        names = {tool.get("name") for tool in body.get("tools", [])}
        if "Bash" in names and not self.server.issued.is_set():
            self.server.issued.set()
            block = {
                "type": "tool_use",
                "id": "toolu_fixture",
                "name": "Bash",
                "input": {
                    "command": "touch omar-permission-fixture",
                    "description": "Create the disposable fixture",
                },
            }
        else:
            block = {"type": "text", "text": "Done."}
        self.reply(block, body)


def codex_env(root, home, port):
    codex_home = home / ".codex"
    codex_home.mkdir(parents=True)
    (root / ".git").mkdir()
    (codex_home / "config.toml").write_text(f"""model="gpt-5.3-codex"
model_provider="fixture"
approval_policy="on-request"
sandbox_mode="workspace-write"
check_for_update_on_startup=false
[model_providers.fixture]
name="fixture"
base_url="http://127.0.0.1:{port}/v1"
wire_api="responses"
requires_openai_auth=false
supports_websockets=false
[projects.{json.dumps(str(root))}]
trust_level="trusted"
""")
    return {"CODEX_HOME": str(codex_home)}


def claude_env(root, home, port):
    config = home / ".claude"
    config.mkdir(parents=True)
    (home / ".claude.json").write_text(
        json.dumps(
            {
                "hasCompletedOnboarding": True,
                "customApiKeyResponses": {"approved": ["local-mock-only"]},
                "projects": {str(root): {"hasTrustDialogAccepted": True, "projectOnboardingSeenCount": 1}},
            }
        )
    )
    (config / "settings.json").write_text(json.dumps({"permissions": {"ask": ["Bash(touch *)"]}}))
    return {
        "ANTHROPIC_API_KEY": "local-mock-only",
        "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{port}",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        "DISABLE_AUTOUPDATER": "1",
    }


def verify(root, provider, backend):
    home = root / "home"
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "OMAR_HOME": str(root / "omar"),
        "TERM": "xterm-256color",
        "TMPDIR": str(root),
    }
    env.update((codex_env if backend == "codex" else claude_env)(root, home, provider.server_port))

    def cli(*args):
        return subprocess.check_output([str(BIN), *args], cwd=root, env=env, text=True, timeout=120)

    session = json.loads(cli("-a", backend, "up", "-s", "permissions", "--native-approvals", "--json"))
    pane = "omar-agent-ea-0"

    def tmux(*args):
        return subprocess.check_output(["tmux", "-L", session["tmux_server"], *args], env=env, text=True)

    def approvals():
        with urlopen(session["url"] + "/v1/approvals", timeout=3) as response:
            return json.load(response)

    try:
        wait_for(lambda: any(m["state"] == "connected" for m in approvals()["monitors"]), "backend observer")
        tmux("send-keys", "-t", pane, "-l", "Run the permission fixture.")
        wait_for(
            lambda: "Run the permission fixture." in tmux("capture-pane", "-p", "-t", pane), "typed prompt"
        )
        time.sleep(0.3)
        tmux("send-keys", "-t", pane, "Enter")
        pending = wait_for(lambda: approvals()["requests"], "native permission")[0]
        assert pending["agent_id"] == "assistant", pending
        assert provider.issued.is_set()
        assert not (root / "omar-permission-fixture").exists()
        # Escape declines the request at the native TUI. Omar only observes.
        tmux("send-keys", "-t", pane, "Escape")

        def resolved():
            snapshot = approvals()
            return not snapshot["requests"] and any(
                r["request"]["request_id"] == pending["request_id"] for r in snapshot["recent"]
            )

        wait_for(resolved, "resolution of the same approval")
        assert not (root / "omar-permission-fixture").exists()
        print(
            f"PASS: {backend} paused, Omar surfaced the pending request, and terminal dismissal cleared it."
        )
    except Exception:
        print("Mock issued tool request:", provider.issued.is_set(), "Approval snapshot:", approvals())
        print(tmux("capture-pane", "-p", "-t", pane))
        raise
    finally:
        cli("rm", "-s", session["name"])


if __name__ == "__main__":
    (backend,) = sys.argv[1:]
    with ThreadingHTTPServer(
        ("127.0.0.1", 0), {"codex": Provider, "claude": ClaudeProvider}[backend]
    ) as provider:
        provider.issued = threading.Event()
        threading.Thread(target=provider.serve_forever, daemon=True).start()
        try:
            with tempfile.TemporaryDirectory(prefix="omar-p-", dir="/tmp") as folder:
                verify(Path(folder).resolve(), provider, backend)
        finally:
            provider.shutdown()
