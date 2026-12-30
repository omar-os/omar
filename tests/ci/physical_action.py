#!/usr/bin/env python3
"""Events from outside reach physical actions in running programs.

Against a real session, `omarc` and code reactions. OMAR's API (`omar
schedule`, HTTP) schedules every physical action; a webhook delivery, let in by
its source's token alone, reaches each action that names the source, in every
run. A program whose source is unknown, or whose token the vault cannot give,
does not start, nor does one that hands a webhook token to an agent. Forged and
misdirected deliveries, a stopping, stopped or full run and a locked vault
refuse. The URL and token serve the next run unchanged, and the token is in no
file, log or trace.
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
team Intake(repo : string) {
    physical action pr_event : string from github(repo)
    // @title Add a note
    physical action note : string from Webhook("review-button"), Webhook("mobile-app")
    physical action build : int from Webhook("ci")
    physical action other : string from Webhook("review-button")
    physical action recheck : bool
    output latest : string
    state count : int = 0

    reaction(pr_event, note, build, other, recheck) -> latest {=
        self.count += 1;
        let build = build.map(|build| format!("build {build}"));
        let other = other.map(|other| format!("other {other}"));
        let recheck = recheck.map(|_| "recheck".to_string());
        latest = Some(format!("#{} {}", self.count, pr_event.or(note).or(build).or(other).or(recheck).unwrap_or_default()));
    =}
}

main PrIntake {
    intake = Intake("Omar-OS/omar")
}
"""

# `later` waits an hour in the queue; `busy` holds its tag open for a while.
SLOW = """\
team Slow {
    physical action later(delay=1h) : int from Webhook("BUILD_TOKEN")
    physical action busy : bool
    output done : string
    reaction(busy, later) -> done {=
        std::thread::sleep(std::time::Duration::from_secs(15));
        done = Some("done".into());
    =}
}

main Slow { s = Slow() }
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
        (source / "Slow.omar").write_text(SLOW)

        def omar(*args, check=True, stdin=""):
            result = subprocess.run([str(BIN), *args], cwd=source, env=env, text=True,
                                    input=stdin, capture_output=True, timeout=300)
            if check:
                assert result.returncode == 0, f"{args}: {result.stdout}\n{result.stderr}"
            return result

        def refused(why, *args):
            result = omar("-s", "phys", *args, check=False)
            assert result.returncode != 0 and why in result.stderr, (args, result.stdout, result.stderr)

        tokens = {}

        def webhook(entry, *args):
            """`omar secret webhook`: the new token, stored as `entry`, and its URL."""
            made = json.loads(omar("-s", "phys", "secret", "webhook", *args, "--json").stdout)
            assert made["name"] == entry and len(made["value"]) == 43 and made["reachable"] is False, made
            tokens.setdefault(entry, []).append(made["value"])
            return made["value"], made["url"]

        try:
            session = json.loads(omar("up", "--no-ea", "-s", "phys", "--json").stdout)
            full = session["url"]

            # Refused before it starts: an unknown source, a token as an agent's
            # environment, no vault, no entry, a locked vault.
            def program(name, declaration, agents=""):
                (source / f"{name}.omar").write_text(
                    f"team Intake{agents} {{\n {declaration}\n output done : string\n"
                    f' timer tick(1ms, 0)\n reaction(tick) -> done {{= done = Some("x".into()); =}}\n}}\nmain {name} {{ i = Intake() }}\n')
                return f"{name}.omar"
            refused("the sources are Webhook(", "run", program("Unknown", 'physical action go from GitLab("a/b")'))
            refused("is OMAR's own (webhooks/*)", "run",
                    program("Leak", 'env T(a) = vault("webhooks/ci")', "[a : Claude]"))
            refused("omar passwd", "run", "PrIntake.omar")
            omar("-s", "phys", "passwd", stdin="pw\n")
            refused("Store it: omar secret webhook ci; omar secret webhook --github omar-os/omar; ", "run", "PrIntake.omar")
            omar("-s", "phys", "unlock", stdin="pw\n")
            refused("unrecognized subcommand 'generate'", "secret", "generate", "webhooks/ci")
            refused("use omar secret webhook --github omar-os/omar", "secret", "webhook", "github/Omar-OS/omar")
            for name in ("webhooks/ci", "WebHooks/ci"):
                refused("write it without the prefix, 'ci'", "secret", "webhook", name)
            github, github_url = webhook("webhooks/github/omar-os/omar", "--github", "Omar-OS/omar")
            button, button_url = webhook("webhooks/review-button", "review-button")
            ci, ci_url = webhook("webhooks/ci", "ci")
            assert github_url == f"{full}/hooks/github/omar-os/omar" and button_url == f"{full}/hooks/review-button"
            # The one still missing, by its exact command.
            refused("Store it: omar secret webhook mobile-app", "run", "PrIntake.omar")
            shown = omar("-s", "phys", "secret", "webhook", "mobile-app").stdout
            for expected in (f"{full}/hooks/mobile-app", "Authorization: Bearer ", "not reachable from the internet"):
                assert expected in shown, shown
            # A name that looks like the place of the token is still a name.
            _, slow_url = webhook("webhooks/BUILD_TOKEN", "BUILD_TOKEN")
            shown = omar("-s", "phys", "secret", "webhook", "--replace", "BUILD_TOKEN").stdout.split("\n")
            slow = shown[2].strip()
            tokens["webhooks/BUILD_TOKEN"].append(slow)
            assert f"  URL     {slow_url}" in shown and slow_url.endswith("/hooks/BUILD_TOKEN"), "wrong URL shown"
            assert f"  Header  Authorization: Bearer {slow}" in shown, "wrong header shown"
            listed = omar("-s", "phys", "secret", "ls").stdout
            assert "webhooks/ci" in listed and ci not in listed, listed

            # With a password set, the API is for a signed-in browser or this
            # user's own tools; a webhook has neither.
            local_tokens = list(home.glob(".omar/**/serve.token"))
            assert len(local_tokens) == 1, local_tokens
            local = {"authorization": f"Bearer {local_tokens[0].read_text()}"}

            def api(method, path, body=None):
                return http(method, f"{full}{path}", body, local)

            def start(program="PrIntake.omar", *event):
                """A new run, once it accepts events; its first is a recheck."""
                run_id = json.loads(omar("-s", "phys", "run", program).stdout)["run_id"]
                event = event or ("intake.recheck", "true")
                end = time.monotonic() + 240
                while (sent := omar("-s", "phys", "schedule", run_id, *event, check=False)).returncode:
                    assert "not accepting" in sent.stderr or "not running" in sent.stderr, sent.stderr
                    record = api("GET", f"/v1/runs/{run_id}")[1]
                    assert record["status"] in ("starting", "running"), record
                    assert time.monotonic() < end, f"the run never accepted an event: {sent.stderr}"
                    time.sleep(0.5)
                return run_id, json.loads(sent.stdout)["tag"]

            def stop(run_id):
                omar("-s", "phys", "stop", run_id)
                end = time.monotonic() + 60
                while (record := api("GET", f"/v1/runs/{run_id}")[1])["status"] != "stopped":
                    assert time.monotonic() < end, record
                    time.sleep(0.3)
                return record

            def payload(repo):
                return json.dumps({"action": "synchronize", "number": 359,
                                   "pull_request": {"number": 359, "head": {"sha": "0a3f7b3"}},
                                   "repository": {"full_name": repo}, "sender": {"login": "dev"}}).encode()

            def deliver(event, key=github, repo="omar-os/omar", body=None):
                body = body or payload(repo)
                signature = "sha256=" + hmac.new(key.encode(), body, hashlib.sha256).hexdigest()
                return http("POST", github_url, raw=body,
                            headers={"X-GitHub-Event": event, "X-GitHub-Delivery": "ci-1", "X-Hub-Signature-256": signature})

            def send(url, key, body=b"hello"):
                return http("POST", url, raw=body, headers={"authorization": f"Bearer {key}"})

            assert send(button_url, button)[0] == 503, "no run is there to take it"
            run_id, first = start()
            actions = f"/v1/runs/{run_id}/actions"

            # Every source feeds the one run, in arrival order; the API reaches
            # an action whatever it is `from`.
            tags = [first]
            for status, answer in (api("POST", f"{actions}/intake.build", {"value": 17}),
                                   send(ci_url, ci, b"18")):
                assert status == 202, answer
                tags.append(answer["tag"] if "tag" in answer else answer["events"][0]["tag"])
            tags.append(json.loads(omar("-s", "phys", "schedule", run_id, "intake.pr_event", "by hand").stdout)["tag"])
            # One delivery, two actions.
            status, answer = send(button_url, button)
            assert status == 202 and {event["action"] for event in answer["events"]} == {"intake.note", "intake.other"}, answer
            assert "refused" not in answer, answer
            status, answer = deliver("pull_request")
            assert status == 202 and [event["action"] for event in answer["events"]] == ["intake.pr_event"], answer
            tags.append(answer["events"][0]["tag"])
            key = [(tag["timestamp"], tag["microstep"]) for tag in tags]
            assert key == sorted(key) and len(set(key)) == len(key), tags

            refused("not a physical action", "schedule", run_id, "intake.latest", "x")
            assert api("POST", f"{actions}/intake.latest", {"value": "x"})[0] == 404
            assert api("POST", f"{actions}/intake.note", {"value": 5})[0] == 400
            assert send(ci_url, ci, b"not a number")[0] == 400

            # A delivery gets in by its source's token alone, and that opens
            # nothing else; a stranger cannot tell which sources exist.
            assert deliver("ping", body=b'{"zen":"hi"}')[0] == 200
            stranger = send(f"{full}/hooks/none", "forged")
            assert stranger[0] == 401
            for answer in (deliver("pull_request", key="forged"), send(button_url, "forged"), send(button_url, ci),
                           send(github_url, github), http("POST", button_url, raw=b"hello")):
                assert answer == stranger, answer
            status, answer = deliver("pull_request", repo="omar-os/web")
            assert status == 403 and "omar-os/omar" in answer["error"], answer
            assert http("GET", f"{full}/v1/runs/{run_id}", headers={"authorization": f"Bearer {button}"})[0] == 401

            # An empty queue is not the end: the run is still there to hear more.
            time.sleep(2)
            assert api("GET", f"/v1/runs/{run_id}")[1]["status"] == "running"
            record = stop(run_id)
            # Seven events: note and other may share a tag, so six or seven.
            assert record["state"]["intake.count"] in (6, 7), record
            summary = record["outputs"]["intake.latest"].split(" ", 1)[1]
            assert json.loads(summary) == {"event": "pull_request", "delivery": "ci-1", "action": "synchronize",
                                           "repo": "omar-os/omar", "pr": 359, "sha": "0a3f7b3", "sender": "dev"}
            refused("not running", "schedule", run_id, "intake.recheck", "true")
            assert deliver("pull_request")[0] == 503

            # A run holds 1,000 events it has not run, and refuses more for now;
            # one asked to stop refuses all, though its tag has yet to close.
            held, _ = start("Slow.omar", "s.busy", "true")
            for number in range(1000):
                status, answer = send(slow_url, slow, str(number).encode())
                assert status == 202, (number, answer)
            later = f"/v1/runs/{held}/actions/s.later"
            for status, answer in (send(slow_url, slow, b"1"), api("POST", later, {"value": 1})):
                assert status == 429 and "send this one again later" in answer["error"], answer
            assert api("POST", f"/v1/runs/{held}/actions/s.busy", {"value": True})[0] == 429
            omar("-s", "phys", "stop", held)
            assert api("GET", f"/v1/runs/{held}")[1]["status"] == "stopping", "its tag is still open"
            assert send(slow_url, slow, b"1")[0] == 503 and api("POST", later, {"value": 1})[0] == 409
            stop(held)

            # The sender was set up once: the same URL and token serve the next run.
            again, _ = start()
            assert again != run_id
            assert deliver("pull_request")[0] == 202
            # A token is replaced only on request; without --replace it stays.
            refused("To replace it anyway: omar secret webhook --replace ci", "secret", "webhook", "ci")
            refused("omar secret webhook --github --replace omar-os/omar", "secret", "webhook", "--github", "omar-os/OMAR")
            assert send(ci_url, ci, b"1")[0] == 202 and deliver("pull_request")[0] == 202
            # A replaced token counts at once, and the old one no more.
            new, new_url = webhook("webhooks/ci", "ci", "--replace")
            assert new_url == ci_url and new != ci
            assert send(ci_url, ci, b"1")[0] == 401 and send(ci_url, new, b"1")[0] == 202
            # `omar passwd` locks running sessions: later, not never.
            omar("-s", "phys", "passwd", stdin="pw\npw2\n")
            # A program that needs only a token does not start on the old key,
            # before anything else has tried it. (`omar run` would ask for the
            # password.)
            locked = (source / program("Locked", 'physical action go : int from Webhook("ci")')).read_text()
            status, answer = api("POST", "/v1/runs", {"program": locked, "filename": "Locked.omar", "inputs": {}})
            assert status == 409 and "the vault is locked" in answer["error"], answer
            status, answer = send(ci_url, new, b"2")
            assert status == 503 and "locked" in answer["error"], answer
            omar("-s", "phys", "unlock", stdin="pw2\n")
            assert send(ci_url, new, b"2")[0] == 202
            stop(again)

            # No token in what OMAR keeps: bytecode, records, traces, logs.
            omar("-s", "phys", "secret", "rm", "webhooks/mobile-app")
            secret = [token.encode() for made in tokens.values() for token in made]
            read = 0
            for path in home.rglob("*"):
                if path.is_file() and not path.is_symlink() and path.stat().st_size < 50_000_000:
                    data = path.read_bytes()
                    read += 1
                    assert not any(token in data for token in secret), f"a webhook token is in {path}"
            assert read > 10 and list(home.rglob("program.json")), read
            print("PASS: webhooks, HTTP and `omar schedule` feed one run in arrival order; one delivery reaches two "
                  "actions; unknown sources, missing tokens and forged or misdirected deliveries are refused, "
                  "as are events for a stopping or full run; URL and token serve the next run; no token is on disk")
        finally:
            omar("rm", "-s", "phys", check=False)


if __name__ == "__main__":
    main()
