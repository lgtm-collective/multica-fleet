# shellcheck shell=bash
# multica-fleet additions to the entrypoint.

# Formatting guard for fleet_data_disk and fleet_docker_disk: prints `filesystem` or `blank` for the
# block device $1, or warns and fails when that cannot be told safely. Only `blank` is ever
# formatted. `blkid` exit 2 alone ("nothing found") is not enough: it is also what blkid returns
# when it cannot open or read the device, and a damaged superblock looks the same. So a blank device
# must also read back zeros in its first 4 KiB (primary ext4 superblock, partition tables, the
# start of most filesystems; LVM and CSI drivers zero at least that much of a new volume), and hold
# no ext4 backup superblock where the mkfs below puts the first one (block 32768 of 4 KiB): that
# catches an own disk whose primary superblock was wiped. An unreadable device, a probe error,
# several signatures or leftover bytes are never formatted.
fleet_disk_probe() {
  local dev=$1 rc=0
  blkid -p "$dev" >/dev/null 2>&1 || rc=$?
  case $rc in
    0) echo filesystem; return 0 ;;
    2) ;;
    *) warn "probing $dev failed (blkid exit $rc): not formatting it"; return 1 ;;
  esac
  rc=0
  cmp -s -n 4096 "$dev" /dev/zero || rc=$?
  case $rc in
    0) ;;
    1) warn "$dev has no known filesystem but is not blank (first 4 KiB not zero): not formatting it"
       return 1 ;;
    *) warn "reading $dev failed: not formatting it"; return 1 ;;
  esac
  if dumpe2fs -h -o superblock=32768 -o blocksize=4096 "$dev" >/dev/null 2>&1; then
    warn "$dev has a damaged ext4 filesystem (backup superblock found): not formatting it," \
      "repair it with e2fsck -b 32768"
    return 1
  fi
  echo blank
}

# Docker data on a block volume (overlay2 does not work on virtio-fs under Kata): format
# $FLEET_DOCKER_DEVICE as ext4 on first use (only when blank, see fleet_disk_probe) and mount it at
# $DIND_DATA_ROOT. Root phase only.
# Data volume in Block mode (FLEET_DATA_VOLUME_MODE=Block): the controller passes the raw device
# instead of mounting the PVC (under Kata a filesystem PVC goes through virtio-fs, ~100x slower per
# file operation). Format it as ext4 on first use (only when blank, see fleet_disk_probe), grow it
# after a volume expansion and mount it at /data inside the VM. Root phase, before the chown of
# /data and before fleet_docker_disk (Docker data defaults to /data/docker). Never fatal: without the
# device, or when it cannot be told blank, /data stays the image directory.
# Single-disk layout in Block mode (FLEET_HOME_ON_DATA): the same ext4 also holds /home/agent; its
# `home` directory is mounted there after /data is mounted. Kubernetes mounts profile files under
# /home/agent before the entrypoint runs, so those submounts are cloned into the data disk's home
# tree first and attached with a recursive bind: a plain bind mount over /home/agent would hide them.
# Root phase only.
fleet_data_disk() {
  local dev=${FLEET_DATA_DEVICE:-}
  [ -n "$dev" ] || return 0
  if [ ! -b "$dev" ]; then
    warn "FLEET_DATA_DEVICE=$dev is not a block device: /data is not persistent"
    return 0
  fi
  mkdir -p /data
  if mountpoint -q /data; then return 0; fi
  local state
  if ! state=$(fleet_disk_probe "$dev"); then
    warn "/data is not persistent"
    return 0
  fi
  if [ "$state" = blank ]; then
    log "formatting $dev (ext4) for /data"
    if ! mkfs.ext4 -q -L data -E lazy_itable_init=1,lazy_journal_init=1 "$dev"; then
      warn "formatting $dev failed: /data is not persistent"
      return 0
    fi
  fi
  # grow the filesystem if the volume was expanded
  e2fsck -p "$dev" >/dev/null 2>&1 || :
  resize2fs "$dev" >/dev/null 2>&1 || :
  if ! mount -o noatime "$dev" /data; then
    warn "mounting $dev at /data failed: /data is not persistent"
    return 0
  fi
  log "/data on $dev ($(df -h --output=size /data | tail -1 | tr -d ' '))"
}

fleet_home_on_data() {
  local dir=${FLEET_HOME_ON_DATA:-}
  [ -n "$dir" ] || return 0
  mkdir -p "$dir" /home/agent
  if mountpoint -q /home/agent; then return 0; fi
  # Kubelet already mounted profile files (and any other files) below /home/agent. Clone those
  # mounts into the data disk's home tree before overmounting it, so they stay visible through the
  # recursive bind below.
  local mnt rel target
  while IFS= read -r mnt; do
    [ -n "$mnt" ] || continue
    rel=${mnt#/home/agent/}
    target="$dir/$rel"
    if [ -d "$mnt" ]; then
      mkdir -p "$target" || { warn "could not create $target"; continue; }
    else
      mkdir -p "$(dirname "$target")" || { warn "could not create $(dirname "$target")"; continue; }
      [ -e "$target" ] || : > "$target"
    fi
    if ! mount --bind "$mnt" "$target"; then
      warn "could not preserve mount $mnt at $target"
    fi
  done < <(awk '$5 ~ /^\/home\/agent\// {print $5}' /proc/self/mountinfo | sort)
  if ! mount --rbind "$dir" /home/agent; then
    warn "bind-mounting $dir at /home/agent failed: home is not persistent"
    return 0
  fi
  log "home on $dir ($(df -h --output=size /home/agent | tail -1 | tr -d ' '))"
}

fleet_docker_disk() {
  local dev=${FLEET_DOCKER_DEVICE:-}
  [ -n "$dev" ] || return 0
  if [ "$DIND_MODE" = off ]; then return 0; fi
  if [ ! -b "$dev" ]; then
    warn "FLEET_DOCKER_DEVICE=$dev is not a block device: Docker data stays on /data"
    return 0
  fi
  mkdir -p "$DIND_DATA_ROOT"
  if mountpoint -q "$DIND_DATA_ROOT"; then return 0; fi
  local state
  if ! state=$(fleet_disk_probe "$dev"); then
    warn "Docker data stays on /data"
    return 0
  fi
  if [ "$state" = blank ]; then
    log "formatting $dev (ext4) for Docker data"
    mkfs.ext4 -q -L docker -E lazy_itable_init=1,lazy_journal_init=1 "$dev"
  fi
  # grow the filesystem if the volume was expanded
  e2fsck -p "$dev" >/dev/null 2>&1 || :
  resize2fs "$dev" >/dev/null 2>&1 || :
  mount -o noatime "$dev" "$DIND_DATA_ROOT"
  log "Docker data on $dev ($(df -h --output=size "$DIND_DATA_ROOT" | tail -1 | tr -d ' '))"
}

# Known agent CLIs of this image and the daemon variables that locate them. A MULTICA_*_PATH that
# points to a missing absolute path makes the daemon skip the CLI (no PATH fallback).
declare -A FLEET_CLI_VARS=(
  [claude]=MULTICA_CLAUDE_PATH
  [codex]=MULTICA_CODEX_PATH
  [pi]=MULTICA_PI_PATH
  [omp]=MULTICA_OMP_PATH
)

# Offer only the CLIs in $FLEET_MACHINE_CLIS (comma list) to the daemon; empty: all.
fleet_select_clis() {
  local want=${FLEET_MACHINE_CLIS:-} cli
  [ -n "$want" ] || return 0
  for cli in "${!FLEET_CLI_VARS[@]}"; do
    case ",${want// /}," in
      *",$cli,"*) ;;
      *) export "${FLEET_CLI_VARS[$cli]}=/nonexistent/fleet-disabled/$cli" ;;
    esac
  done
  log "CLIs offered to the daemon: $want"
}

# Sync the mounted account profiles into the runner home (shared subscription login files and the
# generated Pi/OMP models.json) once before the daemon starts; fleet-agent repeats it every 5 s while
# the machine runs, since the Secret can change (FLEET_AGENT_PROFILE_SYNC_SECONDS).
fleet_sync_profiles() {
  command -v fleet-agent >/dev/null || return 0
  fleet-agent sync-profiles || warn "profile sync failed"
}

# fleet-agent (status, drain, disk usage, terminal, file upload for the portal and controller) next to the daemon, as the
# agent user; restarted when it exits. Needs the machine token in $FLEET_AGENT_TOKEN_FILE.
fleet_start_agent() {
  : "${FLEET_AGENT_TOKEN_FILE:=/etc/fleet-agent/token}"
  if ! command -v fleet-agent >/dev/null || [ ! -r "$FLEET_AGENT_TOKEN_FILE" ]; then
    warn "fleet-agent not started (binary or $FLEET_AGENT_TOKEN_FILE missing)"
    return 0
  fi
  export FLEET_AGENT_TOKEN_FILE
  (
    while :; do
      fleet-agent || warn "fleet-agent exited ($?), restarting in 5 s"
      sleep 5
    done
  ) &
}

# Without a terminal on stderr the daemon logs only to $HOME/.multica/daemon.log (rotated) and raw
# crash output to daemon.err.log; follow both into the container output so `kubectl logs` shows
# registration, tasks and errors. `tail -F` survives rotation; -n 0 skips lines of earlier runs.
fleet_daemon_log_to_stdout() {
  local dir="$HOME/.multica"
  mkdir -p "$dir"
  touch "$dir/daemon.log" "$dir/daemon.err.log"
  tail -q -F -n 0 "$dir/daemon.log" "$dir/daemon.err.log" 2>/dev/null &
}
