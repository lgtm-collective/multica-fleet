# shellcheck shell=sh
# Login shells (web shell, `kubectl exec -- bash -l`): the agent's own bin dirs and the
# runtime environment the entrypoint resolved (Docker mode, CA variables; no secrets).
case ":$PATH:" in
  *":$HOME/.local/bin:"*) ;;
  *) PATH="$HOME/.local/bin:$PATH" ;;
esac
export PATH
if [ -r "${XDG_RUNTIME_DIR:-/run/agent}/agent.env" ]; then
  # shellcheck disable=SC1091
  . "${XDG_RUNTIME_DIR:-/run/agent}/agent.env"
fi
# A login shell of the infrastructure (web terminal of fleet-agent, in system/ with oom_score_adj
# -900) moves into its own cgroup below the tasks (memory.sh): what runs in it shares the task budget
# and an OOM kills its largest process, not the daemon. Shells inside a task stay in the task.
if [ -n "${AGENT_TASK_CGROUPS:-}" ] && [ -w "$AGENT_TASK_CGROUPS/cgroup.procs" ] \
  && [ "$(cat /proc/self/cgroup 2>/dev/null)" = "0::/system" ]; then
  for _d in "$AGENT_TASK_CGROUPS"/shell-*; do rmdir "$_d" 2>/dev/null || :; done
  if mkdir "$AGENT_TASK_CGROUPS/shell-$$" 2>/dev/null; then
    echo $$ > "$AGENT_TASK_CGROUPS/shell-$$/cgroup.procs" 2>/dev/null || :
  fi
  echo 0 > /proc/$$/oom_score_adj 2>/dev/null || :
  unset _d
fi
