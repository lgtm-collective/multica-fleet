#!/usr/bin/env bash
# memory.sh on fake sysfs/cgroup/proc trees (plain files); runs outside the image:
# LIB=rootfs/usr/local/lib/multica-agent-runtime tests/memory.sh
set -euo pipefail
trap 'echo "FAIL: memory.sh line $LINENO: $BASH_COMMAND" >&2' ERR
fail() { echo "FAIL: $*" >&2; exit 1; }

LIB=$(readlink -f "${LIB:-/usr/local/lib/multica-agent-runtime}")
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
export MEMORY_CGROUP_ROOT=$T/cg MEMORY_SYSFS=$T/mem MEMORY_PROC=$T/proc
# shellcheck source=SCRIPTDIR/../rootfs/usr/local/lib/multica-agent-runtime/common.sh
. "$LIB/common.sh"
# shellcheck source=SCRIPTDIR/../rootfs/usr/local/lib/multica-agent-runtime/memory.sh
. "$LIB/memory.sh"

[ "$(mem_bytes 768Mi)" = $((768 << 20)) ] || fail "mem_bytes 768Mi"
[ "$(mem_bytes 2G)" = 2000000000 ] || fail "mem_bytes 2G"
! mem_bytes 1.5Gi >/dev/null || fail "mem_bytes 1.5Gi accepted"

# guest: 16 blocks of 1 GiB online (2 GiB default_memory + 14 GiB limit), limit 14 GiB
mkdir -p "$T/cg" "$T/mem" "$T/proc/1" "$T/proc/$$"
printf '%x\n' $((1 << 30)) > "$T/mem/block_size_bytes"
for i in $(seq 0 15); do mkdir "$T/mem/memory$i"; echo online > "$T/mem/memory$i/state"; done
echo $((14 << 30)) > "$T/cg/memory.max"

FLEET_KATA_VM='' memory_fit_guest 2>/dev/null
[ "$(grep -lx offline "$T"/mem/memory*/state | wc -l)" = 0 ] || fail "offlined outside Kata"

FLEET_KATA_VM=1 memory_fit_guest 2>"$T/log"
# 14 GiB + 768 MiB headroom: 15 blocks stay, the highest goes offline
[ "$(cat "$T/mem/memory15/state")" = offline ] || fail "memory15 not offline: $(cat "$T/log")"
[ "$(grep -lx offline "$T"/mem/memory*/state | wc -l)" = 1 ] || fail "more than one block offline"
grep -q '1 guest RAM block(s) offline' "$T/log" || fail "log: $(cat "$T/log")"
# again (container restart in the same VM): nothing more
FLEET_KATA_VM=1 memory_fit_guest 2>/dev/null
[ "$(grep -lx offline "$T"/mem/memory*/state | wc -l)" = 1 ] || fail "second run offlined more"
echo "ok guest fit"

# cgroups: everything into system/, tasks/ gets limit - reserve
echo "memory cpu pids" > "$T/cg/cgroup.controllers"
: > "$T/cg/cgroup.subtree_control"
printf '1\n%s\n' $$ > "$T/cg/cgroup.procs"
mkdir -p "$T/cg/system" "$T/cg/tasks"
echo "memory cpu pids" > "$T/cg/tasks/cgroup.controllers"
: > "$T/cg/tasks/cgroup.subtree_control"
memory_cgroups 2>"$T/log"
[ "$(cat "$T/cg/tasks/memory.max")" = $(((14 << 30) - (512 << 20))) ] || fail "tasks/memory.max"
grep -qw memory "$T/cg/tasks/cgroup.subtree_control" || fail "memory not delegated"
[ "$(cat "$T/cg/system/cgroup.procs")" = $'1\n'"$$" ] || fail "procs not in system/"
[ "$AGENT_TASK_CGROUPS" = "$T/cg/tasks" ] || fail "AGENT_TASK_CGROUPS"
echo "ok cgroups"

# no memory limit ("max"): no tasks/memory.max, no exit under set -e
echo max > "$T/cg/memory.max"
rm -f "$T/cg/tasks/memory.max"
FLEET_KATA_VM=1 memory_fit_guest 2>/dev/null
memory_cgroups 2>"$T/log"
[ ! -e "$T/cg/tasks/memory.max" ] || fail "tasks/memory.max without limit"
grep -q 'no limit known' "$T/log" || fail "log: $(cat "$T/log")"
echo "ok unlimited"

# not root: chown of the delegated files fails, memory_cgroups still finishes
mkdir -p "$T/bin"
printf '#!/bin/sh\nexit 1\n' > "$T/bin/chown"
chmod +x "$T/bin/chown"
PATH="$T/bin:$PATH" memory_cgroups 2>/dev/null
echo "ok chown fails"

memory_protect 2>/dev/null
[ "$(cat "$T/proc/1/oom_score_adj")" = -900 ] || fail "oom_score_adj of pid 1"
echo "ok oom_score_adj"
