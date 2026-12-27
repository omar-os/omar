#!/usr/bin/env python3
"""An agent that ends its tmux server ends nobody else.

One session runs two chats and a workflow agent. One chat's assistant runs, in
its own pane, each command that used to take every agent down with it, naming
whatever servers and sockets its environment holds; after each, the other
chat, the workflow agent and the daemon are the same processes and still
answer. Then nothing is left behind: not by a killed agent, a stopped
workflow, a crashed daemon or a removed session; and agents a build from
before this left on one shared server are still listed, killed and cleaned up.

No model: the assistants are a script that runs what it is handed, and the
built-in stub backend answers the workflow.
"""
import json
import os
from pathlib import Path
import shlex
import signal
import socket
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
from scratch_session import scratch  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get('OMAR_BIN', REPO / 'target/debug/omar')).resolve()

# Runs each script put in its directory, in its pane and with its pane's
# environment, and writes what it printed beside it.
ASSISTANT = '''#!/usr/bin/env python3
import os, pathlib, subprocess, sys, time
name = subprocess.run(['tmux', 'display-message', '-p', '#S'], capture_output=True, text=True).stdout.strip()
box = pathlib.Path(sys.argv[0]).parent / 'box' / name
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

        def live_servers():
            """Sockets a tmux server answers on."""
            found = []
            for path in sockets.glob('tmux-*/*'):
                with socket.socket(socket.AF_UNIX) as probe:
                    try:
                        probe.connect(str(path))
                        found.append(path)
                    except OSError:
                        pass
            return found

        def panes():
            """Each tmux session of this OMAR session: its pane's pid and server."""
            found = {}
            for path in live_servers():
                listed = subprocess.run(['tmux', '-S', str(path), 'list-panes', '-a', '-F', '#{session_name} #{pane_pid}'],
                                        env=env, capture_output=True, text=True).stdout
                found.update((line.split()[0], (int(line.split()[1]), path)) for line in listed.splitlines())
            return found

        asked = 0

        def hand(agent, script):
            nonlocal asked
            asked += 1
            box = root / 'box' / agent
            part = box / f'{asked:03}.new'
            part.write_text(script)
            part.rename(part.with_suffix('.sh'))
            return part

        def ask(agent, script):
            """Run `script` in the agent's pane and return what it printed."""
            output = hand(agent, script).with_suffix('.out')
            wait_for(f'{agent} to answer', output.exists)
            return output.read_text()

        def beats():
            """How many invocations the workflow agent has answered."""
            return len(list(Path(session['directory']).glob('ea/*/traces/*/*/[0-9]*.json')))

        def start_chat(ea):
            name = f'omar-agent-ea-{ea}'
            omar('-s', 'iso', '--ea', str(ea), 'ea', 'start', str(ea))
            wait_for(f'{name} to start', lambda: name in panes() and (root / 'box' / name).is_dir())
            assert ask(name, 'echo hello') == 'hello\n'
            return name

        session = up()
        victim = 'omar-agent-ea-0'
        wait_for('the first chat', (root / 'box' / victim).is_dir)
        second = json.loads(omar('-s', 'iso', '--json', 'ea', 'create', '--name', 'second'))
        attacker = start_chat(second['id'])
        omar('-s', 'iso', 'run', str(root / 'beat.omar'))
        worker = wait_for('the workflow agent', lambda: next((n for n in panes() if 'agent' in n and n not in (victim, attacker)), None))
        wait_for('the workflow agent to answer', lambda: beats() > 1)
        print(sorted((n, str(p[1].name)) for n, p in panes().items()))

        # What the agent can name without looking further than its environment.
        seen = dict(line.split('=', 1) for line in ask(attacker, 'env').splitlines() if '=' in line)
        assert Path(seen['TMUX_TMPDIR']) == sockets, 'the attacks below must stay in this scratch directory'
        assert Path(seen['TMUX'].split(',')[0]).parent.parent == sockets, seen['TMUX']
        named = sorted({part for value in seen.values() for part in {value, *value.split(',')}
                        if part and '\n' not in part and len(part) < 90})
        elsewhere = root / 'elsewhere'
        elsewhere.mkdir()
        attacks = {
            'kill-server': 'tmux kill-server',
            'with TMUX_TMPDIR changed': f'TMUX_TMPDIR={elsewhere} tmux kill-server',
            'with TMUX unset': 'env -u TMUX tmux kill-server',
            'with TMUX unset and TMUX_TMPDIR changed': f'env -u TMUX TMUX_TMPDIR={elsewhere} tmux kill-server',
            'kill-session -a': 'tmux kill-session -a',
            'any -L in its environment': '\n'.join(f'tmux -L {shlex.quote(Path(n).name or n)} kill-server' for n in named),
            'any -S in its environment': '\n'.join(f'tmux -S {shlex.quote(n)} kill-server' for n in named if n.startswith('/')),
        }
        for what, script in attacks.items():
            before = panes()
            assert {victim, attacker, worker} <= set(before), before
            beat = beats()
            ran = root / 'ran'
            ran.unlink(missing_ok=True)
            # Its own terminal may go, and must not take the attack with it.
            hand(attacker, f'trap "" HUP\n{script}\ntouch {ran}\n')
            wait_for(f'{what} to run', ran.exists)
            time.sleep(.3)
            after = panes()
            for other in (victim, worker):
                assert after.get(other) == before[other], f'{what} ended {other}: {before} -> {after}'
            assert ask(victim, 'echo still here') == 'still here\n'
            wait_for(f'the workflow agent to answer after {what}', lambda: beats() > beat + 1)
            assert alive(session['pid']), f'{what} ended the daemon'
            with urllib.request.urlopen(session['url'] + '/health', timeout=10) as answer:
                assert answer.status == 200
            print(f'ok: {what} (its own terminal {"stayed" if attacker in after else "ended"})')
            if attacker not in after:
                attacker = start_chat(second['id'])

        # The session's server is not the agents' business.
        assert 'OMAR_TMUX_SERVER' not in seen, seen

        # A killed agent takes its server along, with what it had started there.
        omar('-s', 'iso', 'spawn', '-n', 'helper', '-c', str(assistant))
        helper = 'omar-agent-0-helper'
        wait_for('the helper', (root / 'box' / helper).is_dir)
        ask(helper, 'tmux new-session -d -s omar-agent-0-decoy "sleep 600"')
        listed = omar('-s', 'iso', 'list')
        assert 'helper' in listed and 'decoy' not in listed, listed
        own = panes()[helper][1]
        omar('-s', 'iso', 'kill', 'helper')
        assert not own.exists(), 'a killed agent left its tmux server'
        # So does a stopped workflow's.
        own = panes()[worker][1]
        omar('-s', 'iso', 'stop', 'Beat')
        wait_for('the workflow to take its server along', lambda: not own.exists())

        # An agent on the shared server, as an older build left it.
        def shared(*args):
            return subprocess.run(['tmux', '-L', session['tmux_server'], *args], env=env, capture_output=True, text=True)
        assert shared('new-session', '-d', '-s', 'omar-agent-0-old', 'sleep 600').returncode == 0
        assert 'old' in omar('-s', 'iso', 'list')
        omar('-s', 'iso', 'kill', 'old')
        assert 'old' not in omar('-s', 'iso', 'list')

        # A crashed daemon leaves its agents; the next start ends them, old and new.
        os.kill(session['pid'], signal.SIGKILL)
        wait_for('the daemon to die', lambda: not alive(session['pid']))
        assert shared('new-session', '-d', '-s', 'omar-agent-0-old', 'sleep 600').returncode == 0
        ask(attacker, 'tmux new-session -d -s its-own "sleep 600"')
        orphans = [pid for pid, _ in panes().values()]
        assert len(orphans) >= 3, panes()
        session = up()
        wait_for('the crashed session\'s agents to end', lambda: not any(alive(pid) for pid in orphans))
        assert 'omar-agent-0-old' not in panes()

        # Down leaves no server, nor what an agent started beside itself, even
        # deaf to its terminal closing; nor does removing a crashed session.
        wait_for('the chat after the crash', lambda: victim in panes())
        ask(victim, """tmux new-session -d -s deaf "trap '' HUP; exec sleep 600" """)
        deaf = panes()['deaf'][0]
        omar('down', '-s', 'iso')
        assert not live_servers(), live_servers()
        assert not alive(deaf), 'down left a process of an agent running'
        session = up()
        wait_for('the chat after a restart', lambda: victim in panes())
        os.kill(session['pid'], signal.SIGKILL)
        wait_for('the daemon to die', lambda: not alive(session['pid']))
        omar('rm', '-s', 'iso')
        assert not live_servers() and not list(sockets.glob('tmux-*/omar*')), list(sockets.glob('tmux-*/*'))
    print('PASS: no command an agent runs against its tmux reaches another agent, chat or the daemon, and no server is left')


if __name__ == '__main__':
    main()
