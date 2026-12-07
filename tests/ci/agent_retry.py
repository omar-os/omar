#!/usr/bin/env python3
"""An unfinished turn gets a reminder. A busy or quiet open turn keeps working."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
from urllib.error import URLError
from urllib.request import urlopen

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("OMAR_BIN", REPO / "target/debug/omar")).resolve()
OMARC = Path(os.environ.get("OMARC_BIN", REPO / "lang/.lake/build/bin/omarc")).resolve()

PROGRAM = '''
team Once[agent : Stub] {
    input q : int
    output a : int
    task agent(q) -> a "stub-ignore: 1 answer $(q)"
}
team Busy[agent : Stub] {
    input q : int
    output a : int
    task agent(q) -> a "stub-busy: 7 answer $(q)"
}
team Quiet[agent : Stub] {
    input q : int
    output a : int
    task agent(q) -> a "stub-quiet: 4 stub-busy: 3 answer $(q)"
}
main Activity {
    once = Once()
    busy = Busy()
    quiet = Quiet()
}
'''

NEVER = '''
team Silent[agent : Stub] {
    input q : int
    output a : int
    task agent(q) -> a "stub-quiet: 10 answer $(q)" within(4s) {=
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
        root = Path(directory).resolve()
        home, source, tmux = root / "home", root / "source", root / "tmux"
        for path in (home, source, tmux):
            path.mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith("OMAR_") and k not in ("TMUX", "TMUX_PANE")}
        env.update(HOME=str(home), OMARC_BIN=str(OMARC), TMUX_TMPDIR=str(tmux))
        # Deadline handlers are Rust that OMAR compiles; keep the real toolchain.
        env.update(CARGO_HOME=os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
                   RUSTUP_HOME=os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")))
        (source / "activity.omar").write_text(PROGRAM)
        (source / "hung.omar").write_text(NEVER)
        runtime = json.loads(subprocess.run([str(BIN), "up", "--no-ea", "-s", "retry", "--port", "0", "--json"],
                                            cwd=source, env=env, text=True, capture_output=True, timeout=90,
                                            check=True).stdout)
        log = Path(runtime["directory"]) / "logs" / "runtime.log"

        def omar(*args, timeout=90):
            return subprocess.run([str(BIN), "-s", runtime["name"], *args], cwd=source, env=env, text=True,
                                  capture_output=True, timeout=timeout)

        def get(path):
            with urlopen(runtime["url"] + path, timeout=2) as reply:
                return json.load(reply)

        def assert_activity_in_diagram(run):
            diagram_path = None
            seen_quiet = False
            while not run.done():
                try:
                    if diagram_path is None:
                        runs = get("/v1/runs")["runs"]
                        active = next((r for r in runs if r["team"] == "Activity" and r["diagram_address"]), None)
                        if active:
                            diagram_path = f"/v1/runs/{active['run_id']}/diagram/v1/diagram"
                    if diagram_path:
                        snapshot = get(diagram_path)
                        attempts = next(agent["attempts"] for agent in snapshot["agents"] if agent["name"] == "quiet.agent")
                        step = next(step for step in snapshot["reactions"] if step["agent"] == "agent::quiet.agent")
                        if any(a.get("quiet_seconds", 0) >= 2 for a in attempts):
                            assert step["status"] == "running", step
                            seen_quiet = True
                        elif seen_quiet and step["status"] == "running":
                            return
                except URLError:
                    pass
                time.sleep(0.1)
            raise AssertionError(f"quiet report did not appear and clear during the turn (appeared={seen_quiet})")

        try:
            with ThreadPoolExecutor() as pool:
                run = pool.submit(omar, "run", str(source / "activity.omar"), "--retry-seconds", "2", "--fg",
                                  "--input", "once.q=1", "--input", "busy.q=2", "--input", "quiet.q=3")
                assert_activity_in_diagram(run)
                done = run.result()
            print(done.stdout, done.stderr)
            assert done.returncode == 0, done
            assert "Topology 'Activity' completed" in done.stdout, done.stdout
            for port in ("once.a", "busy.a", "quiet.a"):
                assert f"Output {port} = " in done.stdout, port

            attempts = {}
            for path in Path(runtime["directory"]).rglob("attempts.jsonl"):
                for line in path.read_text().splitlines():
                    record = json.loads(line)
                    attempts[record["attempt_id"]] = record
            record, = attempts.values()
            assert record["logical_agent"] == "once.agent" and record["retry"] == 0, attempts
            reminder, = record["reminders"]
            assert reminder["reason"] == "stopped without finishing", reminder
            activity = [line for line in log.read_text().splitlines() if "no activity for" in line]
            assert len(activity) == 1 and "agent 'quiet.agent' task " in activity[0], activity
            print(activity[0])

            refused = omar("run", str(source / "hung.omar"), "--timeout-seconds", "4", "--fg")
            assert refused.returncode != 0 and "--timeout-seconds" in refused.stderr, refused.stderr

            hung = omar("run", str(source / "hung.omar"), "--retry-seconds", "1",
                        "--fg", "--input", "silent.q=1")
            assert hung.returncode != 0 and "did not answer within 4s" in hung.stdout + hung.stderr, hung
            assert "restarting it" not in log.read_text()
            print("PASS: turn end prompted a reminder, active work kept running, and a quiet step was reported and cleared")
            print("PASS: within still expired while a worker stayed quiet")
        except Exception:
            if log.exists():
                print("---- runtime.log ----\n" + log.read_text()[-8000:])
            raise
        finally:
            omar("down", "--force")
            omar("rm")


if __name__ == "__main__":
    main()
