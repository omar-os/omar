#!/usr/bin/env python3
"""A stalled agent is retried instead of failing its run.

Three stub agents leave their invocation unanswered, the way Codex and Cursor
sometimes stall mid-run (`stub-ignore: N` in a prompt ignores the first N
deliveries of it). With a 2s retry period and no `within`:

- one that ignores the first delivery answers when it is told again, in the
  same worker: no restart;
- one that ignores two is restarted after the reminder goes unanswered, and
  its new worker answers;
- the same for an agent with a lifetime (`per task`): the restart is a new
  worker attempt.

The run completes with every answer: without `within` a step has no
deadline. A step's `within` still ends a run whose agent never answers, through
its handler, and a restart that would not fit before it is not
begun. There is no run-wide step timeout: `--timeout-seconds` is refused.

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

PROGRAM = '''
team Once[agent : Stub] {
    input q : int
    output a : int
    task agent(q) -> a "stub-ignore: 1 answer $(q)"
}
team Twice[agent : Stub] {
    input q : int
    output a : int
    task agent(q) -> a "stub-ignore: 2 answer $(q)"
}
team Scoped[agent : Stub per task] {
    input q : int
    output a : int
    task agent(q) -> a "stub-ignore: 2 answer $(q)"
}
main Stalls {
    once = Once()
    twice = Twice()
    scoped = Scoped()
}
'''

NEVER = '''
team Silent[agent : Stub] {
    input q : int
    output a : int
    task agent(q) -> a "stub-ignore: 1000 answer $(q)" within(4s) {=
        panic!("the agent did not answer within 4s");
    =}
}
main Hung {
    silent = Silent()
}
'''


def main():
    assert shutil.which("tmux"), "tmux is required"
    assert OMARC.exists(), f"{OMARC}: build the compiler with `cd lang && lake build`"
    with tempfile.TemporaryDirectory(prefix="omar-retry-", dir="/tmp", ignore_cleanup_errors=True) as directory:
        root = Path(directory)
        home, source = root / "home", root / "source"
        for path in (home, source):
            path.mkdir()
        env = dict(os.environ, HOME=str(home), OMARC_BIN=str(OMARC),
                   CARGO_HOME=os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
                   RUSTUP_HOME=os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")))
        for key in ("TMUX", "TMUX_PANE", "OMAR_TMUX_SERVER", "OMAR_SESSION_ID", "OMAR_STATE_DIR", "OMAR_HOME", "OMAR_EA_ID"):
            env.pop(key, None)
        (source / "stalls.omar").write_text(PROGRAM)
        (source / "hung.omar").write_text(NEVER)
        runtime = json.loads(subprocess.run([str(BIN), "up", "--no-ea", "-s", "retry", "--json"], cwd=source,
                                            env=env, text=True, capture_output=True, timeout=90, check=True).stdout)
        log = Path(runtime["directory"]) / "logs" / "runtime.log"

        def omar(*args, timeout=180):
            return subprocess.run([str(BIN), "-s", runtime["name"], *args], cwd=source, env=env, text=True,
                                  capture_output=True, timeout=timeout)

        def retries(agent):
            text = log.read_text() if log.exists() else ""
            told = [l for l in text.splitlines() if f"agent '{agent}'" in l and "telling it again" in l]
            restarted = [l for l in text.splitlines() if f"agent '{agent}'" in l and "restarting it" in l]
            return len(told), len(restarted)

        try:
            started = time.monotonic()
            done = omar("run", str(source / "stalls.omar"), "--retry-seconds", "2", "--fg",
                        "--input", "once.q=1", "--input", "twice.q=2", "--input", "scoped.q=3")
            print(done.stdout[-3000:], done.stderr[-3000:])
            assert done.returncode == 0, "the stalled run did not complete"
            assert "Topology 'Stalls' completed" in done.stdout, done.stdout
            for port in ("once.a", "twice.a", "scoped.a"):
                assert f"Output {port} = " in done.stdout, port
            assert retries("once.agent") == (1, 0), retries("once.agent")
            assert retries("twice.agent") == (1, 1), retries("twice.agent")
            assert retries("scoped.agent") == (1, 1), retries("scoped.agent")
            # Two periods, a restart and a margin: retried, not left to stall.
            assert time.monotonic() - started < 60

            refused = omar("run", str(source / "hung.omar"), "--timeout-seconds", "4", "--fg")
            assert refused.returncode != 0 and "--timeout-seconds" in refused.stderr, refused.stderr

            hung = omar("run", str(source / "hung.omar"), "--retry-seconds", "1",
                        "--fg", "--input", "silent.q=1")
            print(hung.stdout[-2000:], hung.stderr[-2000:])
            assert hung.returncode != 0, "an expired `within` did not end the run"
            assert "did not answer within 4s" in hung.stdout + hung.stderr
            # A restart (readiness wait included) would not fit in the 4s
            # `within` allows, so none is begun: the deadline is not overrun.
            assert retries("silent.agent") == (1, 0), retries("silent.agent")
            assert "too little time is left before invocation" in log.read_text()
            print("PASS: a stalled agent is told again, then restarted, and its run completes; "
                  "a per-task agent restarts as a new worker attempt; `within` still ends the run")
        except Exception:
            if log.exists():
                print("---- runtime.log ----\n" + log.read_text()[-8000:])
            raise
        finally:
            subprocess.run([str(BIN), "down", "-s", runtime["name"], "--force"], env=env, capture_output=True, timeout=60)
            subprocess.run(["tmux", "-L", runtime["tmux_server"], "kill-server"], capture_output=True)


if __name__ == "__main__":
    main()
