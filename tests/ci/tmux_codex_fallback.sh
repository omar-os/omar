#!/usr/bin/env bash
set -euo pipefail

OMAR_BIN="${OMAR_BIN:-target/debug/omar}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

if ! command -v tmux >/dev/null 2>&1; then
  echo "tmux is required" >&2
  exit 1
fi

if [ ! -x "$OMAR_BIN" ]; then
  echo "OMAR binary not found or not executable: $OMAR_BIN" >&2
  exit 1
fi

server=""
session_id=""
home_dir="$(mktemp -d)"
state_file="$home_dir/.omar/fake-codex-fallback.log"
fake_codex="$home_dir/fake-codex"
codex_exec="$home_dir/codex"

cleanup() {
  if [ -n "$session_id" ]; then
    HOME="$home_dir" "$OMAR_BIN" down -s "$session_id" --force --timeout 5 >/dev/null 2>&1 || true
  fi
  if [ -n "$server" ]; then
    tmux -L "$server" kill-server >/dev/null 2>&1 || true
  fi
  rm -rf "$home_dir"
}
trap cleanup EXIT

mkdir -p "$home_dir/.omar"
cat >"$fake_codex" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

state_file="__STATE_FILE__"
prev_attempt=$(cat "${state_file}.count" 2>/dev/null || echo 0)
attempt=$(( prev_attempt + 1 ))
printf '%s\n' "$*" >> "$state_file"
# Confirm native exec uses the operator history home.
printf 'CODEX_HOME=%s\n' "${CODEX_HOME:-}" >> "$state_file"
echo "$attempt" > "${state_file}.count"
printf '%s\n' "attempt ${attempt}" >> "$state_file"

# Always succeeds on first launch.
exec sleep 9999
EOF
awk -v sf="$state_file" '{gsub("__STATE_FILE__", sf); print}' "$fake_codex" > "${fake_codex}.tmp"
mv "${fake_codex}.tmp" "$fake_codex"
chmod +x "$fake_codex"
ln -sf "$fake_codex" "$codex_exec"

cat >"$home_dir/.omar/config.toml" <<EOF
[dashboard]
refresh_interval = 1
session_prefix = "omar-agent-"

[agent]
default_command = "$codex_exec --search --dangerously-bypass-approvals-and-sandbox"
default_workdir = "."
EOF

tmux_cmd() {
  HOME="$home_dir" python3 "$REPO_ROOT/tests/ci/agent_tmux.py" "$server" "$@"
}

wait_for_session() {
  local session="$1"
  for _ in $(seq 1 120); do
    if tmux_cmd has-session -t "$session" 2>/dev/null; then
      return 0
    fi
    sleep 0.1
  done
  echo "Timed out waiting for tmux session: $session" >&2
  return 1
}

session_has_live_pane() {
  local session="$1"
  if ! tmux_cmd list-panes -t "$session" -F "#{pane_pid}" 2>/dev/null | tr -d '[:space:]' | grep -q .; then
    return 1
  fi
  return 0
}

wait_for_live_manager() {
  local session="$1"
  for _ in $(seq 1 120); do
    if session_has_live_pane "$session"; then
      return 0
    fi
    sleep 0.1
  done
  return 1
}

wait_for_state_file() {
  for _ in $(seq 1 120); do
    if [ -s "$state_file" ]; then
      return 0
    fi
    sleep 0.1
  done
  return 1
}

wait_for_state_marker() {
  local pattern="$1"
  for _ in $(seq 1 300); do
    if grep -q "$pattern" "$state_file"; then
      return 0
    fi
    sleep 0.1
  done
  return 1
}

capture_dashboard() {
  tmux_cmd capture-pane -pt omar-dashboard:0.0 -S -200 -p
}

fail() {
  local message="$1"
  printf 'FAIL: %s\n' "$message" >&2
  if [ -f "$state_file" ]; then
    echo "---- fake-codex log ----" >&2
    cat "$state_file" >&2 || true
  fi
  echo "---- dashboard ----" >&2
  capture_dashboard >&2 || true
  echo "---- sessions ----" >&2
  tmux_cmd list-sessions -F '#{session_name}|attached=#{session_attached}|pid=#{session_pid}|cmd=#{pane_current_command}' >&2 || true
  exit 1
}

session_json="$(cd "$REPO_ROOT" && HOME="$home_dir" "$OMAR_BIN" up -s harness --json)"
session_id="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["name"])' <<<"$session_json")"
server="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["tmux_server"])' <<<"$session_json")"
tmux_cmd new-session -d -s omar-dashboard \
  "cd '$REPO_ROOT' && HOME='$home_dir' '$OMAR_BIN' attach -s '$session_id' --tui"

wait_for_session omar-dashboard || fail "dashboard session did not start"
wait_for_session omar-agent-ea-0 || fail "initial manager session failed to appear"
wait_for_live_manager omar-agent-ea-0 || fail "manager session never became live"

# The managed console is idle until a side-channel message starts native exec.
# Never type into the agent's terminal to trigger this test.
export OMAR_TEST_SERVER="$server"
export AGENT_TMUX="$REPO_ROOT/tests/ci/agent_tmux.py"
python3 - <<'PYTHON'
import json, os, socket, subprocess, time
for _ in range(120):
    stamp = subprocess.run(['python3', os.environ['AGENT_TMUX'], os.environ['OMAR_TEST_SERVER'], 'show-environment',
                            '-t', 'omar-agent-ea-0', 'OMAR_DELIVERY'], capture_output=True, text=True).stdout.strip()
    if stamp.startswith('OMAR_DELIVERY=managed:'):
        path = stamp.split('managed:', 1)[1]
        try:
            with socket.socket(socket.AF_UNIX) as client:
                client.connect(path)
                client.sendall(b'{"text":"startup verification"}\n')
                assert 'accepted' in json.loads(client.makefile('rb').readline())
                break
        except FileNotFoundError:
            pass
    time.sleep(.1)
else:
    raise AssertionError('manager never exposed a managed side channel')
PYTHON

if ! wait_for_state_file; then
  fail "fake codex script was never invoked"
fi

sleep 0.1

if ! wait_for_state_marker "attempt 1"; then
  fail "expected initial manager startup attempt"
fi

if ! grep -q "^attempt 1$" "$state_file"; then
  fail "failed to observe first startup attempt"
fi

# --search explicitly selects the native exec protocol runner, independent of
# the host's temporary-directory path length. The real shared-home/socket path
# is checked separately by codex_shared_home.py.
for setting in 'mcp_servers\.omar\.command' 'mcp_servers\.omar\.args'; do
  if ! grep -q "$setting" "$state_file"; then
    fail "codex was not configured with $setting"
  fi
done
# No codex has this flag, and 0.178+ exits on a -c key it does not know.
if grep -q 'features\.scheduled_tasks' "$state_file"; then
  fail "codex was passed features.scheduled_tasks"
fi

if grep -q "^attempt 2$" "$state_file"; then
  fail "unexpected retry attempt"
fi

if ! grep -q -- "--dangerously-bypass-approvals-and-sandbox" "$state_file"; then
  fail "startup command did not include the codex bypass flag"
fi

if grep -q -- "--no-alt-screen" "$state_file"; then
  fail "startup command unexpectedly disabled the codex alternate screen"
fi

if capture_dashboard | grep -q "failed to start"; then
  fail "dashboard reports failed manager startup"
fi

tmux_cmd kill-session -t omar-dashboard >/dev/null 2>&1 || true
tmux_cmd kill-session -t omar-agent-ea-0 >/dev/null 2>&1 || true

echo "PASS: codex manager startup keeps approval flag on single startup attempt"
