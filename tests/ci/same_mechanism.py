#!/usr/bin/env python3
"""Nightly and live tests run agents the way production does, or not at all.

A live test that starts `claude -p` (or `codex exec`, `cursor-agent acp`, ...)
itself proves only that the CLI works when a test drives it; production
drives it through OMAR's launch line (`manager::build_agent_command` ->
`Backend::launch_command`) and, for a protocol agent, `omar backend-runner`.
So a scheduled workflow, and every test file it runs (followed through the
paths and local Python imports it names), may start a backend only through
`omar` (`omar up` / `omar run` / `omar connect`): any direct backend start or
hand-written runner config there fails this check, with no exceptions.

Other tests (PR CI against pinned versions, opt-in probes) may probe a CLI
directly only from a file in ALLOWED, with the reason it cannot go through
OMAR. An entry that no longer matches anything fails too, so the list only
shrinks.

Usage: python3 tests/ci/same_mechanism.py   (exit 1 on a violation)
"""
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / '.github/workflows'
BACKENDS = r'(?:claude|codex|cursor-agent|cursor agent|agy|opencode|pi)'
# Starting a backend's agent: its print/protocol/server modes, in a shell
# line or an argv list.
DIRECT = [
    re.compile(r'\bclaude\s+(?:-p|--print)\b'),
    re.compile(r'\bcodex\s+(?:exec|e|app-server)\b'),
    re.compile(r'\b(?:cursor-agent|cursor\s+agent)\s+(?:-p|--print|acp)\b'),
    re.compile(r'\bagy\s+(?:-p|--print|--input-format|--output-format)\b'),
    re.compile(r'\bopencode\s+(?:run|serve|acp)\b'),
    re.compile(r'(?<![\w-])pi\s+(?:-p|--print|--mode)\b'),
    re.compile(r'''["']''' + BACKENDS + r'''["']\s*,\s*["'](?:-p|--print|exec|acp|run|serve|--mode|app-server)["']'''),
    re.compile(r'''shutil\.which\(\s*["']''' + BACKENDS + r'''["']\s*\)'''),
]
# `omar backend-runner` started by a test, on a config it wrote, instead of
# by OMAR's launch line.
RUNNER = re.compile(r'backend-runner\W+--backend')
SELF = Path(__file__).resolve()

ALLOWED = {
    'tests/ci/claude_workflow_contract.py':
        "probes CLI features only the OMAR agent's interactive TUI uses (Workflow, inline --agents MCP, "
        "PreToolUse deny, history opt-out) against pinned Claude in PR CI; the OMAR agent is "
        "operator-facing and has no headless launch to go through. The nightly checks "
        "the same features through OMAR in topology-live.yml's live ultracode smoke step.",
    'tests/ci/claude_prompt_contract.py':
        "PR-CI probe that the pinned CLI keeps its coding prompt with OMAR's append flags; "
        "no agent is launched.",
    'tests/ci/opencode_wake_contract.py':
        "PR-CI probe of the pinned opencode server's HTTP contract that OMAR's delivery uses.",
    'tests/ci/pi_binary_tree.sh':
        "PR-CI probe of OMAR's Pi extension inside pinned pi's RPC mode, against a mock model.",
    'tests/ci/codex_event_wake.py':
        "PR-CI probe of the pinned Codex app-server's wake contract that OMAR's delivery uses.",
    'tests/ci/protocol_runner.py':
        "drives `omar backend-runner` with deterministic fake peers, not a real backend.",
    'tests/ci/native_protocol_agents.py':
        "opt-in manual probe, in no workflow; live coverage of cursor and agy is on demand, in "
        "topology-live.yml, which runs them through `omar run`.",
    'tests/benchmarks/workflow.py':
        "locates the installed cursor-agent to pin a launcher OMAR itself starts.",
    'tests/benchmarks/test_cleanup.py':
        "a process-table fixture line, not a launch.",
}


def scheduled_workflows():
    return [p for p in sorted(WORKFLOWS.glob('*.yml'))
            if re.search(r'^\s*schedule:', p.read_text(), re.M)]


def named_files(path):
    """Repository files `path` runs or imports: paths under tests/ or
    .github/scripts/ it names, and local Python modules it imports."""
    text = path.read_text(errors='replace')
    found = set()
    for name in re.findall(r'((?:tests|\.github/scripts)/[\w./-]+)', text):
        candidate = ROOT / name.rstrip('.')
        if candidate.is_file():
            found.add(candidate)
    if path.suffix == '.py':
        for module in re.findall(r'^\s*(?:from|import)\s+(\w+)', text, re.M):
            candidate = path.parent / f'{module}.py'
            if candidate.is_file():
                found.add(candidate)
    return found


def nightly_files():
    """Every scheduled workflow and, transitively, every file it runs."""
    seen, todo = set(), list(scheduled_workflows())
    while todo:
        path = todo.pop()
        if path in seen or path == SELF:
            continue
        seen.add(path)
        todo.extend(named_files(path) - seen)
    return seen


def hits(path):
    found = []
    for number, line in enumerate(path.read_text(errors='replace').splitlines(), 1):
        if not line.lstrip().startswith(('#', '//')) and any(p.search(line) for p in DIRECT):
            found.append((number, line.strip()))
    return found


def main():
    errors = []
    nightly = nightly_files()
    for path in sorted(nightly):
        rel = path.relative_to(ROOT).as_posix()
        for number, line in hits(path):
            errors.append(f'{rel}:{number}: a nightly/live test starts a backend directly '
                          f'(go through `omar run`/`omar up`): {line}')
        if RUNNER.search(path.read_text(errors='replace')):
            errors.append(f'{rel}: a nightly/live test drives `omar backend-runner` itself; '
                          'only OMAR\'s launch line may start it')
    others = [p for p in (ROOT / 'tests').rglob('*') if p.is_file() and p not in nightly
              and p.suffix in ('.py', '.sh', '.rs', '.js', '.mjs', '.ts')]
    others += [p for p in WORKFLOWS.glob('*.yml') if p not in nightly]
    for path in sorted(others):
        rel = path.relative_to(ROOT).as_posix()
        if path == SELF:
            continue
        found = hits(path)
        if found and rel not in ALLOWED:
            for number, line in found:
                errors.append(f'{rel}:{number}: starts a backend directly; launch it through '
                              f'`omar`, or add the file to ALLOWED with why it cannot: {line}')
        if rel in ALLOWED and not found and not RUNNER.search(path.read_text(errors='replace')):
            errors.append(f'{rel}: no longer starts a backend directly; remove it from ALLOWED')
    for rel in ALLOWED:
        if (ROOT / rel) in nightly:
            errors.append(f'{rel}: allowed as a direct probe, but a scheduled workflow runs it')
        if not (ROOT / rel).exists():
            errors.append(f'{rel}: in ALLOWED but missing; remove the entry')
    for error in errors:
        print(f'FAIL: {error}')
    if errors:
        sys.exit(1)
    print(f'PASS: {len(nightly)} nightly/live files start backends only through omar; '
          f'{len(ALLOWED)} reasoned PR-CI probes')


if __name__ == '__main__':
    main()
