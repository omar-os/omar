#!/usr/bin/env python3
"""The live Claude test gets past Claude's folder-trust dialog when it answers early.

Claude Code 2.1.353 drops keys for a moment after it paints "Trust this
folder?", its menu wraps, and Enter on the default "No, exit" ends it: the
nightly then waited on an empty pane. A fake dialog does the same in tmux, and
the live test's own `claude_ready` answers it the instant it paints.
Needs tmux.
"""
import importlib.util
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("live", ROOT / "tests/topology/ultracode_live.py")
live = importlib.util.module_from_spec(spec)
spec.loader.exec_module(live)

FAKE = r'''
import os, select, sys, time, tty
fd = sys.stdin.fileno()
tty.setraw(fd)
yes = False
def paint():
    no_line, yes_line = (" ", "❯") if yes else ("❯", " ")
    sys.stdout.write(f"\x1b[2J\x1b[H Trust this folder?\r\n\r\n {no_line} No, exit\r\n"
                     f" {yes_line} Yes, I trust this folder\r\n\r\n enter to confirm · esc to cancel\r\n")
    sys.stdout.flush()
paint()
end = time.time() + 0.3  # deaf, as Claude is, right after the paint
while time.time() < end:
    if select.select([fd], [], [], max(0, end - time.time()))[0]:
        os.read(fd, 64)
while True:
    data = os.read(fd, 64)
    for _ in range(data.count(b"\x1b[A") + data.count(b"\x1b[B") + data.count(b"\x1bOA") + data.count(b"\x1bOB")):
        yes = not yes
    paint()
    if b"\r" in data:
        if not yes:
            sys.exit(0)
        sys.stdout.write("\x1b[2J\x1b[H\u276f \r\n  bypass permissions on\r\n")
        sys.stdout.flush()
        time.sleep(3600)
'''


def main():
    server = f"omar-trust-{os.getpid()}"
    with tempfile.TemporaryDirectory() as tmp:
        fake = Path(tmp) / "fake_trust.py"
        fake.write_text(FAKE)
        env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
        subprocess.run(["tmux", "-L", server, "new-session", "-d", "-s", "claude", "-x", "80", "-y", "24",
                        f"{sys.executable} {fake}"], check=True, env=env)
        try:
            deadline = time.time() + 10
            while "Trust this folder?" not in live.pane(server, "claude"):
                assert time.time() < deadline, "the fake dialog never painted"
                time.sleep(0.01)
            try:
                live.wait_for(time.time() + 10, lambda: live.claude_ready(server, "claude"), "the prompt")
            except TimeoutError as err:
                alive = subprocess.run(["tmux", "-L", server, "has-session", "-t", "claude"],
                                       capture_output=True).returncode == 0
                print(f"FAIL {err}; session alive: {alive}; pane:\n{live.pane(server, 'claude')}")
                return 1
        finally:
            subprocess.run(["tmux", "-L", server, "kill-server"], capture_output=True)
    print("PASS an early answer to the trust dialog reaches the prompt")
    return 0


if __name__ == "__main__":
    sys.exit(main())
