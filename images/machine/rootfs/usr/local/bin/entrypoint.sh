#!/usr/bin/env bash
# Entrypoint of the multica-fleet machine image (from multica-agent-runtime), started by `tini -g` (signals reach dockerd and the main process).
#
#   daemon (default)  Multica daemon in the foreground; Docker per DIND_MODE (default auto); agent
#                     CLIs per task in bubblewrap per AGENT_SANDBOX (default off, see sandbox.sh);
#                     Claude through
#                     the cold-resume guard per COLD_RESUME (default on, see claude.sh); env profiles
#                     from the mounted agent profiles per MULTICA_AGENT_ID (see env-profile.sh)
#   doctor            runtime-doctor
# multica-fleet: FLEET_DOCKER_DEVICE (block device for Docker data, formatted on first use) and
# FLEET_MACHINE_CLIS (comma list: only these CLIs are offered to the daemon), see fleet.sh.
# OOM containment (guest RAM fit under Kata, one cgroup per task, oom_score_adj): see memory.sh.
#   <command>         runs the command after the same setup (DIND_MODE default off)
#
# Started as root (rootful Docker, or rootless inside a user-namespaced pod) it prepares what needs
# root, then re-executes itself as the agent (uid 1000) with setpriv.
set -euo pipefail

LIB=/usr/local/lib/multica-agent-runtime
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/common.sh
. "$LIB/common.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/home.sh
. "$LIB/home.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/env.sh
. "$LIB/env.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/git-auth.sh
. "$LIB/git-auth.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/dind.sh
. "$LIB/dind.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/mcp.sh
. "$LIB/mcp.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/sandbox.sh
. "$LIB/sandbox.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/claude.sh
. "$LIB/claude.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/env-profile.sh
. "$LIB/env-profile.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/fleet.sh
. "$LIB/fleet.sh"
# shellcheck source=SCRIPTDIR/../lib/multica-agent-runtime/memory.sh
. "$LIB/memory.sh"

cmd=${1:-daemon}
case "$cmd" in
  daemon) : "${DIND_MODE:=auto}" ;;
  *) : "${DIND_MODE:=off}" ;;
esac
export DIND_MODE
unset_placeholders

# --- root phase --------------------------------------------------------------------------------
if [ "$(id -u)" = 0 ]; then
  install -d -o 1000 -g 1000 -m 0700 "$XDG_RUNTIME_DIR"
  # guest RAM fit, system/ + tasks/ cgroups, oom_score_adj (memory.sh); before anything is started
  memory_root_phase
  # before the chown (a fresh filesystem root belongs to root) and before fleet_docker_disk
  # (DIND_DATA_ROOT=/data/docker is mounted on top of the data disk)
  fleet_data_disk
  fleet_home_on_data
  for d in "$HOME" /data; do
    if [ -d "$d" ] && [ "$(stat -c %u "$d")" != 1000 ]; then
      chown 1000:1000 "$d"
    fi
  done
  fleet_docker_disk
  dind_root_phase
  export DIND_RESOLVED=1
  exec setpriv --reuid=1000 --regid=1000 --init-groups --inh-caps=-all -- "$0" "$@"
fi

# --- agent phase -------------------------------------------------------------------------------
# agent.env (sourced by login shells) belongs to the daemon container; a shell container in the same
# pod shares /run/agent and reads it, so other commands write their own file.
if [ "$cmd" != daemon ]; then
  AGENT_ENV_FILE="$XDG_RUNTIME_DIR/agent-$(basename "$cmd" | tr -cd 'a-zA-Z0-9_-').env"
fi
if ! : > "$AGENT_ENV_FILE" 2>/dev/null; then
  AGENT_ENV_FILE=$(mktemp)
fi
seed_home
setup_ca_env
setup_claude_defaults
# containers of one pod share $HOME and /run/agent: serialize the git/tea and agent config writes
(
  flock -w 30 9 || warn "setup lock busy, continuing"
  setup_git || warn "git/tea setup incomplete"
  register_browser_mcps || warn "browser MCP registration incomplete"
) 9>"$XDG_RUNTIME_DIR/setup.lock"
dind_agent_phase

run_daemon() {
  if ! is_set MULTICA_TOKEN; then
    log "MULTICA_TOKEN is not set: create a personal access token in Multica (Settings -> API Tokens),"
    log "put it into the runner secret and restart. Waiting."
    exec sleep infinity
  fi
  if ! is_set MULTICA_SERVER_URL; then
    warn "MULTICA_SERVER_URL is not set: the CLI uses its default server"
  fi
  setup_sandbox
  setup_cold_resume
  setup_env_profiles
  fleet_sync_profiles
  fleet_select_clis
  fleet_start_agent
  multica version || true
  # registers the token and the workspaces it can see in $HOME/.multica; its stdout only holds a
  # "Run 'multica daemon start'" hint that is wrong here (errors still go to stderr)
  multica login --token "$MULTICA_TOKEN" >/dev/null
  log "logged in to ${MULTICA_SERVER_URL:-the default server}; starting the daemon"
  fleet_daemon_log_to_stdout
  exec multica daemon start --foreground "$@"
}

case "$cmd" in
  daemon)
    shift || true
    run_daemon "$@"
    ;;
  doctor)
    shift
    exec runtime-doctor "$@"
    ;;
  *) exec "$@" ;;
esac
