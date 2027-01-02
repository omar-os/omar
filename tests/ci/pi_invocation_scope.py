#!/usr/bin/env python3
"""Real Pi runs workflow agents through OMAR's protocol runner, and an agent
with a `per` lifetime in a new conversation every time.

`coder : Pi per task` is invoked twice, beside `keeper : Pi`
invoked twice, under a real `omar up` + `omar run` with real pi (pinned, or
PI_BINARY) and OMAR's own extension. Nothing here starts pi itself: the
launch line is the one production builds (`build_agent_command`), the pane
runs `omar backend-runner`, and the runner starts pi in its RPC mode. HOME is
new and empty, and the workspace is OMAR's fresh, untrusted git worktree. The model is a local deterministic Responses
server, so no credentials are needed: it answers each invocation with the reply
its message asks for, or else by calling OMAR's tools, and records every request
pi sent it, which is the whole conversation the model was shown.

A second scenario runs two coder invocations of one tag under `per tag`, and
checks they shared one window, one native conversation and one worker.

Checked:
- every agent ran under the protocol runner: the keeper's launch config
  names `pi`, and every model request came from a pi started with
  `--mode rpc` (the provider fixture says so in a header), none from the TUI;
- the second coder request holds nothing of the first: its sentinel is in
  the first coder's requests and in none of the second's;
- the keeper's second request still holds its first, so the check can tell;
- two attempts, each recording the id it was given, as pi's extension
  reported it from pi's own session manager, and stopped.
"""
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from scratch_session import assert_none_left, scratch

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get('OMAR_BIN', REPO / 'target/debug/omar')).resolve()
OMARC = Path(os.environ.get('OMARC_BIN', REPO / 'lang/.lake/build/bin/omarc')).resolve()
PI_VERSION = '0.85.1'
UUID = re.compile(r'^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$')

PROGRAM = '''team Pipe[coder : Pi per task, keeper : Pi] {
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
PER_TAG = '''team Pipe[coder : Pi per tag] {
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

requests = []
modes = []  # each request's `x-omar-pi-mode`: `rpc` under the runner


def turn(request):
    """What answers the latest task pi was handed: the reply it asks for, or the
    next tool call, one per turn so they run in order: its port, then
    `omar_complete`, then a closing message."""
    text = json.dumps(request.get('input', []))
    last = request['input'][-1] if request['input'] else {}
    done = last.get('call_id', '') if last.get('type') == 'function_call_output' else ''
    if done.startswith('call_complete'):
        return []
    if 'Structured briefing' in text:
        task = int(re.findall(r'task_id: (\d+)', text)[-1])
        ports = next(t for t in request['tools'] if t['name'] == 'omar_complete')
        ports = json.dumps(ports['parameters']['properties']['effects'])
        # As strict generation does, every advertised name is filled in.
        effects = {'a.briefing': [{'title': 'News', 'score': 0.5}], 'briefing': None}
        if '"a.note"' in ports:
            effects = {'a.briefing': effects['a.briefing'], 'a.note': 'kept'}
        return [('call_complete', 'omar_complete',
                 {'task_id': task, 'keep': None, 'effects': effects})]
    task = int(re.findall(r'task_id: (\d+)', text)[-1])
    if done.startswith('call_set'):
        return [('call_complete', 'omar_complete', {'task_id': task})]
    # The latest task is the one named last.
    step = max([m for m in ['Step two', 'Step one', 'Keeper two', 'Keeper one'] if m in text],
               key=text.rindex)
    port, value = {
        'Step one': ('mid', 'ok'),
        'Step two': ('result', 'leaked' if 'SENTINEL' in text else 'fresh'),
        'Keeper one': ('kmid', 'k'),
        'Keeper two': ('kept', 'remembered' if 'Keeper one' in text else 'forgot'),
    }[step]
    if 'reply with only a JSON object' in text[text.rindex('task_id: '):]:
        return json.dumps({port: value})
    return [('call_set', 'omar_set_port', {'task_id': task, 'port': port, 'value': value})]


class Responses(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers.get('content-length', '0'))))
        requests.append(request)
        modes.append(self.headers.get('x-omar-pi-mode', ''))
        # Pi offers OMAR's tools under the names OMAR's prompts use
        # (`omar_set_port`), as its extension adds `omar_` to the bare MCP name.
        tools = {'omar_' + t['name'].removeprefix('omar_').removeprefix('omar_'): t['name']
                 for t in request.get('tools', []) if t.get('name', '').startswith('omar_')}
        answer = turn(request)
        said = answer if isinstance(answer, str) else 'done'
        calls = [] if isinstance(answer, str) else \
            [(kind, tools[name], args) for kind, name, args in answer]
        n = len(requests)
        if calls:
            output = [{'id': f'fc_{n}', 'type': 'function_call', 'status': 'completed',
                       'call_id': f'{kind}_{n}', 'name': name, 'arguments': json.dumps(args)}
                      for kind, name, args in calls]
        else:
            output = [{'id': f'msg_{n}', 'type': 'message', 'role': 'assistant',
                       'status': 'completed',
                       'content': [{'type': 'output_text', 'text': said, 'annotations': []}]}]
        response = {'id': f'resp_{n}', 'object': 'response', 'created_at': int(time.time()),
                    'status': 'completed', 'model': 'tree', 'output': output,
                    'usage': {'input_tokens': 1, 'output_tokens': 1, 'total_tokens': 2,
                              'input_tokens_details': {'cached_tokens': 0},
                              'output_tokens_details': {'reasoning_tokens': 0}}}
        events = [{'type': 'response.created',
                   'response': {**response, 'status': 'in_progress', 'output': []}}]
        for index, item in enumerate(output):
            events.append({'type': 'response.output_item.added', 'output_index': index,
                           'item': {**item, 'status': 'in_progress'}})
            if item['type'] == 'function_call':
                events.append({'type': 'response.function_call_arguments.done',
                               'output_index': index, 'item_id': item['id'],
                               'arguments': item['arguments']})
            else:
                events.append({'type': 'response.output_text.done', 'output_index': index,
                               'item_id': item['id'], 'content_index': 0, 'text': said})
            events.append({'type': 'response.output_item.done', 'output_index': index,
                           'item': item})
        events.append({'type': 'response.completed', 'response': response})
        body = (''.join(f'data: {json.dumps(e)}\n\n' for e in events) + 'data: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('content-type', 'text/event-stream')
        self.send_header('content-length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def pi_command(root):
    """The pi to run: PI_BINARY, or the pinned version installed under root."""
    if os.environ.get('PI_BINARY'):
        return [os.environ['PI_BINARY']]
    prefix = root / 'pi-runtime'
    subprocess.run(['npm', 'install', '--prefix', str(prefix), '--no-save', '--no-package-lock',
                    '--no-audit', '--no-fund', f'@earendil-works/pi-coding-agent@{PI_VERSION}'],
                   check=True, stdin=subprocess.DEVNULL, capture_output=True)
    cli = prefix / 'node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js'
    return [subprocess.check_output(['sh', '-c', 'command -v node'], text=True).strip(), str(cli)]


def execute(program_text, strict=True, schema=None, start='p.start'):
    requests.clear()
    modes.clear()
    server = ThreadingHTTPServer(('127.0.0.1', 0), Responses)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with scratch('omar-pi-scope-', BIN, 'pi-scope-test') as root:
        home = root / 'home'
        shims = home / 'shims'
        agent_dir = home / '.pi' / 'agent'
        shims.mkdir(parents=True)
        agent_dir.mkdir(parents=True)
        # Nothing of the operator's pi: no packages, models or credentials.
        (agent_dir / 'settings.json').write_text(json.dumps({
            'defaultProvider': 'omar-pi-e2e',
            'defaultModel': 'tree' if strict else 'tree-no-strict',
            'extensions': [str(REPO / 'src/backend/pi/test/fixtures/deterministic-provider.mjs')],
        }))
        shim = shims / 'pi'
        shim.write_text(f'#!/bin/sh\nexec {shlex.join(pi_command(root))} "$@"\n')
        shim.chmod(0o700)
        version = subprocess.run([str(shim), '--version'], capture_output=True, text=True)
        print(f'pi {(version.stdout + version.stderr).strip()}')
        # Panes start under `sh -lc`, so this is what each pi sees.
        (home / '.profile').write_text(
            f'export PATH="{shims}:$PATH"\n'
            f'export PI_CODING_AGENT_DIR="{agent_dir}"\n'
            'export PI_OFFLINE=1\n'
            f'export PI_E2E_BASE_URL="http://127.0.0.1:{server.server_port}/v1"\n')
        if schema is not None:
            (root / 'briefing.json').write_text(schema)
        program = root / 'Scoped.omar'
        program.write_text(program_text)
        tmux = 'omar-pi-scope-' + root.name.rsplit('-', 1)[-1]
        inherited = {k: v for k, v in os.environ.items()
                     if not k.startswith(('OMAR_', 'PI_')) and k not in ('TMUX', 'TMUX_PANE')}
        environment = dict(inherited, HOME=str(home), OMAR_TMUX_SERVER=tmux,
                           TMUX_TMPDIR=str(root / 'tmux'), OMARC_BIN=str(OMARC))
        session = ['-s', 'pi-scope-test']
        try:
            up = subprocess.run([str(BIN), 'up', *session, '--no-ea'], env=environment,
                                capture_output=True, text=True, timeout=120)
            assert up.returncode == 0, up.stdout + up.stderr
            result = subprocess.run(
                [str(BIN), 'run', *session, str(program), '--input', f'{start}=alpha',
                 '--replace', '--fg'],
                env=environment, capture_output=True, text=True, timeout=400)
            attempts = [json.loads(line) for path in home.rglob('attempts.jsonl')
                        for line in path.read_text().splitlines()]
            # The keeper's runner config; each attempt's goes with its attempt.
            launches = [json.loads(path.read_text()) for path in home.rglob('protocol-*.json')
                        if not path.name.endswith('.inbox.json')]
        finally:
            server.shutdown()

    return result, attempts, launches


def assert_protocol_runner(launches, expected):
    """Pi ran under OMAR's protocol runner, from production's launch line, in
    RPC mode; never in its terminal UI."""
    assert [l['backend'] for l in launches] == ['pi'] * expected, launches
    assert all('--mode' not in l['command'].split() for l in launches), launches
    assert modes and set(modes) == {'rpc'}, set(modes)


def per_task():
    result, attempts, launches = execute(PROGRAM)
    output = result.stdout + result.stderr
    assert result.returncode == 0, output
    assert_protocol_runner(launches, 1)
    assert all(next(t for t in r['tools'] if t.get('name') == 'omar_complete')['strict']
               for r in requests), 'Pi did not request strict completion arguments'
    # What the model was shown, per invocation.
    shown = [json.dumps(r.get('input', [])) for r in requests]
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
    assert all(a['backend'] == 'Pi' and a['verification'] == 'chosen' for a in attempts), attempts
    print(f'PASS: real pi ran p.coder under the protocol runner in two conversations ({ids[0]}, {ids[1]}); '
          'the second model request held nothing of the first; keeper kept its own')


def per_tag():
    result, attempts, launches = execute(PER_TAG, strict=False)
    output = result.stdout + result.stderr
    assert result.returncode == 0, output
    assert_protocol_runner(launches, 0)
    assert all('strict' not in next(t for t in r['tools'] if t.get('name') == 'omar_complete')
               for r in requests), 'unsupported provider did not fall back'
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
    print(f"PASS: real pi served two coder invocations of one tag in one window and one "
          f"conversation ({window['native_session_id']}); the second was shown the first")


def structured_completion(case):
    """`plain` is generated strictly; the others are not, and must still work."""
    schema = json.loads((REPO / 'tests/topology/src/schemas/briefing.json').read_text())
    if case != 'bounds':
        schema = {'type': 'array', 'items': {'type': 'object', 'required': ['title', 'score'],
                  'additionalProperties': False, 'properties': {
                      'title': {'type': 'string'}, 'score': {'type': 'number'}}}}
    if case == '$ref':
        schema = {**schema, '$defs': {'Item': schema['items']}, 'items': {'$ref': '#/$defs/Item'}}
    option = case == 'option'
    program = f"""type Briefing from "briefing.json"
team Radar[writer : Pi] {{
    input start : string
    output briefing : Briefing
    {'output note : option<string>' if option else ''}
    task writer(start) -> briefing{', note' if option else ''} "Structured briefing"
}}
main StructuredBriefing {{ a = Radar() }}
"""
    result, _, _ = execute(program, schema=json.dumps(schema), start='a.start')
    output = result.stdout + result.stderr
    assert result.returncode == 0, output
    assert 'Output a.briefing = [{"score":0.5,"title":"News"}]' in output, output
    assert not option or 'Output a.note = "kept"' in output, output
    assert requests
    for request in requests:
        complete = next(t for t in request['tools'] if t.get('name') == 'omar_complete')
        assert bool(complete.get('strict')) is (case == 'plain'), complete
        if case == 'plain':
            assert 'minimum' not in json.dumps(complete['parameters']), complete
        if case == 'bounds':
            port = complete['parameters']['properties']['effects']['properties']['a.briefing']
            assert port['maxItems'] == 5 and port['items']['properties']['score']['maximum'] == 1, port
        if case == '$ref':
            port = complete['parameters']['properties']['effects']['properties']['a.briefing']
            assert port['items'] == {'$ref': '#/properties/effects/properties/a.briefing/$defs/Item'}, port
    print(f'PASS: typed completion, {case}: {"strict" if case == "plain" else "ordinary tool calling"}')


if __name__ == '__main__':
    per_task()
    per_tag()
    for case in ['plain', 'bounds', 'option', '$ref']:
        structured_completion(case)
    assert_none_left('omar-pi-scope-')
    print('PASS: no session, daemon or worker of the run is still running')
