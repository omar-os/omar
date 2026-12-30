#!/usr/bin/env python3
"""A deadline handler decides what an expired `within` means.

A stub agent that never answers (`stub-ignore: 1000`) is given 3s. Its task's
handler, Lingua Franca style (`within(3s) {= ... =}`), runs in its place:

- one warns and writes a fallback: the run completes with the fallback, and
  the warning is in the run's log;
- one calls `request_stop()`: the run stops, not fails;
- one panics: the run fails with the handler's message.

`within` before the prompt, where it used to go, is refused with where it
goes now, and a `within` without a handler is refused.

The real compiler, runtime and stub backend; no model.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("OMAR_BIN", REPO / "target/debug/omar")).resolve()
OMARC = Path(os.environ.get("OMARC_BIN", REPO / "lang/.lake/build/bin/omarc")).resolve()


def program(name, contract, handler):
    return f'''
team Late[agent : Stub] {{
    input q : int
    output a : string
    task agent(q) -> {contract} "stub-ignore: 1000 answer $(q)" within(3s) {{=
        {handler}
    =}}
}}
main {name} {{
    late = Late()
}}
'''


FALLBACK = program("Fallback", "a", '''eprintln!("agent missed its deadline; answering for it");
        a = Some(format!("fallback {}", q.unwrap_or(0)));''')
STOP = program("Stop", "a?", "request_stop();")
FAIL = program("Fail", "a", 'panic!("gave up on the agent");')
OLD = '''
team Late[agent : Stub] {
    input q : int
    output a : string
    task agent(q) -> a within(3s) "answer $(q)"
}
main Old {
    late = Late()
}
'''
BARE = '''
team Late[agent : Stub] {
    input q : int
    output a : string
    task agent(q) -> a "answer $(q)" within(3s)
}
main Bare {
    late = Late()
}
'''


def main():
    assert shutil.which("tmux"), "tmux is required"
    assert OMARC.exists(), f"{OMARC}: build the compiler with `cd lang && lake build`"
    with tempfile.TemporaryDirectory(prefix="omar-deadline-", dir="/tmp", ignore_cleanup_errors=True) as directory:
        root = Path(directory)
        home, source = root / "home", root / "source"
        for path in (home, source):
            path.mkdir()
        env = dict(os.environ, HOME=str(home), OMARC_BIN=str(OMARC),
                   CARGO_HOME=os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
                   RUSTUP_HOME=os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")))
        for key in ("TMUX", "TMUX_PANE", "OMAR_TMUX_SERVER", "OMAR_SESSION_ID", "OMAR_STATE_DIR", "OMAR_HOME", "OMAR_EA_ID"):
            env.pop(key, None)
        for name, text in (("fallback", FALLBACK), ("stop", STOP), ("fail", FAIL), ("old", OLD), ("bare", BARE)):
            (source / f"{name}.omar").write_text(text)
        runtime = json.loads(subprocess.run([str(BIN), "up", "--no-ea", "-s", "deadline", "--json"], cwd=source,
                                            env=env, text=True, capture_output=True, timeout=90, check=True).stdout)
        log = Path(runtime["directory"]) / "logs" / "runtime.log"

        def run(name):
            started = time.monotonic()
            done = subprocess.run([str(BIN), "-s", runtime["name"], "run", str(source / f"{name}.omar"), "--fg",
                                   "--input", "late.q=1"], cwd=source, env=env, text=True,
                                  capture_output=True, timeout=600)
            print(f"---- {name} ----\n", done.stdout[-2000:], done.stderr[-2000:])
            return done, time.monotonic() - started

        try:
            done, took = run("fallback")
            assert done.returncode == 0, "the handler's fallback did not complete the run"
            assert 'Output late.a = "fallback 1"' in done.stdout, done.stdout
            text = log.read_text()
            assert "passed its 3s deadline; running its deadline handler" in text, text[-4000:]
            assert "agent missed its deadline; answering for it" in text, text[-4000:]
            # Abandoned at the deadline, not left to the retry period (300s).
            assert took < 240, took

            done, _ = run("stop")
            assert done.returncode == 0, "request_stop() in a handler failed the run"
            assert "Output late.a" not in done.stdout, done.stdout

            done, _ = run("fail")
            assert done.returncode != 0, "a panicking handler did not fail the run"
            assert "gave up on the agent" in done.stdout + done.stderr

            done, _ = run("old")
            assert done.returncode != 0, "`within` before the prompt was accepted"
            assert "follows the prompt" in done.stdout + done.stderr

            done, _ = run("bare")
            assert done.returncode != 0, "`within` without a handler was accepted"
            assert "`within(...)` needs a handler" in done.stdout + done.stderr
            print("PASS: a deadline handler writes a fallback, stops the run, or fails it; "
                  "`within` before the prompt is refused with where it goes; a bare `within` is refused")
        except Exception:
            if log.exists():
                print("---- runtime.log ----\n" + log.read_text()[-8000:])
            raise
        finally:
            subprocess.run([str(BIN), "down", "-s", runtime["name"], "--force"], env=env, capture_output=True, timeout=60)
            subprocess.run(["tmux", "-L", runtime["tmux_server"], "kill-server"], capture_output=True)


if __name__ == "__main__":
    main()
