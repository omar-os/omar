#!/usr/bin/env python3
"""Native TUI double: refuse readiness until the exact startup choice arrives."""
import os
from pathlib import Path
import select
import subprocess
import sys
import time
import tty

# `claude-bypass` follows the trust dialog with the bypass-permissions
# warning, as Claude Code does on a machine that never accepted it.
bypass = sys.argv[1] == 'claude-bypass'
if bypass:
    sys.argv[1] = 'claude'
# `claude-repo` shows the v2.1.353 dialog for a git worktree, which names
# the repository's common dir and has no "Accessing workspace:" line.
repo = sys.argv[1] == 'claude-repo'
if repo:
    sys.argv[1] = 'claude'
backend, log_path = sys.argv[1:]
log = Path(log_path)
tty.setraw(sys.stdin.fileno())
# `claude-unknown` stops on a dialog OMAR has no startup gate for, and
# starts only once a person answers it with Enter.
if backend == 'claude-unknown':
    sys.stdout.write('\x1b[2J\x1b[H' + "Allow external CLAUDE.md file imports?\r\n\r\n"
                     "\u276f 1. Yes, allow external imports\r\n"
                     "  2. No, disable external imports\r\n\r\n"
                     "Enter to confirm \u00b7 Esc to exit")
    sys.stdout.flush()
    data = b''
    while not data.endswith(b'\r'):
        data += os.read(sys.stdin.fileno(), 1024)
    log.write_bytes(data)
    # Through its launch, as Claude Code says by running OMAR's
    # SessionStart hook, which clears the launch.
    saved = Path(os.environ['TMUX_TMPDIR'], 'omar-env').read_text().split()
    os.environ.update(zip(['TMUX', 'TMUX_PANE'], saved))
    subprocess.run(['tmux', 'set-option', '-u', '-t', os.environ['TMUX_PANE'],
                    '@omar_launch_since'], check=True)
    sys.stdout.write('\x1b[2J\x1b[HClaude Code\r\n\u276f ')
    sys.stdout.flush()
    while True:
        time.sleep(1)
# `claude-deaf` paints its dialog before it reads keys, as Claude Code
# sometimes does, and loses whatever arrives in that window.
deaf = backend == 'claude-deaf'
if deaf:
    backend = 'claude'
if backend == 'claude':
    dialog = ("Accessing workspace:\r\n/tmp/team/worktree\r\n"
              "Claude Code'll be able to read, edit, and execute files here.\r\n"
              "❯ No, exit\r\n  Yes, I trust this folder\r\n"
              "Enter to confirm · Esc to cancel")
    if repo:
        dialog = (" Trust this repository?\r\n\r\n"
                  " /tmp/team/workspace-history/u1/repository.git\r\n"
                  " Opened from /tmp/team/workspaces/u1/worktree\r\n\r\n"
                  " Files here can run code without asking. Learn more\r\n\r\n"
                  " ❯ No, exit\r\n   Yes, I trust this repository\r\n\r\n"
                  " enter to confirm · esc to cancel")
    expected = b'\x1b[B\r'
    ready = "Claude Code\r\n❯ "
elif backend == 'codex':
    dialog = ("Update available · 1.0 → 2.0\r\n"
              "› 1. Update now (runs `brew upgrade codex`)\r\n"
              "  2. Skip\r\n  3. Skip until next version\r\n"
              "enter continue · esc skip")
    expected = b'\x1b'
    ready = "OpenAI Codex\r\n› "
else:
    sys.stdout.write('\x1b[2J\x1b[HApprove running a command?\r\n❯ Yes\r\n  No')
    sys.stdout.flush()
    while True:
        with log.open('ab') as output:
            output.write(os.read(sys.stdin.fileno(), 1024))
# Paint the gate after launch has returned, as real backends do.
time.sleep(0.2)
sys.stdout.write('\x1b[2J\x1b[H' + dialog)
sys.stdout.flush()
data = b''
if deaf:
    until = time.monotonic() + 0.5
    while (left := until - time.monotonic()) > 0:
        if select.select([sys.stdin], [], [], left)[0]:
            os.read(sys.stdin.fileno(), 1024)
if backend == 'claude':
    while len(data) < 3:
        data += os.read(sys.stdin.fileno(), 1024)
    log.write_bytes(data)
    if data != b'\x1b[B':
        raise RuntimeError(f'Confirmed before selection repainted: {data!r}')
    time.sleep(0.2)
    dialog = dialog.replace('❯ No, exit', '  No, exit').replace(
        '  Yes, I trust this', '❯ Yes, I trust this')
    sys.stdout.write('\x1b[2J\x1b[H' + dialog)
    sys.stdout.flush()
while len(data) < len(expected):
    data += os.read(sys.stdin.fileno(), 1024)
log.write_bytes(data)
if data != expected:
    raise RuntimeError(f'Wrong choice for {backend}: {data!r}')
# Leave the old dialog visible briefly: it must not be answered twice.
time.sleep(0.4)
if bypass:
    warning = ("WARNING: Claude Code running in Bypass Permissions mode\r\n"
               "❯ No, exit\r\n  Yes, I accept\r\n"
               "Enter to confirm · Esc to cancel")
    sys.stdout.write('\x1b[2J\x1b[H' + warning)
    sys.stdout.flush()
    for key, repaint in ((b'\x1b[B', True), (b'\r', False)):
        data = b''
        while len(data) < len(key):
            data += os.read(sys.stdin.fileno(), 1024)
        with log.open('ab') as output:
            output.write(data)
        if data != key:
            raise RuntimeError(f'Wrong choice for the bypass warning: {data!r}')
        if repaint:
            time.sleep(0.2)
            warning = warning.replace('❯ No, exit', '  No, exit').replace(
                '  Yes, I accept', '❯ Yes, I accept')
            sys.stdout.write('\x1b[2J\x1b[H' + warning)
            sys.stdout.flush()
    time.sleep(0.4)
sys.stdout.write('\x1b[2J\x1b[H' + ready)
sys.stdout.flush()
frame = 0
while True:
    # A ready Codex composer animates continuously. Its markers remain stable,
    # but requiring the entire viewport to stop changing would deadlock startup.
    frame += 1
    sys.stdout.write(f'\x1b[12;1Hanimation frame {frame}')
    sys.stdout.flush()
    if log.with_suffix('.again').exists():
        sys.stdout.write('\x1b[2J\x1b[H' + dialog)
        sys.stdout.flush()
        log.with_suffix('.again').unlink()
    if select.select([sys.stdin], [], [], 0.025)[0]:
        with log.open('ab') as output:
            output.write(os.read(sys.stdin.fileno(), 1024))
