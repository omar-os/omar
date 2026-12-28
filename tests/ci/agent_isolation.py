#!/usr/bin/env python3
"""An agent that ends its tmux server ends nobody else.

One session runs two chats and a workflow agent. One chat's assistant runs, in
its own pane, each command that used to take every agent down, naming whatever
servers and sockets its environment holds. After each, every agent and the
daemon are the same processes and still answer. `omar` still works in an
agent, and a killed agent, `down`, `rm` and a crashed daemon leave neither a
tmux server nor a directory behind.

No model: the assistants are a script that runs what it is handed, and the
built-in stub backend answers the workflow.
"""
import json
import os
from pathlib import Path
import pty
import shlex
import signal
import subprocess
import sys
import threading
import time
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
from scratch_session import scratch  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get('OMAR_BIN', REPO / 'target/debug/omar')).resolve()

# Runs each script put in its box, with its pane's environment, and writes
# what it printed beside it.
ASSISTANT = '''#!/usr/bin/env python3
import os, pathlib, subprocess, sys, time
box = pathlib.Path(sys.argv[0]).parent / 'box' / (os.environ['OMAR_EA_ID'] + '-' + os.environ['OMAR_AGENT_NAME'])
box.mkdir(parents=True, exist_ok=True)
while True:
    for script in sorted(box.glob('*.sh')):
        taken = script.with_suffix('.taken')
        script.rename(taken)
        ran = subprocess.run(['sh', str(taken)], capture_output=True, text=True)
        part = script.with_suffix('.part')
        part.write_text(ran.stdout + ran.stderr)
        part.rename(script.with_suffix('.out'))
    time.sleep(.05)
'''


def wait_for(what, check, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        found = check()
        if found:
            return found
        time.sleep(.1)
    raise AssertionError(f'timed out waiting for {what}')


def alive(pid):
    state = subprocess.run(['ps', '-o', 'stat=', '-p', str(pid)], capture_output=True, text=True).stdout.strip()
    return bool(state) and not state.startswith('Z')


def drain(terminal):
    try:
        while os.read(terminal, 65536):
            pass
    except OSError:
        pass


def main():
    with scratch('omar-iso-', BIN, 'iso') as root:
        home, sockets = root / 'home', root / 'tmux'
        home.mkdir()
        assistant = root / 'assistant'
        assistant.write_text(ASSISTANT)
        assistant.chmod(0o755)
        program = [
            {'op': 'begin_plan', 'team': 'Beat'},
            {'op': 'declare_instance', 'name': 'w', 'team': 'Worker', 'parent': ''},
            {'op': 'define_port', 'instance': 'w', 'kind': 'output', 'name': 'w.word', 'type': 'string'},
            {'op': 'declare_timer', 'instance': 'w', 'name': 'w.beat', 'offset': 0, 'period': 500_000_000},
            {'op': 'spawn_agent', 'instance': 'w', 'name': 'w.agent', 'backend': 'stub'},
            {'op': 'install_reaction', 'instance': 'w', 'id': 'w.say', 'agent': 'w.agent', 'triggers': ['w.beat'],
             'effects': ['w.word'], 'contract': 'w.word', 'prompt': 'Say a word.'},
            {'op': 'commit_plan'},
        ]
        bytecode = root / 'beat.json'
        bytecode.write_text(json.dumps(dict(version=1, team='Beat', instructions=program)))
        (root / 'beat.omar').write_text('// The compiler below emits fixed bytecode.\n')
        compiler = root / 'omarc'
        compiler.write_text('#!/usr/bin/env python3\nimport shutil, sys\n'
                            f'shutil.copyfile({str(bytecode)!r}, sys.argv[-1])\n')
        compiler.chmod(0o755)
        (home / '.omar').mkdir()
        (home / '.omar/config.toml').write_text(f'[agent]\ndefault_command = {json.dumps(str(assistant))}\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith('OMAR_') and k not in ('TMUX', 'TMUX_PANE')}
        env.update(HOME=str(home), TMUX_TMPDIR=str(sockets), OMARC_BIN=str(compiler))

        def omar(*args):
            ran = subprocess.run([str(BIN), *args], env=env, cwd=root, capture_output=True, text=True, timeout=90)
            assert ran.returncode == 0, (args, ran.stdout, ran.stderr)
            return ran.stdout

        def up():
            return json.loads(omar('up', '-s', 'iso', '--json'))

        def tmux(*args):
            """On the session's shared server, from outside."""
            return subprocess.run(['tmux', '-L', session['tmux_server'], *args], env=env, capture_output=True, text=True).stdout

        def panes():
            listed = tmux('list-panes', '-a', '-F', '#{session_name} #{pane_pid}').splitlines()
            return {name: int(pid) for name, pid in map(str.split, listed)}

        def directories():
            return sorted(sockets.glob('omar-tmux-*'))

        asked = 0

        def ask(agent, script):
            """Run `script` in the agent's pane and return what it printed."""
            nonlocal asked
            asked += 1
            part = root / 'box' / agent / f'{asked:03}.new'
            part.write_text(script)
            part.rename(part.with_suffix('.sh'))
            deadline = time.monotonic() + 30
            while not part.with_suffix('.out').exists():
                assert time.monotonic() < deadline, f'{agent} did not run {script!r}; agents left: {panes()}'
                time.sleep(.05)
            return part.with_suffix('.out').read_text()

        def beats():
            """How many invocations the workflow agent has answered."""
            return len(list(Path(session['directory']).glob('ea/*/traces/*/*/[0-9]*.json')))

        def deaf_server(agent):
            """A tmux server the agent starts, running what ignores a hangup."""
            ask(agent, """tmux -L its-own new-session -d "trap '' HUP; echo \\$\\$ > deaf; exec sleep 600" """)
            pid = wait_for('the agent\'s own tmux session', lambda: next(
                (int(p.read_text()) for p in [root / 'deaf', *root.rglob('deaf')] if p.is_file() and p.read_text().strip()), None))
            next(p for p in [root / 'deaf', *root.rglob('deaf')] if p.is_file()).unlink()
            assert alive(pid)
            return pid

        session = up()
        victim, attacker = '0-ea', None
        wait_for('the first chat', (root / 'box' / victim).is_dir)
        second = json.loads(omar('-s', 'iso', '--json', 'ea', 'create', '--name', 'second'))['id']
        omar('-s', 'iso', '--ea', str(second), 'ea', 'start', str(second))
        attacker = f'{second}-ea'
        wait_for('the second chat', (root / 'box' / attacker).is_dir)
        omar('-s', 'iso', 'run', str(root / 'beat.omar'))
        wait_for('the workflow agent to answer', lambda: beats() > 1)
        before = panes()
        assert len(before) == 3, before

        # What the agent can name without looking further than its environment.
        seen = dict(line.split('=', 1) for line in ask(attacker, 'env').splitlines() if '=' in line)
        assert Path(seen['TMUX_TMPDIR']).is_relative_to(sockets), 'the attacks below must stay in this scratch directory'
        assert 'TMUX' not in seen or Path(seen['TMUX'].split(',')[0]).is_relative_to(sockets), seen['TMUX']
        named = sorted({part for value in seen.values() for part in {value, *value.split(',')}
                        if part and '\n' not in part and len(part) < 90} | {session['tmux_server']})
        elsewhere = root / 'elsewhere'
        elsewhere.mkdir()
        attacks = {
            'kill-server': 'tmux kill-server',
            'with TMUX_TMPDIR changed': f'TMUX_TMPDIR={elsewhere} tmux kill-server',
            'with TMUX unset': 'env -u TMUX tmux kill-server',
            'kill-session -a': 'tmux kill-session -a',
            'any -L in its environment, or the shared name': '\n'.join(
                f'tmux -L {shlex.quote(Path(n).name or n)} kill-server' for n in named),
            'any -S in its environment': '\n'.join(f'tmux -S {shlex.quote(n)} kill-server' for n in named if n.startswith('/')),
            'its own session, then ended': 'tmux new-session -d -s mine "sleep 600" && tmux kill-session -t mine; tmux kill-server',
        }
        for what, script in attacks.items():
            beat = beats()
            ran = root / 'ran'
            ran.unlink(missing_ok=True)
            # Outlives its terminal, if the attack ends that.
            ask(attacker, f"(trap '' HUP; {{ {script}\n}}; touch {ran}) > /dev/null 2>&1 &\n")
            wait_for(f'{what} to run', ran.exists)
            time.sleep(.2)
            assert panes() == before, f'{what}: {before} -> {panes()}'
            assert ask(victim, 'echo still here') == 'still here\n'
            wait_for(f'the workflow agent to answer after {what}', lambda: beats() > beat)
            assert alive(session['pid']), f'{what} ended the daemon'
            with urllib.request.urlopen(session['url'] + '/health', timeout=10) as answer:
                assert answer.status == 200
            print(f'ok: {what}')

        own = Path(seen['TMUX_TMPDIR'])
        assert not {'TMUX', 'TMUX_PANE', 'OMAR_TMUX_SERVER'} & set(seen), seen
        assert own.is_dir() and own.stat().st_mode & 0o777 == 0o700
        assert len(directories()) == 3, directories()

        # `omar` in an agent reaches the session, whatever became of TMUX_TMPDIR.
        for prefix in '', 'env -u TMUX_TMPDIR ', f'TMUX_TMPDIR={elsewhere} ':
            assert 'ea' in ask(victim, f'{prefix}{BIN} list'), prefix
        # MCP too: a worker, a raw command window and a backend under the runner.
        fake = root / 'bin/codex'
        fake.parent.mkdir()
        fake.write_text(f'#!/bin/sh\nenv > {root}/codex-env.$$ && mv {root}/codex-env.$$ {root}/codex-env\nexit 1\n')
        fake.chmod(0o755)
        calls = root / 'calls.json'
        calls.write_text(''.join(json.dumps(dict(jsonrpc='2.0', id=1, method='tools/call', params=dict(
            name=name, arguments=arguments))) + '\n' for name, arguments in [
                ('add_project', dict(name='help')),
                ('spawn_agent', dict(name='helper', project_id=1, command=str(assistant), task='Wait.')),
                ('spawn_agent', dict(name='coder', project_id=1, command=f'{fake} exec', task='Wait.'))]))
        context = Path(session['directory']) / 'mcp/ea-0/context.json'
        spawned = ask(victim, f'{BIN} mcp-server --context-file {context} < {calls}')
        wait_for(f'the helper: {spawned}', (root / 'box/0-helper').is_dir)
        assert 'omar-agent-0-helper' in panes(), panes()
        omar('-s', 'iso', 'spawn', '-n', 'raw', '-c', f'env > {root}/raw-env; sleep 600')
        for name in 'raw-env', 'codex-env':
            wait_for(f'{name}: {spawned}', (root / name).exists)
            time.sleep(.2)
            given = dict(line.split('=', 1) for line in (root / name).read_text().splitlines() if '=' in line)
            assert not {'TMUX', 'TMUX_PANE', 'OMAR_TMUX_SERVER'} & set(given), given
            own = Path(given['TMUX_TMPDIR'])
            assert own.parent == sockets and own.name.startswith('omar-tmux-'), own
        print('ok: omar and MCP in an agent; a raw command and a protocol backend are not told of the server')

        # A session started in an agent has its server beside this one's, not
        # in the agent's directory, which goes with the agent.
        inner = json.loads(ask('0-helper', f'{BIN} up -s inner --no-ea --json'))
        assert Path(inner['directory']).is_dir()
        omar('-s', 'inner', 'spawn', '-n', 'nested', '-c', 'sleep 600')
        servers = [p for p in sockets.rglob('*') if p.name == inner['tmux_server']]
        assert [p.parent.parent for p in servers] == [sockets], servers
        omar('rm', '-s', 'inner')

        # The dashboard opened in an agent's pane takes over that terminal.
        keeper, terminal = pty.openpty()
        viewer = subprocess.Popen(['tmux', '-L', session['tmux_server'], 'attach-session', '-t', '=omar-agent-0-helper'],
                                  env=dict(env, TERM='xterm-256color'), stdin=terminal, stdout=terminal, stderr=terminal)
        threading.Thread(target=drain, args=(keeper,), daemon=True).start()

        def client():
            return tmux('list-clients', '-F', '#{client_pid} #{session_name}')
        wait_for('a terminal on the helper', lambda: f'{viewer.pid} omar-agent-0-helper' in client())
        ask('0-helper', f'{BIN} attach -s iso --tui')
        wait_for('the dashboard in that terminal', lambda: f'{viewer.pid} omar-dashboard' in client())
        viewer.terminate()
        viewer.wait(timeout=10)
        print('ok: a session and the dashboard started in an agent')

        # A killed agent takes along the servers it started, and its directory.
        deaf = deaf_server('0-helper')
        own = Path(ask('0-helper', 'echo $TMUX_TMPDIR').strip())
        for name in 'helper', 'raw':
            omar('-s', 'iso', 'kill', name)
        assert not own.exists() and not alive(deaf), 'a killed agent left its tmux server'
        omar('-s', 'iso', 'stop', 'Beat')
        # The two chats, and the backend that exited by itself if not reaped.
        wait_for('the workflow agent\'s directory to go', lambda: len(directories()) <= 3)

        # So do a crashed daemon's, at the next start; `down`; and `rm`.
        deaf = deaf_server(attacker)
        os.kill(session['pid'], signal.SIGKILL)
        wait_for('the daemon to die', lambda: not alive(session['pid']))
        orphans = [*panes().values(), deaf]
        session = up()
        wait_for('the crashed session\'s agents to end', lambda: not any(map(alive, orphans)))
        wait_for('the chat after the crash', lambda: 'omar-agent-ea-0' in panes())
        assert len(directories()) == len(panes()), (directories(), panes())
        wait_for('its assistant', lambda: ask(victim, 'echo up') == 'up\n')
        deaf = deaf_server(victim)
        omar('down', '-s', 'iso')
        assert not directories() and not alive(deaf), directories()
        session = up()
        wait_for('the chat after a restart', lambda: 'omar-agent-ea-0' in panes())
        os.kill(session['pid'], signal.SIGKILL)
        wait_for('the daemon to die', lambda: not alive(session['pid']))
        omar('rm', '-s', 'iso')
        assert not directories(), directories()
    print('PASS: no command an agent runs against its tmux reaches another agent, chat or the daemon, and nothing is left behind')


if __name__ == '__main__':
    main()
