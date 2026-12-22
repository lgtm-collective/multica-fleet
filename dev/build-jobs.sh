#!/usr/bin/env bash
# Prints how many parallel compile jobs a build may use now: the CPUs of this container (cgroup
# `cpu.max`, else `nproc`) minus what is already busy in it, measured over a short window (cgroup
# `cpu.stat`, else the 1-minute load average). Several agents share one machine; without this each
# build starts one rustc per core and they all slow each other down. Always at least 1.
#   FLEET_BUILD_JOBS_SAMPLE  sample window in seconds (default 0.5)
#   FLEET_BUILD_JOBS_MIN     lower bound (default 1)
set -euo pipefail

cg=/sys/fs/cgroup
sample=${FLEET_BUILD_JOBS_SAMPLE:-0.5}
min=${FLEET_BUILD_JOBS_MIN:-1}

# CPU limit in thousandths of a CPU
limit=$(( $(nproc) * 1000 ))
if [[ -r $cg/cpu.max ]]; then
  read -r quota period < "$cg/cpu.max"
  if [[ $quota != max && $period -gt 0 ]]; then
    q=$(( quota * 1000 / period ))
    (( q < limit )) && limit=$q
  fi
fi

usage_usec() { awk '$1 == "usage_usec" { print $2 }' "$cg/cpu.stat"; }

# busy CPU in thousandths
if [[ -r $cg/cpu.stat ]]; then
  t0=$(date +%s%N); u0=$(usage_usec)
  sleep "$sample"
  t1=$(date +%s%N); u1=$(usage_usec)
  busy=$(( (u1 - u0) * 1000 / ((t1 - t0) / 1000) ))
else
  busy=$(awk '{ printf "%d", $1 * 1000 }' /proc/loadavg)
fi

# free CPUs, rounded to the nearest whole CPU
jobs=$(( (limit - busy + 500) / 1000 ))
(( jobs < min )) && jobs=$min
echo "$jobs"
