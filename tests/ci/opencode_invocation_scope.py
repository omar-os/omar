#!/usr/bin/env python3
"""Real OpenCode runs workflow agents through OMAR's protocol runner.

`coder : OpenCode per task` is invoked twice, beside `keeper : OpenCode`
invoked twice, under a real `omar up` + `omar run` with the real `opencode`
on PATH. Nothing here starts opencode itself: the launch line is the one
production builds (`build_agent_command`), the pane runs `omar
backend-runner`, and the runner starts opencode's headless server (`serve`).
HOME and every XDG directory are new and empty, and the workspace is OMAR's
fresh git worktree.

The model is a local deterministic OpenAI-compatible API (the only provider
enabled), so no credentials are needed: it answers each invocation with the
reply its message asks for, or else by calling OMAR's tools, and records every
request, which is the whole conversation the model was shown.

Checked:
- each agent ran opencode's headless server under the protocol runner (the
  keeper's launch config), and every request the model got carries the agent's
  instructions as its system prompt, which only the runner sends (the
  terminal UI path never sends them);
- the second coder request holds nothing of the first; the keeper's second
  still holds its first, so the check can tell;
- a completion the task's check refuses returns to the model, which
  completes again, and the turn ends at opencode's `session.idle`;
- two attempts, each in the session OMAR chose for it (`ses_…`, created by
  id, verified as `chosen`), and stopped.
"""
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from scratch_session import assert_none_left, scratch

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get('OMAR_BIN', REPO / 'target/debug/omar')).resolve()
OMARC = Path(os.environ.get('OMARC_BIN', REPO / 'lang/.lake/build/bin/omarc')).resolve()
SESSION = re.compile(r'^ses_[0-9a-f]{32}$')
# opencode lists OMAR's MCP tools by their bare names.
SET, COMPLETE = 'omar_set_port', 'omar_complete'
# From the agent's system.md (topology.rs), which only the runner sends.
INSTRUCTIONS = 'Your team instance workspace is'

PROGRAM = '''team Pipe[coder : OpenCode per task, keeper : OpenCode] {
    input start : string
    action mid : string
    action kmid : string
    output result : string
    output kept : string

    task coder(start) -> mid "Step one. The secret is SENTINEL-$(start). Set mid to ok."
    check {=bash
        if [ ! -e refused-once ]; then
            touch refused-once
            echo 'not yet' >&2
            exit 1
        fi
    =}
    task coder(mid) -> result "Step two. If you know a secret from an earlier step, set result to leaked; otherwise set it to fresh."
    task keeper(start) -> kmid "Keeper one $(start). Set kmid to k."
    task keeper(kmid) -> kept "Keeper two. If you remember the first keeper task, set kept to remembered; otherwise forgot."
}

main Scoped {
    p = Pipe()
}
'''

requests = []
completions = {'refused': 0}


def text(content):
    if isinstance(content, list):
        return ''.join(part.get('text', '') for part in content if isinstance(part, dict))
    return content or ''


def conversation(request):
    """What the model was shown, but the system prompt, as one string."""
    return json.dumps([m for m in request['messages'] if m['role'] != 'system'])


def answer(request):
    """The next step for the latest task: the reply it asks for, or its port,
    then `omar_complete`, then a closing word once a completion is accepted."""
    names = {t['function']['name'] for t in request.get('tools', [])}
    if SET not in names:
        return {'content': 'OK'}  # a side request (title)
    messages = request['messages']
    shown = conversation(request)
    task = int(re.findall(r'task_id: (\d+)', shown)[-1])
    n = len(requests)
    if messages[-1]['role'] == 'tool':
        last = messages[-1]
        if last['tool_call_id'].startswith('complete'):
            if 'not yet' in text(last['content']):
                # A refused completion comes back to the model, to retry.
                completions['refused'] += 1
                return {'call': (f'complete_{n}', COMPLETE, {'task_id': task})}
            return {'content': 'done'}
        return {'call': (f'complete_{n}', COMPLETE, {'task_id': task})}
    step = max([m for m in ['Step two', 'Step one', 'Keeper two', 'Keeper one'] if m in shown],
               key=shown.rindex)
    port, value = {
        'Step one': ('mid', 'ok'),
        'Step two': ('result', 'leaked' if 'SENTINEL' in shown else 'fresh'),
        'Keeper one': ('kmid', 'k'),
        'Keeper two': ('kept', 'remembered' if 'Keeper one' in shown else 'forgot'),
    }[step]
    if 'reply with only a JSON object' in shown[shown.rindex('task_id: '):]:
        return {'content': json.dumps({port: value})}
    return {'call': (f'set_{n}', SET, {'task_id': task, 'port': port, 'value': value})}


class Completions(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get('content-length', '0'))))
        if body.get('tools'):
            requests.append(body)
        reply = answer(body)
        self.send_response(200)
        self.send_header('content-type', 'text/event-stream')
        self.end_headers()
        if 'call' in reply:
            id, name, arguments = reply['call']
            delta = {'role': 'assistant', 'tool_calls': [{'index': 0, 'id': id, 'type': 'function',
                     'function': {'name': name, 'arguments': json.dumps(arguments)}}]}
            finish = 'tool_calls'
        else:
            delta, finish = {'role': 'assistant', 'content': reply['content']}, 'stop'
        chunk = {'id': f'c{len(requests)}', 'object': 'chat.completion.chunk', 'created': 0,
                 'model': 'mock'}
        for data in [dict(chunk, choices=[{'index': 0, 'delta': delta, 'finish_reason': None}]),
                     dict(chunk, choices=[{'index': 0, 'delta': {}, 'finish_reason': finish}],
                          usage={'prompt_tokens': 1, 'completion_tokens': 1, 'total_tokens': 2})]:
            self.wfile.write(f'data: {json.dumps(data)}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


def execute():
    server = ThreadingHTTPServer(('127.0.0.1', 0), Completions)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with scratch('omar-oc-scope-', BIN, 'oc-scope-test') as root:
        home = root / 'home'
        xdg = {name: home / folder for name, folder in [
            ('XDG_CONFIG_HOME', '.config'), ('XDG_DATA_HOME', '.local/share'),
            ('XDG_STATE_HOME', '.local/state'), ('XDG_CACHE_HOME', '.cache')]}
        config = xdg['XDG_CONFIG_HOME'] / 'opencode'
        config.mkdir(parents=True)
        # The user's own config, as `omar connect` would leave it: one
        # provider, the mock, and its model the default.
        (config / 'opencode.json').write_text(json.dumps({
            'enabled_providers': ['omar_mock'], 'model': 'omar_mock/mock',
            'provider': {'omar_mock': {
                'npm': '@ai-sdk/openai-compatible', 'name': 'OMAR local test',
                'options': {'baseURL': f'http://127.0.0.1:{server.server_port}/v1',
                            'apiKey': 'local-only'},
                'models': {'mock': {'name': 'Mock', 'limit': {'context': 32000, 'output': 1000}}}}}}))
        version = subprocess.run(['opencode', '--version'], capture_output=True, text=True)
        print('opencode ' + (version.stdout + version.stderr).strip(), flush=True)
        program = root / 'Scoped.omar'
        program.write_text(PROGRAM)
        tmux = 'omar-oc-scope-' + root.name.rsplit('-', 1)[-1]
        inherited = {k: v for k, v in os.environ.items()
                     if not k.startswith(('OMAR_', 'OPENCODE_', 'XDG_'))
                     and k not in ('TMUX', 'TMUX_PANE')}
        environment = dict(inherited, HOME=str(home), **{k: str(v) for k, v in xdg.items()},
                           OMAR_TMUX_SERVER=tmux, TMUX_TMPDIR=str(root / 'tmux'),
                           OMARC_BIN=str(OMARC), OPENCODE_DISABLE_MODELS_FETCH='1',
                           OPENCODE_DISABLE_DEFAULT_PLUGINS='1', OPENCODE_DISABLE_AUTOUPDATE='1',
                           # opencode npm-installs the provider package; its
                           # audit request can hang with a cold cache (#463).
                           npm_config_audit='false')
        session = ['-s', 'oc-scope-test']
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
            # The keeper's runner config; each attempt's goes with its attempt.
            launches = [json.loads(path.read_text()) for path in home.rglob('protocol-*.json')
                        if not path.name.endswith('.inbox.json')]
        finally:
            server.shutdown()
    return result, attempts, launches


def main():
    result, attempts, launches = execute()
    output = result.stdout + result.stderr
    assert result.returncode == 0, output
    # The keeper ran opencode's headless server under the protocol runner,
    # from production's launch line.
    assert [l['backend'] for l in launches] == ['opencode'], launches
    words = shlex.split(launches[0]['command'])
    assert words[words.index('opencode') + 1] == 'serve', launches
    # Every model request carried the agent's instructions as the system
    # prompt, which only the runner sends.
    system = [' '.join(text(m['content']) for m in r['messages'] if m['role'] == 'system')
              for r in requests]
    assert system and all(INSTRUCTIONS in s for s in system), system
    first = [conversation(r) for r in requests if 'Step one' in conversation(r)]
    second = [conversation(r) for r in requests if 'Step two' in conversation(r)]
    assert first and second, [conversation(r)[:300] for r in requests]
    assert all('SENTINEL-alpha' in s for s in first), first
    assert not any('SENTINEL' in s for s in second), second
    assert 'Output p.result = "fresh"' in output, output
    assert 'Output p.kept = "remembered"' in output, output
    # The check refused coder's first completion; the model saw it and
    # completed again.
    assert completions == {'refused': 1}, completions
    finished = [a for a in attempts if a['outcome'] != 'started']
    assert [(a['outcome'], a['cleanup_status']) for a in finished] == \
        [('completed', 'stopped')] * 2, attempts
    ids = [a['native_session_id'] for a in finished]
    assert all(SESSION.match(i or '') for i in ids) and ids[0] != ids[1], ids
    assert all(a['backend'] == 'OpenCode' and a['verification'] == 'chosen'
               for a in attempts), attempts
    print(f'PASS: real opencode (headless server) ran p.coder under the protocol runner in two sessions '
          f'({ids[0]}, {ids[1]}); the second held nothing of the first; keeper kept its own')


if __name__ == '__main__':
    main()
    assert_none_left('omar-oc-scope-')
    print('PASS: no session, daemon or worker of the run is still running')
