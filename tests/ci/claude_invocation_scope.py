#!/usr/bin/env python3
"""Real Claude Code runs workflow agents through OMAR's protocol runner.

`coder : Claude per task` is invoked twice, beside `keeper : Claude` invoked
twice, under a real `omar up` + `omar run` with the real `claude` on PATH.
Nothing here starts Claude itself: the launch line is the one production
builds (`build_agent_command`), the pane runs `omar backend-runner`, and the
runner puts Claude in print mode's stream-json protocol. HOME and
CLAUDE_CONFIG_DIR are new and empty, so the instance workspace (a fresh git
worktree) is untrusted and no dialog was ever accepted: a TUI launch would
stop at the trust dialog.

The model is a local deterministic Messages API, so no credentials are
needed: it answers each invocation with the reply its message asks for, or
else by calling OMAR's tools, and records every request, which is the whole
conversation the model was shown. With
`--live`, the real model answers instead, signed in with a copy of the
operator's Claude credentials only (OMAR_LIVE_CLAUDE_CREDENTIALS, default
~/.claude/.credentials.json); the outputs are then checked for shape only.

Checked:
- the OMAR agent itself (`omar up` without --no-ea) runs under the same
  protocol runner: its launch config names `claude`, and a chat message
  reaches it and comes back as events in its log (what Mission Control's
  chat shows);
- each agent ran under the protocol runner (the keeper's launch config
  names `claude`; every model request says print mode, `sdk-cli`, in its
  User-Agent), never in Claude Code's terminal UI;
- the second coder request holds nothing of the first; the keeper's second
  still holds its first, so the check can tell;
- a completion the task's check refuses returns to the model, and an
  accepted one ends the turn (OMAR's PostToolUse hook, in print mode);
- a reply finishes its task, and OMAR's Stop hook asks for nothing more;
- two attempts, each in the conversation OMAR chose for it (a UUID,
  verified as `chosen`), and stopped.
"""
import json
import os
import time
import urllib.request
from pathlib import Path
import re
import shutil
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from scratch_session import assert_none_left, scratch

REPO = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get('OMAR_BIN', REPO / 'target/debug/omar')).resolve()
OMARC = Path(os.environ.get('OMARC_BIN', REPO / 'lang/.lake/build/bin/omarc')).resolve()
UUID = re.compile(r'^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$')
LIVE = '--live' in sys.argv
SET, COMPLETE = 'mcp__omar__omar_set_port', 'mcp__omar__omar_complete'

PROGRAM = '''team Pipe[coder : Claude per task, keeper : Claude] {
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
agents = []  # each request's User-Agent: print mode says `sdk-cli`, the TUI `cli`
completions = {'refused': 0, 'asked_after_accepted': 0}


def shown(request):
    """Everything the model was shown, as one string."""
    return json.dumps(request.get('messages', []))


def answer(request):
    """The next step for the latest task Claude was handed: the reply it asks
    for, or its port, then `omar_complete`. OMAR's PostToolUse hook ends the
    turn at an accepted completion, so no closing message is asked for."""
    names = {t['name'] for t in request.get('tools', [])}
    if SET not in names:
        return {'type': 'text', 'text': 'OK'}  # a side request (title, summary)
    text = shown(request)
    # Claude 2.1.312 and older end a request with a role "system" message
    # (environment context) after the tool result; the model still answers
    # the latest user turn.
    last = [m for m in request['messages'] if m['role'] != 'system'][-1]['content']
    results = [b for b in last if isinstance(b, dict) and b.get('type') == 'tool_result'] \
        if isinstance(last, list) else []
    done = [b.get('tool_use_id', '') for b in results]
    # Claude (2.1.312 and older, at least) may hand the next invocation in
    # beside the accepted completion's result: a new task, not a turn left
    # running.
    handed = isinstance(last, list) and any(
        isinstance(b, dict) and b.get('type') == 'text' and 'OMAR INVOCATION' in b.get('text', '')
        for b in last)
    task = int(re.findall(r'task_id: (\d+)', text)[-1])
    n = len(requests)
    if any(d.startswith('complete') for d in done) and not handed:
        if any(b.get('is_error') for b in results):
            # A refused completion comes back to the model, to fix and retry.
            completions['refused'] += 1
            return {'type': 'tool_use', 'id': f'complete_{n}', 'name': COMPLETE, 'input': {'task_id': task}}
        # An accepted one should have ended the turn (OMAR's PostToolUse hook).
        completions['asked_after_accepted'] += 1
        return {'type': 'text', 'text': 'done'}
    if any(d.startswith('set') for d in done):
        return {'type': 'tool_use', 'id': f'complete_{n}', 'name': COMPLETE, 'input': {'task_id': task}}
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
        return {'type': 'text', 'text': json.dumps({port: value})}
    return {'type': 'tool_use', 'id': f'set_{n}', 'name': SET,
            'input': {'task_id': task, 'port': port, 'value': value}}


class Messages(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get('content-length', '0'))))
        if 'messages' not in body:
            block = {'type': 'text', 'text': 'OK'}
        else:
            requests.append(body)
            agents.append(self.headers.get('user-agent', ''))
            block = answer(body)
        tool = block['type'] == 'tool_use'
        message = {'id': f'msg_{len(requests)}', 'type': 'message', 'role': 'assistant',
                   'model': body.get('model', 'mock'), 'content': [block],
                   'stop_reason': 'tool_use' if tool else 'end_turn', 'stop_sequence': None,
                   'usage': {'input_tokens': 1, 'output_tokens': 1}}
        self.send_response(200)
        if not body.get('stream'):
            self.send_header('content-type', 'application/json')
            self.end_headers()
            return self.wfile.write(json.dumps(message).encode())
        self.send_header('content-type', 'text/event-stream')
        self.end_headers()
        delta = ({'type': 'input_json_delta', 'partial_json': json.dumps(block['input'])} if tool
                 else {'type': 'text_delta', 'text': block['text']})
        empty = dict(block, input={}) if tool else dict(block, text='')
        for name, data in [
                ('message_start', {'type': 'message_start', 'message': dict(message, content=[])}),
                ('content_block_start', {'type': 'content_block_start', 'index': 0, 'content_block': empty}),
                ('content_block_delta', {'type': 'content_block_delta', 'index': 0, 'delta': delta}),
                ('content_block_stop', {'type': 'content_block_stop', 'index': 0}),
                ('message_delta', {'type': 'message_delta', 'delta': {'stop_reason': message['stop_reason'],
                                   'stop_sequence': None}, 'usage': {'output_tokens': 1}}),
                ('message_stop', {'type': 'message_stop'})]:
            self.wfile.write(f'event: {name}\ndata: {json.dumps(data)}\n\n'.encode())


def execute():
    server = ThreadingHTTPServer(('127.0.0.1', 0), Messages)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with scratch('omar-cl-scope-', BIN, 'cl-scope-test') as root:
        home = root / 'home'
        config = home / '.claude'
        config.mkdir(parents=True)
        version = subprocess.run(['claude', '--version'], capture_output=True, text=True)
        print((version.stdout + version.stderr).strip(), flush=True)
        program = root / 'Scoped.omar'
        program.write_text(PROGRAM)
        tmux = 'omar-cl-scope-' + root.name.rsplit('-', 1)[-1]
        inherited = {k: v for k, v in os.environ.items()
                     if not k.startswith(('OMAR_', 'CLAUDE_', 'ANTHROPIC_')) and k not in ('TMUX', 'TMUX_PANE')}
        environment = dict(inherited, HOME=str(home), CLAUDE_CONFIG_DIR=str(config),
                           OMAR_TMUX_SERVER=tmux, TMUX_TMPDIR=str(root / 'tmux'), OMARC_BIN=str(OMARC),
                           DISABLE_AUTOUPDATER='1', CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC='1')
        if LIVE:
            credentials = Path(os.environ.get('OMAR_LIVE_CLAUDE_CREDENTIALS',
                                              Path.home() / '.claude/.credentials.json'))
            shutil.copy(credentials, config / '.credentials.json')
        else:
            # The mock cannot search for tools, so OMAR's are offered outright.
            environment.update(ANTHROPIC_API_KEY='local-mock-only', ENABLE_TOOL_SEARCH='false',
                               ANTHROPIC_BASE_URL=f'http://127.0.0.1:{server.server_port}')
        session = ['-s', 'cl-scope-test']
        try:
            up = subprocess.run([str(BIN), 'up', *session, '--json'], env=environment,
                                capture_output=True, text=True, timeout=120)
            assert up.returncode == 0, up.stdout + up.stderr
            assistant = ask_the_assistant(json.loads(up.stdout)['url'], home)
            result = subprocess.run(
                [str(BIN), 'run', *session, str(program), '--input', 'p.start=alpha',
                 '--replace', '--fg'],
                env=environment, capture_output=True, text=True, timeout=900 if LIVE else 400)
            attempts = [json.loads(line) for path in home.rglob('attempts.jsonl')
                        for line in path.read_text().splitlines()]
            # The keeper's runner config; each attempt's goes with its attempt.
            launches = [json.loads(path.read_text()) for path in home.rglob('protocol-*.json')
                        if not path.name.endswith('.inbox.json')]
        finally:
            server.shutdown()
    return result, attempts, launches, assistant


def ask_the_assistant(url, home):
    """Send the OMAR agent a chat message, as Mission Control does, and return
    the kinds of the events its log then holds."""
    request = urllib.request.Request(f'{url}/v1/chat', data=json.dumps({'text': 'Say OK.'}).encode(),
                                     headers={'content-type': 'application/json'}, method='POST')
    with urllib.request.urlopen(request, timeout=30) as response:
        assert response.status == 202, response.status
    deadline = time.time() + 120
    while time.time() < deadline:
        with urllib.request.urlopen(f'{url}/v1/agent/events?limit=50', timeout=10) as response:
            kinds = [e['kind'] for e in json.loads(response.read())['events']]
        if 'message' in kinds and kinds[-1] == 'status':
            return kinds
        time.sleep(1)
    raise AssertionError(f'the OMAR agent never answered over the protocol runner: {kinds}')


def main():
    result, attempts, launches, assistant = execute()
    output = result.stdout + result.stderr
    assert result.returncode == 0, output
    # The OMAR agent and the keeper ran under the protocol runner, from
    # production's launch lines.
    assert [l['backend'] for l in launches] == ['claude', 'claude'], launches
    assert all(' -p ' not in l['command'] for l in launches), launches
    # The OMAR agent took the chat message as a turn: the operator's
    # message and its answer.
    assert assistant[:2] == ['status', 'user'] and 'message' in assistant, assistant
    if LIVE:
        for port in ['result', 'kept']:
            line = re.search(rf'Output p\.{port} = "\w+"', output)
            assert line, output
            print(line.group(0))
    else:
        # Every model request came from print mode, none from the TUI.
        assert agents and all('sdk-cli' in a for a in agents), set(agents)
        first = [shown(r) for r in requests if 'Step one' in shown(r)]
        second = [shown(r) for r in requests if 'Step two' in shown(r)]
        assert first and second, [shown(r)[:300] for r in requests]
        assert all('SENTINEL-alpha' in s for s in first), first
        assert not any('SENTINEL' in s for s in second), second
        assert 'Output p.result = "fresh"' in output, output
        # The check refused coder's first completion; the model saw it and
        # completed again. No accepted completion left the turn running.
        assert completions == {'refused': 1, 'asked_after_accepted': 0}, completions
        assert 'OMAR REMINDER' not in json.dumps(requests), requests
        assert 'Output p.kept = "remembered"' in output, output
    finished = [a for a in attempts if a['outcome'] != 'started']
    assert [(a['outcome'], a['cleanup_status']) for a in finished] == \
        [('completed', 'stopped')] * 2, attempts
    ids = [a['native_session_id'] for a in finished]
    assert all(UUID.match(i or '') for i in ids) and ids[0] != ids[1], ids
    assert all(a['backend'] == 'Claude' and a['verification'] == 'chosen'
               for a in attempts), attempts
    print(f'PASS: real claude ran p.coder under the protocol runner in two conversations '
          f'({ids[0]}, {ids[1]}){"" if LIVE else "; the second held nothing of the first; keeper kept its own"}')


if __name__ == '__main__':
    main()
    assert_none_left('omar-cl-scope-')
    print('PASS: no session, daemon or worker of the run is still running')
