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
import socket
import subprocess
import threading
import time
import urllib.error
import urllib.request

from scratch_session import assert_none_left, scratch

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("OMAR_BIN", REPO / "target/debug/omar")).resolve()
PREFIX = "omar-recover-"
NAME = "recover"

FAKE = r'''#!/usr/bin/env python3
import json, os, sys, time, urllib.request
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
if (home / "late").exists():
    # Up, and taking messages, before it finds out it cannot work.
    time.sleep(2.5)
    sys.exit("claude: the sign-in has expired")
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

# One that queues what is sent mid-turn. HOLD waits to be let go; DIE is fatal.
CURSOR = r'''#!/usr/bin/env python3
import json, os, sys, time, urllib.request
from pathlib import Path
if "--version" in sys.argv:
    sys.exit(print("2026.12.15"))
if "status" in sys.argv:
    sys.exit(print(json.dumps({"status": "authenticated", "isAuthenticated": True})))
home = Path(os.environ["HOME"])
if (home / "broken").exists():
    sys.exit("cursor: the disk is full")
serve = json.loads(Path(os.environ["OMAR_MCP_CONTEXT_FILE"]).read_text())["serve"]
for line in sys.stdin:
    request = json.loads(line)
    result = {}
    if request.get("method") == "session/new":
        result = {"sessionId": "native"}
    if request.get("method") == "session/prompt":
        text = request["params"]["prompt"][0]["text"]
        with (home / "cursor.jsonl").open("a") as out:
            out.write(json.dumps({"message": text}) + "\n")
        # The message's own line, not the saved transcript quoting it.
        own = next(l for l in text.splitlines() if l.startswith(("HOLD ", "DIE ", "SAY ")))
        if own.startswith("DIE "):
            sys.exit("cursor: out of memory")
        while own.startswith("HOLD ") and not (home / own).exists():
            time.sleep(.05)
        reply = {"token": serve["token"], "text": f"answer to {own}"}
        urllib.request.urlopen(urllib.request.Request(
            f"http://{serve['endpoint']}/v1/agent/reply", data=json.dumps(reply).encode(), method="POST"), timeout=30)
        result = {"stopReason": "end_turn"}
    if "id" in request:
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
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
        killed = tmux("display-message", "-p", "#{socket_path}").stdout.strip()
        assert Path(killed).resolve().is_relative_to(root), killed
        print(f"killing the scratch tmux server at {killed}", flush=True)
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
        def refused(path, body=None):
            """On a loaded machine the CLI may still be starting when it is
            taken for up; it is then found gone, and the next try is told."""
            for _ in range(5):
                status, answer = call("POST", path, body)
                if status == 502:
                    return answer
                eventually(lambda: tmux("has-session", "-t", f"={pane}", check=False).returncode, "the broken assistant stays up")
            raise AssertionError((status, answer))

        body = refused("/v1/chat", {"text": "while broken"})
        assert body["restart"] and "claude: the disk is full (status 1)" in body["error"], body
        assert not call("GET", "/v1/chats")[1]["conversations"][0]["busy"]
        assert refused("/v1/agent/restart")["error"] == "claude: the disk is full (status 1)"
        (home / "broken").unlink()
        assert call("POST", "/v1/agent/restart")[0] == 200
        answered("after a repair", len(entries("message")) + 1)

        # The restart said the message that found it broken never arrived.
        told = [m["text"] for m in messages() if m.get("runtime") and "did not get" in m["text"]]
        assert len(told) == 1, told
        assert not [entry for entry in entries("message") if "\nwhile broken\n" in entry["message"]]

        already = len([m for m in messages() if m.get("restart")])

        def stopped(count):
            """The turn ended by the assistant's exit, `count` so far, offering Restart."""
            ended = eventually(lambda: len(found := [m for m in messages() if m.get("restart")][already:]) >= count and found,
                               f"the chat waits on a dead assistant: {messages()[-2:]}")
            assert len(ended) == count and ended[-1]["ends_turn"] and ended[-1]["runtime"], ended
            assert not call("GET", "/v1/chats")[1]["conversations"][0]["busy"]
            return ended[-1]["text"]

        # The CLI takes the message, then exits: the turn ends with its reason.
        tmux("kill-session", "-t", f"={pane}")
        (home / "late").touch()
        status, body = call("POST", "/v1/chat", {"text": "to one that exits late"})
        assert status == 202, (status, body)
        assert "\nclaude: the sign-in has expired (status 1)\n" in stopped(1), messages()[-1]
        # The same while restarting: the next message is not lost in silence.
        assert call("POST", "/v1/agent/restart")[0] == 200
        assert call("POST", "/v1/chat", {"text": "to one that exits late again"})[0] == 202
        stopped(2)
        (home / "late").unlink()
        assert call("POST", "/v1/agent/restart")[0] == 200
        answered("once signed in", len(entries("message")) + 1)
        # One that dies in the middle of a turn.
        assert call("POST", "/v1/chat", {"text": "PLEASE HANG"})[0] == 202
        eventually(lambda: "\nPLEASE HANG\n" in entries("message")[-1]["message"], "the turn did not start")
        tmux("kill-session", "-t", f"={pane}")
        stopped(3)
        print("PASS: a turn whose assistant exits ends with the reason and offers Restart", flush=True)

        # Events queued behind a turn outlive the assistant, in order, once.
        def queue(text):
            """As the scheduler delivers a reminder or a finished worker."""
            stamp = tmux("show-environment", "-t", f"={pane}", "OMAR_DELIVERY").stdout.strip()
            with socket.socket(socket.AF_UNIX) as inbox:
                inbox.connect(stamp.removeprefix("OMAR_DELIVERY=managed:"))
                inbox.sendall(json.dumps({"text": text, "operator": False}).encode() + b"\n")
                assert "accepted" in json.loads(inbox.makefile().readline())

        def handled(text):
            return [entry["message"] for entry in entries("message") if f"\n{text}\n" in entry["message"]]

        def hang():
            count = len(handled("PLEASE HANG"))
            assert call("POST", "/v1/chat", {"text": "PLEASE HANG"})[0] == 202
            eventually(lambda: len(handled("PLEASE HANG")) > count, "the turn did not start")

        def carried(how, lose):
            hang()
            hung = len(handled("PLEASE HANG"))
            queue(f"first event {how}")
            queue(f"second event {how}")
            lose()
            eventually(lambda: handled(f"second event {how}"), f"events queued before {how} were lost")
            order = [n for entry in entries("message") for n in ("first", "second") if f"\n{n} event {how}\n" in entry["message"]]
            assert order == ["first", "second"], order
            assert len(handled("PLEASE HANG")) == hung, "the interrupted turn ran again"

        def restarted():
            assert call("POST", "/v1/agent/restart")[0] == 200

        answered("before the events", len(entries("message")) + 1)
        carried("a restart", restarted)

        def lost():
            tmux("kill-server")
            assert call("POST", "/v1/chat", {"text": "anything to report?"})[0] == 202
        carried("the server went", lost)
        eventually(lambda: handled("anything to report?"), "the message was lost")

        # An operator's message still waiting runs, and the chat waits on it.
        inbox_file = next(home.rglob("assistant.inbox.json"))
        eventually(lambda: not json.loads(inbox_file.read_text())["pending"], "the assistant did not settle")
        runner = tmux("display-message", "-p", "-t", f"={pane}:", "#{pane_pid}").stdout.strip()
        tmux("kill-session", "-t", f"={pane}")
        eventually(lambda: subprocess.run(["ps", "-p", runner], capture_output=True).returncode, "its runner outlived it")
        hung = len(handled("PLEASE HANG"))
        inbox = json.loads(inbox_file.read_text())
        inbox["pending"].append({"id": "waiting", "text": "\nPLEASE HANG\n", "operator": True})
        inbox_file.write_text(json.dumps(inbox))
        assert call("POST", "/v1/agent/restart")[1]["busy"], "the chat does not wait on a queued message"
        eventually(lambda: len(handled("PLEASE HANG")) == hung + 1, "the queued message was lost")
        assert call("POST", "/v1/agent/restart")[1]["busy"] is False
        assert messages()[-1]["interrupted"], messages()[-1]

        # An event being handled when it was restarted runs again, and says so.
        queue("PLEASE HANG")
        eventually(lambda: "coordination event" in handled("PLEASE HANG")[-1], "the event did not start")
        hung = len(handled("PLEASE HANG"))
        restarted()
        eventually(lambda: len(handled("PLEASE HANG")) == hung + 1, "the interrupted event was lost")
        assert "stopped while handling this message" in handled("PLEASE HANG")[-1]
        # Not for ever, or one that kills it would do so at every launch.
        restarted()
        eventually(lambda: len(handled("PLEASE HANG")) == hung + 2, "the interrupted event was lost")
        restarted()
        eventually(lambda: any("PLEASE HANG" in m["text"] and m.get("runtime") for m in messages()), "a dropped event is not reported")
        answered("after a bad event", len(entries("message")) + 1)
        assert len(handled("PLEASE HANG")) == hung + 2
        print("PASS: events queued in a lost or restarted assistant are handled once, in order", flush=True)

        # No CLI, no launch, and the message is not kept.
        tmux("kill-session", "-t", f"={pane}")
        fake.rename(shims / "elsewhere")
        status, body = call("POST", "/v1/chat", {"text": "nobody home"})
        assert status == 409 and "not installed" in body["error"], (status, body)
        assert "nobody home" not in json.dumps(messages())
        print("PASS: Restart recovers a stuck, gone or broken assistant and touches nothing else", flush=True)


def waiting():
    """What waits behind a turn when the assistant dies is answered or
    reported, each message once, and no notice asks for one twice."""
    with scratch(PREFIX, BIN, "waits") as root:
        home, shims = root / "home", root / "bin"
        home.mkdir()
        shims.mkdir()
        for name, text in (("cursor-agent", CURSOR), ("claude", FAKE)):
            (shims / name).write_text(text)
            (shims / name).chmod(0o700)
        env = {k: v for k, v in os.environ.items() if not k.startswith("OMAR_") and k not in ("TMUX", "TMUX_PANE")}
        env.update(HOME=str(home), TMUX_TMPDIR=str(root / "tmux"), PATH=f"{shims}:/usr/bin:/bin")

        def omar(*args):
            return subprocess.run([str(BIN), *args], cwd=root, env=env, text=True, capture_output=True, timeout=120)

        def up(*backend):
            started = omar(*backend, "up", "-s", "waits", "--json")
            assert started.returncode == 0, started.stderr
            return json.loads(started.stdout)

        session = up("-a", "cursor")

        def call(path, body=None):
            data = None if body is None else json.dumps(body).encode()
            try:
                with urllib.request.urlopen(urllib.request.Request(session["url"] + path, data=data), timeout=90) as answer:
                    return json.loads(answer.read())
            except urllib.error.HTTPError as error:
                return json.loads(error.read())

        def tmux(*args):
            return subprocess.run(["tmux", "-L", session["tmux_server"], *args], env=env, text=True, capture_output=True).stdout

        pane = next(name for name in tmux("list-sessions", "-F", "#S").split() if name.endswith("ea-0"))

        def runs(text, log="cursor.jsonl"):
            lines = (home / log).read_text().splitlines() if (home / log).exists() else []
            return [m for m in (json.loads(line).get("message", "") for line in lines) if f"\n{text}\n" in m]

        def notices():
            return [m["text"] for m in call("/v1/chat")["messages"] if m.get("runtime")]

        def told(count):
            """The notices since the last look: `count` of them, and no more."""
            nonlocal seen
            eventually(lambda: len(notices()) >= seen + count, f"nothing was said: {notices()[seen:]}")
            new, seen = notices()[seen:], len(notices())
            assert len(new) == count, new
            return new

        def answered(text):
            answers = lambda: [m["text"] for m in call("/v1/chat")["messages"]].count(f"answer to {text}")
            eventually(answers, f"no answer to {text!r}: {call('/v1/chat')['messages'][-3:]}")
            assert answers() == 1 and len(runs(text)) == 1, text

        def send(text):
            answer = call("/v1/chat", {"text": text})
            assert "error" not in answer, answer

        def event(text):
            stamp = tmux("show-environment", "-t", f"={pane}", "OMAR_DELIVERY").strip()
            with socket.socket(socket.AF_UNIX) as inbox:
                inbox.connect(stamp.removeprefix("OMAR_DELIVERY=managed:"))
                inbox.sendall(json.dumps({"text": f"\n{text}\n", "operator": False}).encode() + b"\n")
                assert "accepted" in json.loads(inbox.makefile().readline())

        def began(text):
            eventually(lambda: runs(text), f"{text!r} did not start")

        seen = len(notices())

        # It dies on the message that waited, once the first is answered.
        send("HOLD one")
        began("HOLD one")
        send("DIE two")
        (home / "HOLD one").touch()
        answered("HOLD one")
        assert "send your message again" in told(1)[0]
        assert not call("/v1/chats")["conversations"][0]["busy"]
        call("/v1/agent/restart", {})
        send("SAY three")
        answered("SAY three")
        assert told(0) == [] and len(runs("DIE two")) == 1

        # It dies on the first: only that one is to be sent again.
        send("HOLD four")
        began("HOLD four")
        send("SAY five")
        tmux("kill-session", "-t", f"={pane}")
        notice = told(1)[0]
        assert "Send again only" in notice and notice.endswith("> HOLD four"), notice
        call("/v1/agent/restart", {})
        answered("SAY five")
        assert told(0) == [] and len(runs("HOLD four")) == 1

        # It dies on an event: nothing is.
        event("HOLD six")
        began("HOLD six")
        send("SAY seven")
        tmux("kill-session", "-t", f"={pane}")
        assert "do not need to send anything" in told(1)[0]
        (home / "HOLD six").touch()
        call("/v1/agent/restart", {})
        answered("SAY seven")
        assert told(0) == [] and len(runs("HOLD six")) == 2

        # The session goes down in the middle of a turn, with another waiting.
        def again():
            nonlocal session
            down = omar("down", "-s", "waits")
            assert down.returncode == 0, down.stderr
            session = up()
        send("HOLD eight")
        began("HOLD eight")
        send("SAY nine")
        again()
        notice = told(1)[0]
        assert "stopped while it was working on this." in notice and notice.endswith("> HOLD eight"), notice
        answered("SAY nine")
        again()
        assert told(0) == [] and len(runs("HOLD eight")) == 1

        # An event given up on by a launch that then fails.
        event("DIE ten")
        for tries in (1, 2, 3):
            eventually(lambda: len(runs("DIE ten")) == tries, f"try {tries} of the event")
            if tries < 3:
                eventually(lambda: tmux("list-panes", "-t", f"={pane}:", "-F", "#{pane_dead}").strip() != "0", "it survived")
                call("/v1/agent/restart", {})
        assert omar("down", "-s", "waits").returncode == 0
        (home / "broken").touch()
        assert omar("up", "-s", "waits", "--json").returncode, "a broken assistant started"
        (home / "broken").unlink()
        session = up()
        assert "will not be tried again" in told(1)[0]

        # Another backend, whose conversation is new, gets the chat with it.
        send("HOLD eleven")
        began("HOLD eleven")
        send("SAY twelve")
        switched = call("/v1/agent/backend", {"backend": "claude"})
        assert "error" not in switched, switched
        eventually(lambda: runs("SAY twelve", "claude.jsonl"), "the waiting message was lost")
        saved, own = runs("SAY twelve", "claude.jsonl")[0].split("</saved_conversation>")
        assert "answer to SAY nine" in saved and "SAY twelve" not in saved, "it came without the chat"
        assert told(1)[0].endswith("> HOLD eleven")

        # Claude takes a message into the running turn: both are lost with it.
        eventually(lambda: not call("/v1/chats")["conversations"][0]["busy"], "no answer from the new backend")
        send("PLEASE HANG")
        eventually(lambda: runs("PLEASE HANG", "claude.jsonl"), "the turn did not start")
        send("and this")
        again()
        notice = told(1)[0]
        assert notice.endswith("\n\n> PLEASE HANG\n>\n> and this"), notice
        print("PASS: what waits when the assistant dies is answered or reported, once", flush=True)


def one_launch():
    """A message sent while Restart waits on its launch does not launch another."""
    with scratch(PREFIX, BIN, "once") as root:
        home, shims = root / "home", root / "bin"
        home.mkdir()
        shims.mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith("OMAR_") and k not in ("TMUX", "TMUX_PANE")}
        env.update(HOME=str(home), TMUX_TMPDIR=str(root / "tmux"), PATH=f"{shims}:/usr/bin:/bin")
        # Not installed yet, so `up` leaves the launch to later.
        up = subprocess.run([str(BIN), "-a", "claude", "up", "-s", "once", "--json"], cwd=root, env=env, text=True,
                            capture_output=True, timeout=120)
        assert up.returncode == 0, up.stderr
        url = json.loads(up.stdout)["url"]
        (shims / "claude").write_text(FAKE)
        (shims / "claude").chmod(0o700)

        def post(path, body=b""):
            return urllib.request.urlopen(urllib.request.Request(url + path, data=body, method="POST"), timeout=90).status

        launches = lambda: (home / "claude.jsonl").read_text().count('"launch"') if (home / "claude.jsonl").exists() else 0
        restart = threading.Thread(target=post, args=("/v1/agent/restart",))
        restart.start()
        eventually(launches, "Restart launched nothing")
        assert post("/v1/chat", b'{"text":"hello"}') == 202
        restart.join()
        assert launches() == 1, f"{launches()} launches"
        print("PASS: a message during a restart does not launch a second assistant", flush=True)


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
    waiting()
    one_launch()
    without_assistant()
    assert_none_left(PREFIX)


if __name__ == "__main__":
    run()
