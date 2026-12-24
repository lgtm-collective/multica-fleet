# shellcheck shell=bash
# Memory containment (root phase of the entrypoint). AGENT_MEMORY_CONTAINMENT=off turns all of it off.
#
# Under Kata the pod's host cgroup holds the whole VM: memory limit + RuntimeClass overhead. The VM
# itself has Kata's default_memory (2 GiB by default) plus the limit as RAM, and a page the guest has
# touched once stays allocated on the host (QEMU shmem). Once the guest has touched more than the host
# cgroup allows, the host kills QEMU: the whole machine with every task. So:
#   memory_fit_guest  (Kata VM only: FLEET_KATA_VM=1, set by the controller; privileged) takes guest
#                     RAM above container limit + AGENT_GUEST_MEMORY_HEADROOM (default 768Mi, "off" =
#                     keep all) offline, so the guest runs out first and its own OOM killer decides
#   memory_cgroups    (writable cgroup v2) system/ for tini, the daemon, fleet-agent, dockerd;
#                     tasks/ (delegated to the agent) with memory.max = limit - AGENT_SYSTEM_MEMORY_RESERVE
#                     (default 512Mi) for the agent CLIs (one cgroup each, memory.oom.group=1, made by
#                     agent-env-profile) and Docker's containers. No budget per task: tasks share
#                     tasks/, and when it is full the kernel kills the largest process together with its
#                     task (whole CLI process tree); the daemon and sibling tasks keep running
#   memory_protect    oom_score_adj -900 for everything the entrypoint starts; agent-env-profile resets
#                     its own (the task's) to 0
MEMORY_CG=${MEMORY_CGROUP_ROOT:-/sys/fs/cgroup}
MEMORY_SYS=${MEMORY_SYSFS:-/sys/devices/system/memory}
MEMORY_PROC=${MEMORY_PROC:-/proc}

# bytes of "512Mi", "2Gi", "1G", "1048576"; fails on anything else
mem_bytes() {
  local v=$1 n u
  [[ $v =~ ^([0-9]+)([KMGT]i?)?$ ]] || return 1
  n=${BASH_REMATCH[1]} u=${BASH_REMATCH[2]}
  case "$u" in
    "") echo "$n" ;;
    Ki) echo $((n << 10)) ;;
    Mi) echo $((n << 20)) ;;
    Gi) echo $((n << 30)) ;;
    Ti) echo $((n << 40)) ;;
    K) echo $((n * 1000)) ;;
    M) echo $((n * 1000 ** 2)) ;;
    G) echo $((n * 1000 ** 3)) ;;
    T) echo $((n * 1000 ** 4)) ;;
  esac
}
mem_mib() { echo "$(($1 >> 20)) MiB"; }

# memory.max of this container's cgroup (= the pod's memory limit), empty when unlimited/unknown
memory_limit() {
  local v
  v=$(cat "$MEMORY_CG/memory.max" 2>/dev/null) || return 0
  # status 0 also for "max": callers run limit=$(memory_limit) under set -e
  if [[ $v =~ ^[0-9]+$ ]]; then echo "$v"; fi
}

memory_fit_guest() {
  [ "${FLEET_KATA_VM:-}" = 1 ] || return 0
  local spec=${AGENT_GUEST_MEMORY_HEADROOM:-768Mi} headroom limit bs target online d b n=0 blocks=()
  case "$spec" in off | none | 0) return 0 ;; esac
  if ! headroom=$(mem_bytes "$spec"); then
    warn "memory: AGENT_GUEST_MEMORY_HEADROOM=$spec is no size (e.g. 768Mi), guest memory unchanged"
    return 0
  fi
  limit=$(memory_limit)
  [ -n "$limit" ] && [ -r "$MEMORY_SYS/block_size_bytes" ] || return 0
  bs=$((16#$(cat "$MEMORY_SYS/block_size_bytes")))
  ((bs > 0)) || return 0
  target=$((limit + headroom))
  for d in "$MEMORY_SYS"/memory[0-9]*; do
    [ "$(cat "$d/state" 2>/dev/null)" = online ] && blocks+=("${d##*/memory}")
  done
  online=$((${#blocks[@]} * bs))
  ((online - bs >= target)) || return 0
  if [ ! -w "$MEMORY_SYS/memory${blocks[0]}/state" ]; then
    warn "memory: guest RAM $(mem_mib "$online") > limit $(mem_mib "$limit") + headroom $(mem_mib "$headroom"), but $MEMORY_SYS is read-only (not privileged): the host may kill the whole VM before the guest's OOM killer acts"
    return 0
  fi
  # highest blocks first (hot-plugged, never touched); offlining loops while pages cannot be migrated,
  # timeout's SIGTERM interrupts it
  for b in $(printf '%s\n' "${blocks[@]}" | sort -rn); do
    ((online - bs >= target)) || break
    # shellcheck disable=SC2016  # $1 expands in the inner sh
    if timeout 10 sh -c 'echo offline > "$1"' sh "$MEMORY_SYS/memory$b/state" 2>/dev/null; then
      online=$((online - bs))
      n=$((n + 1))
    fi
  done
  if ((online - bs >= target)); then
    warn "memory: only $n block(s) went offline, guest RAM $(mem_mib "$online") > limit $(mem_mib "$limit") + headroom $(mem_mib "$headroom")"
  else
    log "memory: $n guest RAM block(s) offline, $(mem_mib "$online") left (limit $(mem_mib "$limit") + headroom $(mem_mib "$headroom")), so the guest runs out before the pod's host cgroup"
  fi
}

# enables all available controllers for the children of $1: at once, else one by one (one write fails
# as a whole when a single controller cannot be enabled)
memory_delegate() {
  local all c
  all=$(sed -e 's/^/+/' -e 's/ / +/g' "$1/cgroup.controllers" 2>/dev/null) || return 0
  echo "$all" > "$1/cgroup.subtree_control" 2>/dev/null && return 0
  for c in $all; do
    echo "$c" > "$1/cgroup.subtree_control" 2>/dev/null || :
  done
}

memory_cgroups() {
  local cg=$MEMORY_CG limit spec=${AGENT_SYSTEM_MEMORY_RESERVE:-512Mi} reserve f
  if [ ! -f "$cg/cgroup.controllers" ] || [ ! -w "$cg/cgroup.subtree_control" ]; then
    log "memory: cgroup v2 not writable (not privileged), no task cgroups: an OOM picks by oom_score_adj only"
    return 0
  fi
  mkdir -p "$cg/system" "$cg/tasks"
  # no process may stay in a cgroup that hands controllers down (moby's dind does the same with init/)
  xargs -rn1 < "$cg/cgroup.procs" > "$cg/system/cgroup.procs" 2>/dev/null || :
  memory_delegate "$cg"
  memory_delegate "$cg/tasks"
  if ! grep -qw memory "$cg/tasks/cgroup.subtree_control" 2>/dev/null; then
    warn "memory: memory controller not available in $cg, no task cgroups"
    return 0
  fi
  limit=$(memory_limit)
  if ! reserve=$(mem_bytes "$spec"); then
    warn "memory: AGENT_SYSTEM_MEMORY_RESERVE=$spec is no size (e.g. 512Mi), using 512Mi"
    reserve=$((512 << 20))
  fi
  if [ -n "$limit" ] && ((limit > 2 * reserve)); then
    echo $((limit - reserve)) > "$cg/tasks/memory.max"
  fi
  # delegation: the agent creates a cgroup per task below tasks/ and moves its own processes there
  # from system/ (needs the common parent's cgroup.procs). Moving back into system/ stays root's.
  # A failed chown (not root) must not end the entrypoint (set -e).
  for f in "$cg/tasks" "$cg/tasks/cgroup.procs" "$cg/tasks/cgroup.subtree_control" "$cg/tasks/cgroup.threads" \
    "$cg/cgroup.procs"; do
    [ ! -e "$f" ] || chown 1000:1000 "$f" 2>/dev/null || :
  done
  export AGENT_TASK_CGROUPS="$cg/tasks"
  if [ -n "$limit" ] && ((limit > 2 * reserve)); then
    log "memory: tasks share $(mem_mib $((limit - reserve))) ($cg/tasks, limit $(mem_mib "$limit") - reserve $(mem_mib "$reserve")); on OOM the largest task is killed as a whole"
  else
    log "memory: task cgroups in $cg/tasks (no limit known, no reserve)"
  fi
}

memory_protect() {
  local p
  for p in 1 $$; do
    echo -900 > "$MEMORY_PROC/$p/oom_score_adj" 2>/dev/null \
      || { warn "memory: cannot lower oom_score_adj (no CAP_SYS_RESOURCE), the daemon is not protected"; return 0; }
  done
}

# moves the calling (sub)shell into tasks/<name> (as the agent; rootless dockerd)
memory_join() {
  local d=${AGENT_TASK_CGROUPS:-}/$1
  [ -n "${AGENT_TASK_CGROUPS:-}" ] && [ -w "$AGENT_TASK_CGROUPS/cgroup.procs" ] || return 0
  mkdir -p "$d" 2>/dev/null && echo "$BASHPID" > "$d/cgroup.procs" 2>/dev/null || :
}

memory_root_phase() {
  case "${AGENT_MEMORY_CONTAINMENT:-on}" in off | 0 | false | no) return 0 ;; esac
  memory_fit_guest
  memory_cgroups
  memory_protect
}
