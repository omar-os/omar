#!/usr/bin/env python3
"""tmux for one OMAR session's tests, as if it still had a single server.

Each agent is on a server of its own, named from the session's server and the
agent's tmux session (`TmuxClient::on` in src/tmux/client.rs). A command runs
on the server of the session its `-t` names; `list-sessions`, `list-panes -a`
and `kill-server` run on all of them; anything else on the session's server.

  python3 agent_tmux.py SERVER capture-pane -p -t omar-agent-ea-0
"""
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys


def _hash(text, length):
    return hashlib.sha256(text.encode()).hexdigest()[:length]


def _directory(env):
    return Path((os.environ if env is None else env).get('TMUX_TMPDIR') or '/tmp') / f'tmux-{os.getuid()}'


def server_of(shared, target, env=None):
    """The server `target` is on: its own, or the shared one for a session
    the test itself made there."""
    session = target.lstrip('=').split(':')[0].replace('.', '_')
    own = f'omar.{_hash(shared, 8)}.{_hash(session, 12)}'
    return own if (_directory(env) / own).exists() else shared


def servers(shared, env=None):
    """The shared server and every agent's, including those that have ended."""
    agents = sorted(path.name for path in _directory(env).glob(f'omar.{_hash(shared, 8)}.*'))
    return [shared, *agents]


def tmux(shared, *args, env=None, check=False, program='tmux'):
    target = next((args[at + 1] for at, arg in enumerate(args) if re.fullmatch('-[a-z]*t', arg)), None)
    if target is not None:
        on = [server_of(shared, target, env)]
    elif args[0] in ('list-sessions', 'kill-server') or args[:2] == ('list-panes', '-a'):
        on = servers(shared, env)
    else:
        on = [shared]
    ran = [subprocess.run([program, '-L', server, *args], env=env, capture_output=True, text=True) for server in on]
    ran = [one for one in ran if one.returncode == 0] or ran[:1]
    ran[0].stdout = ''.join(one.stdout for one in ran)
    if check:
        ran[0].check_returncode()
    return ran[0]


if __name__ == '__main__':
    result = tmux(sys.argv[1], *sys.argv[2:])
    sys.stdout.write(result.stdout)
    sys.stderr.write(result.stderr)
    sys.exit(result.returncode)
