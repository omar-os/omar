#!/usr/bin/env python3
"""Real Codex runs workflow agents headless, a new thread per `per` window.

`coder : Codex per task` is invoked twice, beside `keeper : Codex`
invoked twice, under a real `omar up` + `omar run` with the real codex (a
pinned release in PR CI, the latest nightly, or whichever is first on PATH).
Nothing here starts codex itself: the launch line is the one production
builds (`build_agent_command`), the pane runs `omar backend-runner`, and the
runner drives Codex's app-server over its JSON-RPC protocol, with no TUI.
HOME and CODEX_HOME are new, holding only the model's provider, so no
directory is trusted and no prompt was ever answered: the instance
workspace is OMAR's fresh git worktree. The model is a local deterministic
Responses server, so no credentials are needed: it answers each invocation
with the reply its message asks for, and records every request codex sent it,
which is the whole conversation the model was shown.

A second scenario runs two coder invocations of one tag under `per tag`,
finished with OMAR's tools instead, and checks they shared one window, one
native conversation and one worker. In a third the coder asks something before
it answers, and is interrupted.

Checked:
- every model request came from the app-server OMAR's runner drives: its
  `originator` is the client name OMAR gives (`omar`), where the TUI sends
  its own; and no TUI app-server was started for any agent;
- a reply finishes its task in one model request, and one OMAR refuses goes
  back to the model;
- a question leaves the task open, and so does an interrupt; the reply of a
  later turn finishes it;
- the second coder request holds nothing of the first: its sentinel is in
  the first coder's requests and in none of the second's;
- the keeper's second request still holds its first, so the check can tell;
- two attempts, each recording the thread codex minted for it (a UUID, new,
  and verified as `reported`), and stopped, each with an app-server of its
  own; the config turns memories on, which the attempts' servers override
  (that they do is checked against the fake in invocation_scope.py).
"""
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from scratch_session import assert_none_left, scratch

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get('OMAR_BIN', REPO / 'target/debug/omar')).resolve()
OMARC = Path(os.environ.get('OMARC_BIN', REPO / 'lang/.lake/build/bin/omarc')).resolve()
UUID = re.compile(r'^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$')

PROGRAM = '''team Pipe[coder : Codex per task, keeper : Codex] {
    input start : string
    action mid : string
    action kmid : string
    output result : string
    output kept : string

    task coder(start) -> mid "Step one. The secret is SENTINEL-$(start)."
    task coder(mid) -> result "Step two. Got $(mid)."
    task keeper(start) -> kmid "Keeper one $(start)"
    task keeper(kmid) -> kept "Keeper two $(kmid)"
}

main Scoped {
    p = Pipe()
}
'''

# Two coder invocations in one tag: `per tag` gives them one window.
PER_TAG = '''team Pipe[coder : Codex per tag] {
    input start : string
    action mid : string
    output result : string

    task coder(start) -> mid "Step one. The secret is SENTINEL-$(start)."
    task coder(start) -> result "Step two. Got $(start)."
}

main Scoped {
    p = Pipe()
}
'''

# The coder asks before it answers.
ASKS = '''team Pipe[coder : Codex] {
    input start : string
    output result : string

    task coder(start) -> result "Ask me first."
}

main Scoped {
    p = Pipe()
}
'''

requests = []
originators = []


def turn(request, tools):
    """The answer to the latest task codex was handed: the reply it asks for,
    after one OMAR refuses for the first step. Or, with `tools`, one call per
    turn so they run in order: its port, then `omar_complete`, then a closing
    message."""
    items = request.get('input', [])
    text = json.dumps(items)
    last = items[-1] if items else {}
    done = last.get('call_id', '') if last.get('type') == 'function_call_output' else ''
    if done.startswith('call_complete'):
        return 'done'
    task = int(re.findall(r'task_id: (\d+)', text)[-1])
    if done.startswith('call_set'):
        return [('call_complete', 'omar_complete', {'task_id': task})]
    # The latest task is the one named last.
    step = max([m for m in ['Step two', 'Step one', 'Keeper two', 'Keeper one', 'Ask me first']
                if m in text], key=text.rindex)
    if step == 'Ask me first' and 'Go on.' not in text:
        if 'Any news?' in text:
            send(text='Go on.')
            send(interrupt=True)
            return '{"result": "too soon"}'
        send(text='Any news?')
        return 'Shall I go on?'
    port, value = {
        'Step one': ('mid', 'ok'),
        'Step two': ('result', 'leaked' if 'SENTINEL' in text else 'fresh'),
        'Keeper one': ('kmid', 'k'),
        'Keeper two': ('kept', 'remembered' if 'Keeper one' in text else 'forgot'),
        'Ask me first': ('result', 'went on'),
    }[step]
    if not tools and 'reply with only a JSON object' in text[text.rindex('task_id: '):]:
        if step == 'Step one' and 'refused your reply' not in text:
            return '{}'
        return json.dumps({port: value})
    return [('call_set', 'omar_set_port', {'task_id': task, 'port': port, 'value': value})]


def send(**request):
    """What OMAR sends the coder: a message, or an interrupt."""
    (config,) = [p for p in home.rglob('protocol-*.json') if not p.name.endswith('.inbox.json')]
    with socket.socket(socket.AF_UNIX) as inbox:
        inbox.connect(json.loads(config.read_text())['socket'])
        inbox.sendall(json.dumps(request).encode() + b'\n')
        inbox.recv(4096)


def tool_names(request):
    """OMAR's tools as codex offers them to the model: by MCP name, flat or
    under a namespace, whichever this codex sends."""
    names = {}
    for tool in request.get('tools', []):
        for inner in [tool, *tool.get('tools', [])]:
            name = inner.get('name', '')
            for bare in ['omar_set_port', 'omar_complete']:
                if name.endswith(bare):
                    names[bare] = (tool.get('name') if inner is not tool else None, name)
    return names


class Responses(BaseHTTPRequestHandler):
    tools = False

    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers.get('content-length', '0'))))
        requests.append(request)
        originators.append(self.headers.get('originator'))
        n = len(requests)
        try:
            answer = turn(request, self.tools)
        except (IndexError, ValueError):
            # Not a task: a title or other side request.
            answer = 'done'
        tools = tool_names(request)
        output = []
        for kind, name, args in [] if isinstance(answer, str) else answer:
            namespace, full = tools[name]
            item = {'id': f'fc_{n}', 'type': 'function_call', 'status': 'completed',
                    'call_id': f'{kind}_{n}', 'name': full, 'arguments': json.dumps(args)}
            if namespace:
                item['namespace'] = namespace
            output.append(item)
        if not output:
            output = [{'id': f'msg_{n}', 'type': 'message', 'role': 'assistant',
                       'status': 'completed',
                       'content': [{'type': 'output_text', 'text': answer, 'annotations': []}]}]
        response = {'id': f'resp_{n}', 'object': 'response', 'created_at': int(time.time()),
                    'status': 'completed', 'model': 'scope-test', 'output': output,
                    'usage': {'input_tokens': 1, 'output_tokens': 1, 'total_tokens': 2,
                              'input_tokens_details': {'cached_tokens': 0},
                              'output_tokens_details': {'reasoning_tokens': 0}}}
        events = [{'type': 'response.created',
                   'response': {**response, 'status': 'in_progress', 'output': []}}]
        for index, item in enumerate(output):
            events.append({'type': 'response.output_item.added', 'output_index': index,
                           'item': {**item, 'status': 'in_progress'}})
            events.append({'type': 'response.output_item.done', 'output_index': index,
                           'item': item})
        events.append({'type': 'response.completed', 'response': response})
        body = ''.join(f'data: {json.dumps(e)}\n\n' for e in events).encode()
        self.send_response(200)
        self.send_header('content-type', 'text/event-stream')
        self.send_header('content-length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def execute(program_text):
    global home
    requests.clear()
    originators.clear()
    server = ThreadingHTTPServer(('127.0.0.1', 0), Responses)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    # Short: codex binds no socket path of 96 bytes or more (scratch is in /tmp).
    with scratch('omar-cx-scope-', BIN, 'cx-scope-test') as root:
        home = root / 'home'
        codex_home = home / '.codex'
        codex_home.mkdir(parents=True)
        # Memories on, as an operator may have them: an attempt's server must
        # turn them off regardless. No project is trusted, and the update
        # check is codex's default.
        (codex_home / 'config.toml').write_text(f'''model="scope-test"
model_provider="scope_test"
[features]
memories=true
[model_providers.scope_test]
name="scope test"
base_url="http://127.0.0.1:{server.server_port}/v1"
wire_api="responses"
requires_openai_auth=false
supports_websockets=false
''')
        version = subprocess.run(['codex', '--version'], capture_output=True, text=True)
        print((version.stdout + version.stderr).strip())
        program = root / 'Scoped.omar'
        program.write_text(program_text)
        tmux = 'omar-cx-scope-' + root.name.rsplit('-', 1)[-1]
        inherited = {k: v for k, v in os.environ.items()
                     if not k.startswith(('OMAR_', 'CODEX_')) and k not in ('TMUX', 'TMUX_PANE')}
        environment = dict(inherited, HOME=str(home), CODEX_HOME=str(codex_home),
                           OMAR_TMUX_SERVER=tmux, TMUX_TMPDIR=str(root / 'tmux'), OMARC_BIN=str(OMARC))
        session = ['-s', 'cx-scope-test']
        try:
            up = subprocess.run([str(BIN), 'up', *session, '--no-ea'], env=environment,
                                capture_output=True, text=True, timeout=120)
            assert up.returncode == 0, up.stdout + up.stderr
            result = subprocess.run(
                [str(BIN), 'run', *session, str(program), '--input', 'p.start=alpha',
                 '--replace', '--fg'],
                env=environment, capture_output=True, text=True, timeout=400)
            attempts = [json.loads(line) for path in home.rglob('attempts.jsonl')
                        for line in path.read_text().splitlines()]
            # A TUI's app-server logs here; the runner's speaks on its stdio.
            servers = list(home.rglob('codex-runtime/*/server.log'))
        finally:
            server.shutdown()

    return result, attempts, servers


def headless(servers):
    """Every model request came from the runner's app-server; no TUI ran."""
    assert requests and set(originators) == {'omar'}, originators
    assert servers == [], servers


def per_task():
    result, attempts, servers = execute(PROGRAM)
    output = result.stdout + result.stderr
    assert result.returncode == 0, output
    headless(servers)
    # What the model was shown, per invocation.
    shown = [json.dumps(r.get('input', [])) for r in requests]
    # One for each task, and one more for the reply OMAR sent back.
    tasks = sum('task_id: ' in s for s in shown)
    assert tasks == 5, f'4 tasks took {tasks} model requests'
    first = [s for s in shown if 'Step one' in s]
    second = [s for s in shown if 'Step two' in s]
    assert first and second, shown
    assert all('SENTINEL-alpha' in s for s in first), first
    assert not any('SENTINEL' in s for s in second), second
    assert 'Output p.result = "fresh"' in output, output
    # The keeper's one conversation still held its first task.
    assert 'Output p.kept = "remembered"' in output, output

    finished = [a for a in attempts if a['outcome'] != 'started']
    assert [(a['outcome'], a['cleanup_status']) for a in finished] == \
        [('completed', 'stopped')] * 2, attempts
    ids = [a['native_session_id'] for a in finished]
    assert all(UUID.match(i or '') for i in ids) and ids[0] != ids[1], ids
    assert all(a['backend'] == 'Codex' and a['verification'] == 'reported'
               for a in attempts), attempts
    print(f'PASS: real codex ran p.coder headless under the protocol runner in two threads '
          f'({ids[0]}, {ids[1]}); the second model request held nothing of the first; '
          'keeper kept its own')


def asks():
    result, _, _ = execute(ASKS)
    output = result.stdout + result.stderr
    assert result.returncode == 0 and 'Output p.result = "went on"' in output, output
    assert 'refused your reply' not in json.dumps(requests), requests
    print('PASS: an agent asked first, was interrupted, and then finished its task')


def per_tag():
    Responses.tools = True
    result, attempts, servers = execute(PER_TAG)
    output = result.stdout + result.stderr
    assert result.returncode == 0, output
    headless(servers)
    # The second invocation was handed to the same worker, in the same
    # conversation, so it was shown the first's secret.
    assert 'Output p.result = "leaked"' in output, output
    shown = [json.dumps(r.get('input', [])) for r in requests]
    second = [s for s in shown if 'Step two' in s]
    assert second and all('SENTINEL-alpha' in s for s in second), shown
    windows = {}
    for a in attempts:
        windows[a['attempt_id']] = a
    assert len(windows) == 1, attempts
    (window,) = windows.values()
    assert (window['outcome'], window['cleanup_status']) == ('completed', 'stopped'), attempts
    assert len(window['invocations']) == 2, window
    assert {a['native_session_id'] for a in attempts if a['outcome'] != 'started'} == \
        {window['native_session_id']}, attempts
    assert window['native_session_id'], window
    print(f"PASS: real codex served two coder invocations of one tag in one window and one "
          f"thread ({window['native_session_id']}); the second was shown the first")


if __name__ == '__main__':
    per_task()
    asks()
    per_tag()
    assert_none_left('omar-cx-scope-')
    print('PASS: no session, daemon or worker of the run is still running')
