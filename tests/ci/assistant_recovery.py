#!/usr/bin/env python3
"""A Mission Control chat recovers when its assistant's terminal is gone.

The assistant's tmux session, then the whole tmux server, is killed while the
session daemon keeps running; the next message relaunches the assistant, which
resumes its conversation and answers that message once. Then Restart assistant.
The fake `claude` speaks print mode's stream-json under OMAR's real protocol
runner, and keeps its transcript where Claude Code does. No model calls.
"""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
import time
import urllib.error
import urllib.request

from scratch_session import assert_none_left, scratch

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("OMAR_BIN", REPO / "target/debug/omar")).resolve()
PREFIX = "omar-recover-"
NAME = "recover"

FAKE = r'''#!/usr/bin/env python3
import json, os, sys, urllib.request
from pathlib import Path
if "--version" in sys.argv:
    sys.exit(print("2.1.353 (Claude Code)"))
# The sign-in probe, answered as the real CLI does: not a launch.
if sys.argv[1:3] == ["auth", "status"]:
    sys.exit(print(json.dumps({"loggedIn": True})))
home = Path(os.environ["HOME"])
log = home / "claude.jsonl"
def note(**entry):
    with log.open("a") as out:
        out.write(json.dumps(entry) + "\n")
resumed = "--resume" in sys.argv
session = sys.argv[sys.argv.index("--resume" if resumed else "--session-id") + 1]
note(launch=session, resumed=resumed, pid=os.getpid())
if (home / "broken").exists():
    sys.exit("claude: the disk is full")
serve = json.loads(Path(os.environ["OMAR_MCP_CONTEXT_FILE"]).read_text())["serve"]
transcript = home / ".claude/projects/scratch" / f"{session}.jsonl"
transcript.parent.mkdir(parents=True, exist_ok=True)
def emit(event):
    print(json.dumps(event), flush=True)
for line in sys.stdin:
    message = json.loads(line)
    if message.get("type") != "user":
        continue
    text = message["message"]["content"]
    note(message=text)
    with transcript.open("a") as out:
        out.write(json.dumps(text) + "\n")
    emit({"type": "system", "subtype": "init", "session_id": session})
    # The message itself, not the saved transcript quoting it.
    if "\nPLEASE HANG\n" in text:
        while True:
            sys.stdin.readline() or sys.exit()
    turn = len(transcript.read_text().splitlines())
    reply = {"token": serve["token"], "text": f"turn {turn} of {session}"}
    urllib.request.urlopen(urllib.request.Request(
        f"http://{serve['endpoint']}/v1/agent/reply", data=json.dumps(reply).encode(), method="POST"), timeout=30)
    emit({"type": "result", "subtype": "success", "is_error": False, "result": "done"})
'''


def eventually(check, what, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.1)
    raise AssertionError(what)


def main():
    with scratch(PREFIX, BIN, NAME) as root:
        home, shims, work = root / "home", root / "bin", root / "work"
        for path in (home, shims, work):
            path.mkdir()
        fake = shims / "claude"
        fake.write_text(FAKE)
        fake.chmod(0o700)
        env = {k: v for k, v in os.environ.items() if not k.startswith("OMAR_") and k not in ("TMUX", "TMUX_PANE")}
        env.update(HOME=str(home), TMUX_TMPDIR=str(root / "tmux"),
                   # No other directory, whose real `claude` could stand in for the fake.
                   PATH=f"{shims}:/usr/bin:/bin")

        def omar(*args):
            result = subprocess.run([str(BIN), *args], cwd=work, env=env, text=True, capture_output=True, timeout=120)
            assert result.returncode == 0, f"{args}: {result.stdout}\n{result.stderr}"
            return result.stdout

        def call(method, path, body=None, base=None):
            request = urllib.request.Request(f"{base or url}{path}", method=method,
                                             data=None if body is None else json.dumps(body).encode())
            try:
                with urllib.request.urlopen(request, timeout=90) as response:
                    return response.status, json.loads(response.read())
            except urllib.error.HTTPError as error:
                return error.code, json.loads(error.read())

        def tmux(*args, check=True):
            # Never a server outside this scratch directory.
            command = ["tmux", "-L", server, *args]
            assert Path(env["TMUX_TMPDIR"]).is_relative_to(root), env["TMUX_TMPDIR"]
            return subprocess.run(command, env=env, text=True, capture_output=True, check=check)

        def entries(kind):
            path = home / "claude.jsonl"
            lines = path.read_text().split("\n")[:-1] if path.exists() else []
            return [entry for entry in map(json.loads, lines) if kind in entry]

        def messages():
            return call("GET", "/v1/chat")[1]["messages"]

        def replies():
            return [m["text"] for m in messages() if m["role"] == "assistant" and not m.get("runtime")]

        def answered(text, turn):
            """`text` is sent, reaches the assistant once, and gets its answer
            from turn `turn` of the conversation the chat opened."""
            status, body = call("POST", "/v1/chat", {"text": text})
            assert status == 202, (status, body)
            eventually(lambda: f"turn {turn} of {conversation}" in replies(), f"no answer to {text!r}: {replies()}")
            assert once(text), entries("message")

        def once(text):
            """On a line of its own; the saved transcript quotes it as JSON."""
            own = [entry["message"] for entry in entries("message") if f"\n{text}\n" in entry["message"] + "\n"]
            return len(own) == 1 and own[0].count(text) == 1 and [m["text"] for m in messages()].count(text) == 1

        session = json.loads(omar("-a", "claude", "up", "-s", NAME, "--json", "--view-address", "127.0.0.1:0"))
        url, server = session["url"], session["tmux_server"]
        pane = eventually(lambda: next((n for n in tmux("list-sessions", "-F", "#S").stdout.split() if n.endswith("ea-0")), None),
                          "the assistant has no tmux session")
        # Another agent's terminal, which no recovery may touch.
        tmux("new-session", "-d", "-s", "bystander", "sleep", "600")
        conversation = eventually(lambda: entries("launch"), "the assistant never started")[0]["launch"]
        answered("first message", 1)

        def relaunched(count):
            launches = eventually(lambda: len(found := entries("launch")) >= count and found, f"{count} launches: {entries('launch')}")
            assert len(launches) == count, launches
            assert launches[-1] == {**launches[-1], "launch": conversation, "resumed": True}, launches[-1]

        # The assistant's session is gone.
        tmux("kill-session", "-t", f"={pane}")
        answered("after its session was killed", 2)
        relaunched(2)

        # The whole tmux server is gone.
        socket = tmux("display-message", "-p", "#{socket_path}").stdout.strip()
        assert Path(socket).resolve().is_relative_to(root), socket
        print(f"killing the scratch tmux server at {socket}", flush=True)
        tmux("kill-server")
        answered("after its tmux server was killed", 3)
        relaunched(3)

        # Its pane is held after its process exited.
        tmux("set-option", "-w", "-t", f"={pane}:", "remain-on-exit", "on")
        os.kill(int(tmux("display-message", "-p", "-t", f"={pane}:", "#{pane_pid}").stdout), 9)
        eventually(lambda: tmux("display-message", "-p", "-t", f"={pane}:", "#{pane_dead}").stdout.strip() == "1", "the pane is not held")
        answered("after its process exited", 4)
        relaunched(4)

        # Two messages at once start one assistant, and each arrives once.
        tmux("kill-session", "-t", f"={pane}")
        pair = ["one of two", "two of two"]
        with ThreadPoolExecutor(2) as pool:
            sent = list(pool.map(lambda text: call("POST", "/v1/chat", {"text": text}), pair))
        assert [status for status, _ in sent] == [202, 202], sent
        eventually(lambda: f"turn 6 of {conversation}" in replies(), f"both were not answered: {replies()}")
        relaunched(5)
        assert all(map(once, pair)), entries("message")
        print("PASS: a message relaunches a lost assistant, once, in its saved conversation", flush=True)

        # A turn that hangs: Restart ends it, and the conversation goes on.
        tmux("new-session", "-d", "-s", "bystander", "sleep", "600")
        bystander = tmux("display-message", "-p", "-t", "=bystander:", "#{pane_pid}").stdout
        before = messages()
        assert call("POST", "/v1/chat", {"text": "PLEASE HANG"})[0] == 202
        eventually(lambda: once("PLEASE HANG"), "the hanging turn did not start")
        assert call("POST", "/v1/agent/restart", base=session["view_url"])[0] == 403, "view-only access restarted it"
        assert len(entries("launch")) == 5
        status, body = call("POST", "/v1/agent/restart")
        assert status == 200, (status, body)
        relaunched(6)
        after = messages()
        assert after[:len(before)] == before, "the chat lost its history"
        assert after[-1]["interrupted"] and after[-1]["ends_turn"], after[-1]
        assert tmux("display-message", "-p", "-t", "=bystander:", "#{pane_pid}").stdout == bystander
        answered("after a restart", 8)

        # A gone assistant restarts without a message.
        tmux("kill-session", "-t", f"={pane}")
        assert call("POST", "/v1/agent/restart")[0] == 200
        relaunched(7)
        assert messages()[-1]["text"].startswith("turn 8 "), "an idle restart wrote to the chat"

        # A relaunch that fails says why, and what to press; then it recovers.
        # The turn lost with the terminal does not leave the chat busy.
        assert call("POST", "/v1/chat", {"text": "PLEASE HANG"})[0] == 202
        tmux("kill-session", "-t", f"={pane}")
        (home / "broken").touch()
        status, body = call("POST", "/v1/chat", {"text": "while broken"})
        assert status == 502 and body["restart"] and "the disk is full" in body["error"], (status, body)
        assert not call("GET", "/v1/chats")[1]["conversations"][0]["busy"]
        status, body = call("POST", "/v1/agent/restart")
        assert status == 502 and "the disk is full" in body["error"], (status, body)
        (home / "broken").unlink()
        assert call("POST", "/v1/agent/restart")[0] == 200
        answered("after a repair", len(entries("message")) + 1)

        # No CLI, no launch, and the message is not kept.
        tmux("kill-session", "-t", f"={pane}")
        fake.rename(shims / "elsewhere")
        status, body = call("POST", "/v1/chat", {"text": "nobody home"})
        assert status == 409 and "not installed" in body["error"], (status, body)
        assert "nobody home" not in json.dumps(messages())
        print("PASS: Restart recovers a stuck, gone or broken assistant and touches nothing else", flush=True)


def without_assistant():
    """`--no-ea` still launches nothing."""
    with scratch(PREFIX, BIN, "bare") as root:
        (root / "home").mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith("OMAR_") and k not in ("TMUX", "TMUX_PANE")}
        env.update(HOME=str(root / "home"), TMUX_TMPDIR=str(root / "tmux"))
        up = subprocess.run([str(BIN), "up", "--no-ea", "-s", "bare", "--json"], cwd=root, env=env, text=True,
                            capture_output=True, timeout=120)
        assert up.returncode == 0, up.stderr
        url = json.loads(up.stdout)["url"]
        for path, body, refused in (("/v1/chat", b'{"text":"hello"}', 502), ("/v1/agent/restart", b"", 409)):
            try:
                urllib.request.urlopen(urllib.request.Request(url + path, data=body, method="POST"), timeout=60)
                raise AssertionError(f"{path} was accepted")
            except urllib.error.HTTPError as error:
                answer = json.loads(error.read())
                assert error.code == refused and "started without an assistant" in answer["error"], (error.code, answer)
                assert not answer.get("restart"), answer
        print("PASS: a session started without an assistant launches none", flush=True)


def run():
    main()
    without_assistant()
    assert_none_left(PREFIX)


if __name__ == "__main__":
    run()
