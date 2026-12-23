#!/usr/bin/env bash
# Formatting guard of the data/Docker disks (fleet_disk_probe in fleet.sh) on image files instead of
# block devices; run by smoke.sh, also runs outside the image (needs blkid, cmp, mkfs.ext4,
# dumpe2fs): LIB=rootfs/usr/local/lib/multica-agent-runtime tests/data-disk.sh
set -euo pipefail
trap 'echo "FAIL: data-disk.sh line $LINENO: $BASH_COMMAND" >&2' ERR
fail() { echo "FAIL: $*" >&2; exit 1; }

LIB=$(readlink -f "${LIB:-/usr/local/lib/multica-agent-runtime}")
# shellcheck source=SCRIPTDIR/../rootfs/usr/local/lib/multica-agent-runtime/common.sh
. "$LIB/common.sh"
# shellcheck source=SCRIPTDIR/../rootfs/usr/local/lib/multica-agent-runtime/fleet.sh
. "$LIB/fleet.sh"
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT

# expect <state|refuse> <image>
expect() {
  local want=$1 img=$2 got
  got=$(fleet_disk_probe "$img" 2>"$T/err") || got=refuse
  [ "$got" = "$want" ] || fail "$(basename "$img"): $got, want $want ($(cat "$T/err"))"
  echo "ok $(basename "$img"): $got"
}
mkext4() { truncate -s 256M "$1"; mkfs.ext4 -q -F -L data -E lazy_itable_init=1,lazy_journal_init=1 "$1"; }

truncate -s 256M "$T/blank"
expect blank "$T/blank"

mkext4 "$T/ext4"
expect filesystem "$T/ext4"

# no known signature but data in the first 4 KiB
truncate -s 256M "$T/garbage"
printf 'not a filesystem' | dd of="$T/garbage" bs=1 seek=2000 conv=notrunc status=none
expect refuse "$T/garbage"

# ext4 whose primary superblock was wiped: only the backup superblock is left
mkext4 "$T/wiped"
dd if=/dev/zero of="$T/wiped" bs=4096 count=1 conv=notrunc status=none
expect refuse "$T/wiped"

# read errors: blkid reports them as "nothing found" (exit 2), so they must not look blank
expect refuse "$T/missing"
if [ "$(id -u)" != 0 ]; then
  mkext4 "$T/unreadable"
  chmod 000 "$T/unreadable"
  expect refuse "$T/unreadable"
fi
echo "data disk tests passed"
