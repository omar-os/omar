#!/usr/bin/env python3
"""A physical action takes events from outside into one running program.

Against a real session, `omarc` and code reactions: a signed GitHub webhook, a
webhook from any sender, the Mission Control button's route and `omar schedule`
all reach the same run, handled in arrival order with the reaction's state
carried across them. Events through a source the action does not declare,
forged deliveries, wrong types and unknown ports are refused; a program without
`from`, or whose secret the vault cannot give, does not start. The run waits on
an empty queue until stopped, a stopped run accepts nothing, and the webhook's
URL then serves the next run of the same workflow.
"""
import hashlib
import hmac
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("OMAR_BIN", REPO / "target/debug/omar")).resolve()

PROGRAM = """\
team Intake {
    physical action pr_event : string from webhook(github, secret = "hooks/github")
    physical action ci : int from webhook(bearer, secret = "hooks/ci")
    physical action note : string from button("Add a note"), api
    output latest : string
    state count : int = 0

    reaction(pr_event, ci, note) -> latest {=
        self.count += 1;
        let ci = ci.map(|build| format!("build {build}"));
        latest = Some(format!("#{} {}", self.count, pr_event.or(note).or(ci).unwrap_or_default()));
    =}
}

main PrIntake {
    intake = Intake()
}
"""


def http(method, url, body=None, headers=None, raw=None, timeout=10):
    data = raw if raw is not None else (None if body is None else json.dumps(body).encode())
    request = urllib.request.Request(url, data=data, method=method,
                                     headers={"content-type": "application/json", **(headers or {})})
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, json.loads(response.read() or b"null")
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read() or b"null")


def main():
    assert shutil.which("tmux"), "tmux is required"
    with tempfile.TemporaryDirectory(prefix="omar-physical-", dir="/tmp", ignore_cleanup_errors=True) as directory:
        root = Path(directory)
        home, source = root / "home", root / "source"
        for path in (home, source):
            path.mkdir()
        # A code reaction is built with cargo, which a fresh HOME would hide.
        env = dict(os.environ, HOME=str(home),
                   CARGO_HOME=os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
                   RUSTUP_HOME=os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")))
        for key in ("TMUX", "TMUX_PANE", "OMAR_TMUX_SERVER", "OMAR_SESSION_ID", "OMAR_STATE_DIR", "OMAR_HOME", "OMAR_EA_ID"):
            env.pop(key, None)
        (source / "PrIntake.omar").write_text(PROGRAM)
        github, bearer = "github-hook-secret", "ci-hook-secret"

        def omar(*args, check=True, stdin=""):
            result = subprocess.run([str(BIN), *args], cwd=source, env=env, text=True,
                                    input=stdin, capture_output=True, timeout=300)
            if check:
                assert result.returncode == 0, f"{args}: {result.stdout}\n{result.stderr}"
            return result

        def refused(why, *args):
            result = omar("-s", "phys", *args, check=False)
            assert result.returncode != 0 and why in result.stderr, (args, result.stdout, result.stderr)

        try:
            session = json.loads(omar("up", "--no-ea", "-s", "phys", "--json").stdout)
            full = session["url"]

            # What can trigger it must be said, and its secrets be readable.
            (source / "NoSource.omar").write_text("""\
team Intake {
    physical action go
    output done : string
    reaction(go) -> done {= done = Some("x".into()); =}
}
main NoSource { intake = Intake() }
""")
            refused("from", "run", "NoSource.omar")
            refused("omar passwd", "run", "PrIntake.omar")
            omar("-s", "phys", "passwd", stdin="pw\n")
            refused("hooks/github", "run", "PrIntake.omar")
            omar("-s", "phys", "unlock", stdin="pw\n")
            omar("-s", "phys", "secret", "set", "hooks/github", stdin=github + "\n")
            omar("-s", "phys", "secret", "set", "hooks/ci", stdin=bearer + "\n")
            # With a password set, the API is for a signed-in browser or this
            # user's own tools; a webhook has neither.
            tokens = list(home.glob(".omar/**/serve.token"))
            assert len(tokens) == 1, tokens
            local = {"authorization": f"Bearer {tokens[0].read_text()}"}

            def api(method, path, body=None):
                return http(method, f"{full}{path}", body, local)

            def start():
                run_id = json.loads(omar("-s", "phys", "run", "PrIntake.omar").stdout)["run_id"]
                triggers = json.loads(omar("-s", "phys", "triggers", run_id, "--json").stdout)
                return run_id, {action["name"]: action.get("webhook_path") for action in triggers["actions"]}

            def note(run_id, text):
                """Send it once the run's clock has started; refused until then."""
                end = time.monotonic() + 240
                while (sent := omar("-s", "phys", "schedule", run_id, "intake.note", text, check=False)).returncode:
                    assert "not accepting" in sent.stderr or "not running" in sent.stderr, sent.stderr
                    record = api("GET", f"/v1/runs/{run_id}")[1]
                    assert record["status"] in ("starting", "running"), record
                    assert time.monotonic() < end, f"the run never accepted an event: {sent.stderr}"
                    time.sleep(0.5)
                return json.loads(sent.stdout)["tag"]

            payload = json.dumps({"action": "synchronize", "number": 359,
                                  "pull_request": {"number": 359, "head": {"sha": "0a3f7b3"}},
                                  "repository": {"full_name": "omar-os/omar"}, "sender": {"login": "dev"}}).encode()

            def deliver(event, key=github, path=None, body=payload):
                signature = "sha256=" + hmac.new(key.encode(), body, hashlib.sha256).hexdigest()
                return http("POST", full + (path or hooks["intake.pr_event"]), raw=body,
                            headers={"X-GitHub-Event": event, "X-GitHub-Delivery": "ci-1", "X-Hub-Signature-256": signature})

            def build(body, key=bearer):
                return http("POST", full + hooks["intake.ci"], raw=body, headers={"authorization": f"Bearer {key}"})

            def stop(run_id):
                omar("-s", "phys", "stop", run_id)
                end = time.monotonic() + 60
                while (record := api("GET", f"/v1/runs/{run_id}")[1])["status"] != "stopped":
                    assert time.monotonic() < end, record
                    time.sleep(0.3)
                return record

            run_id, hooks = start()
            shown = omar("-s", "phys", "triggers", run_id).stdout
            for expected in (full + hooks["intake.pr_event"], "application/json", "hooks/github",
                             'button "Add a note"', f"omar schedule {run_id} intake.note VALUE"):
                assert expected in shown, shown
            actions = f"/v1/runs/{run_id}/actions"

            # Every source feeds the one run, in arrival order.
            tags = [note(run_id, "from the command line")]
            for status, answer in (api("POST", f"{actions}/intake.note", {"value": "over HTTP"}),
                                   api("POST", f"{actions}/intake.note/button", {"value": "pressed"}),
                                   build(b"17"),
                                   deliver("pull_request")):
                assert status == 202, answer
                tags.append(answer["tag"])
            key = [(tag["timestamp"], tag["microstep"]) for tag in tags]
            assert key == sorted(key) and len(set(key)) == 5, tags

            # Only through a source the action declares.
            assert api("POST", f"{actions}/intake.pr_event", {"value": "x"})[0] == 403
            assert api("POST", f"{actions}/intake.ci/button", {"value": 1})[0] == 403
            refused("from api", "schedule", run_id, "intake.pr_event", "x")
            refused("not a physical action", "schedule", run_id, "intake.latest", "x")
            assert api("POST", f"{actions}/intake.latest", {"value": "x"})[0] == 404
            assert api("POST", f"{actions}/intake.note", {"value": 5})[0] == 400
            assert build(b"not a number")[0] == 400

            # A delivery gets in by its secret alone, and that opens nothing else.
            assert deliver("ping", body=b'{"zen":"hi"}')[0] == 200
            assert deliver("pull_request", key="forged")[0] == 401
            assert build(b"17", key="forged")[0] == 401
            nowhere = deliver("pull_request", path=hooks["intake.pr_event"].replace("pr_event", "note"))
            assert nowhere == deliver("pull_request", key="forged"), nowhere
            assert http("GET", f"{full}/v1/runs/{run_id}", headers={"authorization": f"Bearer {bearer}"})[0] == 401

            # An empty queue is not the end: the run is still there to hear more.
            time.sleep(2)
            assert api("GET", f"/v1/runs/{run_id}")[1]["status"] == "running"
            record = stop(run_id)
            assert record["state"]["intake.count"] == 5, record
            number, summary = record["outputs"]["intake.latest"].split(" ", 1)
            assert number == "#5", record
            assert json.loads(summary) == {"event": "pull_request", "delivery": "ci-1", "action": "synchronize",
                                           "repo": "omar-os/omar", "pr": 359, "sha": "0a3f7b3", "sender": "dev"}
            refused("not running", "schedule", run_id, "intake.note", "late")
            assert api("POST", f"{actions}/intake.note/button", {"value": "late"})[0] == 409
            assert deliver("pull_request")[0] == 401

            # The sender was set up once: the same URL serves the next run.
            before = dict(hooks)
            again, hooks = start()
            assert again != run_id and hooks == before, (before, hooks)
            note(again, "up")
            assert deliver("pull_request")[0] == 202
            assert stop(again)["state"]["intake.count"] == 2
            print("PASS: two webhooks, a button, HTTP and `omar schedule` feed one run in arrival order; undeclared "
                  "sources, forged deliveries and bad types are refused; the webhook URL serves the next run")
        finally:
            omar("rm", "-s", "phys", check=False)


if __name__ == "__main__":
    main()
