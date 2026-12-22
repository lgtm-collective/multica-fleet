# shellcheck shell=bash
# Env profiles: sets of variables and MCP servers declared in $AGENT_PROFILES_DIR (ConfigMap /
# Secret, written by the multica-fleet portal/controller), applied to a task when the agents map
# ($AGENT_PROFILES_DIR/agents.map) has an entry for the task's MULTICA_AGENT_ID. Always on: every
# CLI's MULTICA_<CLI>_PATH is wrapped with the profile-bin shim, which execs what
# MULTICA_<CLI>_PATH was before (the cold-resume guard, the sandbox shim, a custom path or the real
# CLI). Runs last, after setup_sandbox and setup_cold_resume, so the profile variables reach both.
PROFILE_SHIMS=/usr/local/lib/multica-agent-runtime/profile-bin

setup_env_profiles() {
  local cli var next wrapped=()
  for cli in claude codex pi omp; do
    command -v "$cli" >/dev/null || continue
    var=MULTICA_${cli^^}_PATH
    next=${!var:-}
    [ "$next" = "$PROFILE_SHIMS/$cli" ] && continue # already wrapped (the entrypoint ran twice)
    [ -n "$next" ] || next=$(command -v "$cli")
    export "ENV_PROFILE_NEXT_${cli^^}=$next" "$var=$PROFILE_SHIMS/$cli"
    wrapped+=("$cli")
  done
  agent_env AGENT_PROFILES_DIR "${AGENT_PROFILES_DIR:-/etc/multica-agent-runtime/profiles}"
  local declared=0
  [ -d "$AGENT_PROFILES_DIR" ] && declared=$(find "$AGENT_PROFILES_DIR" -maxdepth 1 -name '*.json' ! -name '.*' | wc -l)
  log "env profiles: ${wrapped[*]:-no CLI} (per agent from $AGENT_PROFILES_DIR/agents.map by MULTICA_AGENT_ID; $declared profile file(s) in $AGENT_PROFILES_DIR)"
}
