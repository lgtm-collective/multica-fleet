#!/usr/bin/env bash
# Task sandbox test (agent-sandbox), run by smoke.sh as uid 1000 after the entrypoint's setup.
# Simulates the daemon: a task environment, a second task, the runner home, a bare repo cache with a
# worktree. With SMOKE_DIND=1 also Docker from inside the sandbox.
# shellcheck disable=SC2016  # commands for the sandbox, expanded inside
set -euo pipefail
trap 'echo "FAIL: sandbox.sh line $LINENO: $BASH_COMMAND" >&2' ERR
fail() { echo "FAIL: $*" >&2; exit 1; }
step() { echo; echo "--- sandbox: $*"; }

out=$(bwrap --ro-bind / / --unshare-pid --unshare-ipc --unshare-uts --proc /proc --dev /dev true 2>&1) \
  || fail "bwrap cannot create namespaces: $out"

step "fake task"
WS=/data/workspaces
root=$WS/ws1/task1
other=$WS/ws1/task2
mkdir -p "$root/workdir" "$other/workdir" /data/tmp/task1 "$root/config"
echo own > "$root/workdir/marker"
echo next-to-workdir > "$root/settings.json"
echo secret-of-task2 > "$other/workdir/file"
echo runner-only > "$HOME/runner-file"
mkdir -p "$HOME/.pi/agent/extensions" && echo ext > "$HOME/.pi/agent/extensions/provider.ts"
mkdir -p "$WS/.repos/ws1"
git init -q --bare "$WS/.repos/ws1/r.git"
git -C "$WS/.repos/ws1/r.git" -c user.email=t@t -c user.name=t commit-tree -m init \
  "$(git -C "$WS/.repos/ws1/r.git" hash-object -t tree -w /dev/null)" > /tmp/commit
git -C "$WS/.repos/ws1/r.git" update-ref refs/heads/main "$(cat /tmp/commit)"
git -C "$WS/.repos/ws1/r.git" worktree add -q "$root/workdir/repo" main
mkdir -p /tmp/multica-mcp-test && echo '{}' > /tmp/multica-mcp-test/mcp.json

task_env=(MULTICA_TASK_ID=task1 MULTICA_AGENT_ID=agent1 MULTICA_WORKSPACE_ID=ws1
  "MULTICA_TASK_WORKSPACES_ROOT=$WS" "MULTICA_TASK_CONFIG_ROOT=$root/config" TMPDIR=/data/tmp/task1
  MULTICA_TOKEN=mat_task GH_TOKEN=gh-secret LLM_API_KEY=llm-secret PLAIN_VAR=plain)
S() { (cd "$root/workdir" && env "${task_env[@]}" agent-sandbox bash -c "$1"); }
blocked() { if S "$1" >/dev/null 2>&1; then fail "reachable from the sandbox: $1"; fi; }

step "isolation"
env FAKE_DAEMON=1 sleep 3299 &
fake_daemon=$!
blocked "pgrep -f 'slee[p] 3299'" # the bracket keeps the pattern from matching this command itself
kill "$fake_daemon"
blocked "grep -qa gh-secret /proc/1/environ /proc/self/environ"
blocked '[ -n "${GH_TOKEN:-}${LLM_API_KEY:-}" ]'
blocked "cat $other/workdir/file"
blocked "cat $HOME/runner-file"
blocked "ls $HOME/.bashrc"
blocked "cat /home/agent/runner-file"
mkdir -p /data/agent-homes/other-agent
echo other-agent-secret > /data/agent-homes/other-agent/file
blocked "cat /data/agent-homes/other-agent/file"
if (cd "$root/workdir" && env "${task_env[@]}" agent-sandbox cat /data/agent-homes/other-agent/file >/dev/null 2>&1); then
  fail "argument /data/... exposed another agent's home"
fi
if (cd "$root/workdir" && env "${task_env[@]}" agent-sandbox cat /data/../home/agent/runner-file >/dev/null 2>&1); then
  fail "argument path traversal exposed the runner home"
fi
S '[ "$PLAIN_VAR" = plain ] && [ "$MULTICA_TOKEN" = mat_task ]' || fail "task variables not passed"
S '[ "$HOME" = /data/agent-homes/agent1 ] && [ -f "$HOME/.bashrc" ]' || fail "per-agent home not set up"
S '[ "$(cat marker)" = own ] && [ -s ../settings.json ] && touch "$TMPDIR/x" ../config/y' || fail "task paths"
# the machine-wide build cache is shared by all agents (sccache)
S 'mkdir -p "$SCCACHE_DIR" && echo agent1 > "$SCCACHE_DIR/shared"' || fail "build cache not writable"
(cd "$root/workdir" && env "${task_env[@]}" MULTICA_AGENT_ID=agent2 agent-sandbox bash -c \
  '[ "$(cat "$SCCACHE_DIR/shared")" = agent1 ]') || fail "build cache not shared between agents"
S 'echo persisted >> "$HOME/.bashrc"'
grep -q persisted /data/agent-homes/agent1/.bashrc || fail "home write did not persist"
grep -q persisted "$HOME/.bashrc" && fail "home write reached the runner home"
S 'jq -e ".mcpServers | has(\"playwright\")" "$HOME/.claude/.claude.json" >/dev/null' \
  || fail "browser MCPs not registered in the per-agent home"
S '[ "$(cat "$HOME/.pi/agent/extensions/provider.ts")" = ext ]' || fail "Pi extensions of the runner not visible"
blocked 'echo x > "$HOME/.pi/agent/extensions/provider.ts"'
# a token subscription's env token wins over a stale saved .credentials.json in the per-agent home
mkdir -p /data/agent-homes/agent1/.claude && echo '{"claudeAiOauth":{"accessToken":"stale"}}' > /data/agent-homes/agent1/.claude/.credentials.json
(cd "$root/workdir" && env "${task_env[@]}" CLAUDE_CONFIG_DIR=/home/agent/.claude \
  CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-test AGENT_SANDBOX_PASS_ENV=CLAUDE_CODE_OAUTH_TOKEN \
  agent-sandbox bash -c '[ ! -s /home/agent/.claude/.credentials.json ]') \
  || fail "token env did not hide a stale Claude credentials file"
grep -q stale /data/agent-homes/agent1/.claude/.credentials.json || fail "stale Claude credentials file was changed on disk"
rm -f /data/agent-homes/agent1/.claude/.credentials.json
S 'cd repo && git -c user.email=t@t -c user.name=t commit -q --allow-empty -m sandbox' || fail "worktree commit"
(cd "$root/workdir" && env "${task_env[@]}" agent-sandbox bash -c 'cat /tmp/multica-mcp-test/mcp.json' \
  --mcp-config /tmp/multica-mcp-test/mcp.json) >/dev/null || fail "daemon temp file from the arguments not visible"
S 'nix-store --add "$TMPDIR/x" >/dev/null' || fail "/nix not writable"

step "pass-through"
task_env+=('AGENT_SANDBOX_PASS_ENV=GH_TOKEN,MULTICA_FOO')
S '[ "$GH_TOKEN" = gh-secret ] && [ -z "${LLM_API_KEY:-}" ]' || fail "AGENT_SANDBOX_PASS_ENV"
unset 'task_env[-1]'

step "handoff between agents of one issue"
for d in "$root" "$other"; do
  mkdir -p "$d/workdir/.multica"
  echo '{"issue_id":"issue1"}' > "$d/workdir/.multica/daemon_task_context.json"
  echo brief > "$d/workdir/CLAUDE.md"
done
# a Pi-style session file named in the arguments (the extra argument is $0 for bash -c)
echo '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"agent1 was here GH_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123"}]}}' \
  > /tmp/handoff-s1.jsonl
(cd "$root/workdir" && env "${task_env[@]}" agent-sandbox bash -c true --session=/tmp/handoff-s1.jsonl) || fail "agent1 task"
[ ! -e "$root/handoff" ] || fail "handoff written without a predecessor"
(cd "$other/workdir" && env "${task_env[@]}" MULTICA_TASK_ID=task2 MULTICA_AGENT_ID=agent2 agent-sandbox bash -c '
  grep -q "agent1 was here" ../handoff/HANDOFF.md && ! grep -q ghp_ ../handoff/HANDOFF.md \
  && grep -q fleet-handoff CLAUDE.md && [ "$(cat "$1/marker")" = own ] && ! touch "$1/marker" 2>/dev/null \
  && [ ! -e /data/agent-homes/agent1 ] && [ ! -e /data/handoff ]' _ "$root/workdir") \
  || fail "handoff to agent2 (summary, read-only predecessor workdir, no other home, no ledger)"
jq -e '.agent_id == "agent2" and .cli == "bash" and .machine != ""' /data/handoff/ledger/ws1/issue1/task2.json >/dev/null || fail "handoff ledger"
jq -e '.agent_id == "agent1" and .exit_code == 0' /data/handoff/ledger/ws1/issue1/task1.json >/dev/null || fail "task end record"

step "stdin is preserved through the sandbox"
out=$(printf 'stdin-ok\n' | (cd "$root/workdir" && env "${task_env[@]}" AGENT_SANDBOX_HANDOFF=off agent-sandbox cat))
[ "$out" = stdin-ok ] || fail "sandboxed CLI stdin was not preserved: '$out'"

step "stale handoff temp cleanup"
touch /data/handoff/.tmpstale
touch -d '2 hours ago' /data/handoff/.tmpstale
(cd "$root/workdir" && env "${task_env[@]}" MULTICA_TASK_ID=cleanup1 /usr/local/bin/fleet-agent handoff \
  --mode=summary --dir=/data/handoff --workspace=ws1 --agent=agent1 --cli=bash --task-root="$root" \
  --workdir="$root/workdir" --home=/nonexistent --machine=test >/dev/null 2>&1) || true
[ ! -e /data/handoff/.tmpstale ] || fail "stale Omni-style temp file was not cleaned"

step "refusals and probes"
(cd "$HOME" && env "${task_env[@]}" agent-sandbox true 2>/dev/null) && fail "task outside /data was not refused"
(cd "$root/workdir" && env "${task_env[@]}" MULTICA_AGENT_ID=../x agent-sandbox true 2>/dev/null) \
  && fail "bad agent id was not refused"
probe=$(mktemp -d)
(cd "$probe" && env -u MULTICA_TASK_ID MULTICA_TOKEN=mul_daemon agent-sandbox bash -c \
  '[ "$HOME" = /home/agent ] && [ ! -e /home/agent/runner-file ] && [ -z "${MULTICA_TOKEN:-}" ] \
  && [ -f /home/agent/.pi/agent/extensions/provider.ts ]') \
  || fail "probe mode"
for c in claude codex pi omp; do
  (cd "$probe" && "/usr/local/lib/multica-agent-runtime/sandbox-bin/$c" --version) || fail "$c --version through the shim"
done

step "cancellation"
(cd "$root/workdir" && env "${task_env[@]}" agent-sandbox sleep 3301) &
pid=$!
sleep 2
kill -TERM "$pid"
sleep 2
pgrep -f 'sleep 3301' >/dev/null && fail "sandboxed process survived TERM of the wrapper"

if [ "${SMOKE_DIND:-0}" = 1 ]; then
  step "docker from inside"
  img=docker.io/library/alpine:3.24.3@sha256:be2656061b536c1883c4034790e21d0a09c5aaaf51968b89368a3c0371ea2c9a
  S "docker run --rm -v \"\$PWD:/src\" $img cat /src/marker | grep -qx own" || fail "docker bind mount of the work dir"
  S "echo h > \"\$HOME/h\" && docker run --rm -v \"\$HOME:/h\" $img cat /h/h | grep -qx h" || fail "docker bind mount of HOME"
  S 'docker run -d --name sbx-web -p 127.0.0.1:18090:8080 smoke-web >/dev/null
     for _ in $(seq 30); do curl -fsS http://127.0.0.1:18090/ 2>/dev/null | grep -q "nested container" && exit 0; sleep 1; done
     exit 1' || fail "published port from inside the sandbox"
  # same flags as the screenshot step of smoke.sh (--disable-gpu: a privileged container sees the
  # host's /dev/dri); Chrome's stderr is kept for the log on failure
  if ! S 'timeout 90 /opt/google/chrome/chrome --headless --disable-gpu --dump-dom http://127.0.0.1:18090/ \
      >"$TMPDIR/chrome.out" 2>"$TMPDIR/chrome.err"; grep -q "nested container" "$TMPDIR/chrome.out"'; then
    tail -n 30 /data/tmp/task1/chrome.err >&2 || true
    fail "Chrome in the sandbox against the published port"
  fi
  docker rm -f sbx-web >/dev/null
  (cd "$root/workdir" && env "${task_env[@]}" AGENT_SANDBOX_DOCKER=0 agent-sandbox bash -c 'docker info' >/dev/null 2>&1) \
    && fail "AGENT_SANDBOX_DOCKER=0 still has Docker"
fi

step "git credential grant (repo checkout lends the task's credential)"
printf '#!/bin/sh\nsleep 3\n' > "$root/workdir/fake-multica"
chmod +x "$root/workdir/fake-multica"
mkdir -p /run/agent/git-grants/task2
S '[ -d /run/agent/git-grants/task1 ] && [ -d /run/agent/git-grant-locks ] && [ ! -e /run/agent/git-grants/task2 ]' \
  || fail "grant directories: own one only"
(cd "$root/workdir" && env "${task_env[@]}" AGENT_SANDBOX_PASS_ENV=TASK_TOKEN TASK_TOKEN=grant-secret \
  FLEET_MULTICA_CLI_REAL="$root/workdir/fake-multica" GIT_CONFIG_COUNT=1 \
  GIT_CONFIG_KEY_0=credential.https://git.grant.test.helper \
  'GIT_CONFIG_VALUE_0=!f() { test "$1" = get && printf "username=git\npassword=%s\n" "$TASK_TOKEN"; }; f' \
  agent-sandbox fleet-agent multica-cli repo checkout https://git.grant.test/r/x) &
grant_task=$!
for _ in $(seq 50); do
  compgen -G '/run/agent/git-grants/task1/*.sock' >/dev/null && break
  sleep 0.1
done
ask() { # the runner's git (the daemon's repo cache) asks for a credential of repo $1
  { printf 'protocol=https\nhost=git.grant.test\npath=%s\n\n' "$1" |
    GIT_TERMINAL_PROMPT=0 git credential fill 2>/dev/null | sed -n 's/^password=//p'; } || true
}
[ "$(ask r/x.git)" = grant-secret ] || fail "the runner's git did not get the task's credential"
[ -z "$(ask r/other)" ] || fail "the grant answered for another repo"
wait "$grant_task"
[ -z "$(ask r/x)" ] || fail "the grant still answers after the checkout"
[ ! -e /run/agent/git-grants/task1 ] || fail "grant directory left behind"
rmdir /run/agent/git-grants/task2

echo
echo "sandbox test passed"
