#!/usr/bin/env python3
"""An agent in a turn shows running however long its terminal is still.

Real `omar up`, runner, tmux and MCP server; a stand-in `claude` that speaks
its stream-json protocol and is silent when told to. Everything that shows an
agent's state is asked: list_agents, get_agent, get_agent_summary, Mission
Control's agents list and memory.md. Run with OMAR_BIN pointing at a build.
"""
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time
import urllib.request

BIN = str(Path(os.environ.get('OMAR_BIN', 'target/debug/omar')).resolve())
IDLE = 2  # seconds of a still terminal that read as idle
PEER = r'''#!/usr/bin/env python3
import json, sys, time
from pathlib import Path
if '--version' in sys.argv: print('2.1.353 (Claude Code)'); sys.exit()
if 'auth' in sys.argv: print('{"loggedIn": true}'); sys.exit()
root = Path(ROOT)
def out(**event): print(json.dumps(event), flush=True)
def say(text): out(type='assistant', message={'content': [{'type': 'text', 'text': text}]})
def until(name):
    while not (root / name).exists(): time.sleep(.05)
for line in sys.stdin:
    message = json.loads(line)
    if message.get('type') != 'user': continue
    prompt = message['message']['content']
    if 'APPROVAL' in prompt:
        out(type='control_request', request_id='r1', request={'subtype': 'can_use_tool', 'tool_name': 'Bash', 'input': {'command': 'make deploy'}})
        while json.loads(sys.stdin.readline()).get('type') != 'control_response': pass
    if 'SILENT' in prompt or 'APPROVAL' in prompt: until('finish')
    if 'DIE' in prompt: until('never')
    out(type='result', subtype='success', is_error=False, result='')
    if 'BACKGROUND' in prompt:  # its command ends: a turn of its own
        until('command-ended'); say('The command ended.'); until('finish')
        out(type='result', subtype='success', is_error=False, result='')
'''


def main():
    with tempfile.TemporaryDirectory(prefix='omar-status-', dir='/tmp') as directory:
        root = Path(directory)
        for name in ['bin', 'tmux']: (root / name).mkdir()
        (root / 'bin/claude').write_text(PEER.replace('ROOT', repr(directory)))
        (root / 'bin/claude').chmod(0o755)
        (root / 'config.toml').write_text(f'[agent]\ndefault_command = "claude"\n[health]\nidle_warning = {IDLE}\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(('OMAR_', 'TMUX', 'CLAUDE'))}
        env |= {'HOME': directory, 'TMUX_TMPDIR': f'{directory}/tmux', 'PATH': f'{directory}/bin:{env["PATH"]}'}

        def run(*args):
            return subprocess.run(args, env=env, cwd=root, check=True, capture_output=True, text=True, timeout=90).stdout

        run(BIN, '--config', f'{directory}/config.toml', 'up', '-s', 'status')
        try:
            session = next(s for s in json.loads(run(BIN, 'ls', '--json')) if s['name'] == 'status')
            home = Path(session['directory'])
            server = subprocess.Popen([BIN, 'mcp-server', '--context-file', str(home / 'mcp/ea-0/context.json')],
                env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

            def rpc(method, params):
                server.stdin.write(json.dumps(dict(jsonrpc='2.0', id=1, method=method, params=params)) + '\n')
                server.stdin.flush()
                return json.loads(server.stdout.readline())['result']

            def call(tool, **arguments):
                result = rpc('tools/call', dict(name=tool, arguments=arguments))
                assert not result.get('isError'), result
                return result.get('structuredContent') or json.loads(result['content'][0]['text'])

            def tmux(*args):
                return run('tmux', '-L', session['tmux_server'], *args).strip()

            def shown(name):
                """What each place says of the agent."""
                listed = lambda agents, key: next(a['health'] for a in agents if a[key] == name)
                call('update_agent_status', name=name, status='checked')  # rewrites memory.md
                line = next(l for l in (home / 'ea/0/memory.md').read_text().splitlines() if f'{name} (' in l)
                with urllib.request.urlopen(session['url'] + '/v1/agents', timeout=10) as response:
                    web = json.load(response)['agents']
                return dict(list_agents=listed(call('list_agents')['agents'], 'id'), get_agent=call('get_agent', name=name)['health'],
                    summary=call('get_agent_summary', name=name)['health'], mission_control=listed(web, 'name'),
                    memory=line.split('(')[1].split(')')[0])

            def expect(name, health, memory=None, within=0):
                want = dict.fromkeys(['list_agents', 'get_agent', 'summary', 'mission_control'], health) | {'memory': memory or health}
                deadline = time.monotonic() + within
                while (got := shown(name)) != want:
                    assert time.monotonic() < deadline, f'{name}: wanted {want}, got {got}'
                    time.sleep(.2)

            rpc('initialize', dict(protocolVersion='2024-11-05', capabilities={}, clientInfo=dict(name='test', version='1')))
            project = call('add_project', name='status')['project_id']
            spawn = lambda name, **how: call('spawn_agent', name=name, project_id=project, parent='ea', **how)
            spawn('silent', task='SILENT', backend='claude')
            spawn('asking', task='APPROVAL', backend='claude')
            spawn('dying', task='DIE', backend='claude')
            spawn('background', task='BACKGROUND', backend='claude')
            spawn('quiet-window', task='sleep', command='sleep 600')
            spawn('busy-window', task='print', command='while :; do date; sleep .3; done')
            call('send_input', name='silent', text='again')  # waits behind the turn
            time.sleep(IDLE * 2 + 1)

            expect('silent', 'running')
            print('ok: silent in a turn: running')
            expect('asking', 'blocked_on_prompt', memory='idle')
            # A hook of another tool call, or detaching from its terminal.
            tmux('set-option', '-u', '-t', 'omar-agent-0-asking', '@omar_waiting')
            time.sleep(1.5)
            expect('asking', 'blocked_on_prompt', memory='idle')
            print('ok: waiting for an approval: blocked')
            answer = urllib.request.Request(session['url'] + '/v1/agents/asking/approval', method='POST',
                data=b'{"id": "r1", "decision": "allow"}', headers={'Content-Type': 'application/json'})
            urllib.request.urlopen(answer, timeout=10).close()
            expect('asking', 'running', within=3)
            print('ok: approved, and silent since: running')
            expect('background', 'idle')
            print('ok: its turn over, a command still running: idle')
            expect('quiet-window', 'idle')
            expect('busy-window', 'running')
            print('ok: raw windows: by their output')

            expect('dying', 'running')
            pane = 'omar-agent-0-dying'
            tmux('set-option', '-w', '-t', f'={pane}:', 'remain-on-exit', 'on')  # its session outlives it
            os.kill(int(tmux('show-options', '-qv', '-t', pane, '@omar_turn')), signal.SIGKILL)
            expect('dying', 'idle', within=IDLE * 3)
            print('ok: runner killed in a turn: idle')

            (root / 'command-ended').touch()
            expect('background', 'running', within=3)
            time.sleep(IDLE + 1)
            expect('background', 'running')
            print('ok: a turn the backend starts by itself: running')
            (root / 'finish').touch()
            expect('silent', 'idle', within=IDLE * 3)
            expect('asking', 'idle', within=IDLE * 3)
            expect('background', 'idle', within=IDLE * 3)
            print('ok: turns over: idle')
            server.stdin.close()
            server.wait(timeout=10)
        finally:
            run(BIN, 'down', '-s', 'status')
            run(BIN, 'rm', '-s', 'status')
    print('PASS: an agent shows running for as long as its turn')


if __name__ == '__main__':
    main()
