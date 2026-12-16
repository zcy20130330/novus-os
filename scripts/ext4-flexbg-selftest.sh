#!/usr/bin/env bash
# ext4 FLEX_BG per-group bitmap test. No mkfs: the 136 MiB two-group volume is
# built by the driver's own formatter and FLEX_BG/metadata_csum are flipped on
# in place (see scripts/ext4-flexbg-selftest.c), so this runs on any host with
# a C compiler.
set -u

CC="${CC:-cc}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/build/tests"
mkdir -p "$OUT"

"$CC" -DNOVUS_HOSTED_BUILD=1 -I"$ROOT/arch/x86_64/include" -I"$ROOT/kernel" -I"$ROOT/fs/ext4" \
      -O1 -ffreestanding -fno-builtin -Wall -Wextra -Werror \
      -DCONFIG_BIOS_BOOT=0 \
      "$ROOT/scripts/ext4-flexbg-selftest.c" \
      "$ROOT/fs/ext4/volume.c" "$ROOT/fs/ext4/alloc.c" "$ROOT/fs/ext4/format.c" \
      "$ROOT/fs/ext4/mount.c" "$ROOT/fs/ext4/inode.c" \
      "$ROOT/fs/ext4/dir.c" "$ROOT/fs/ext4/csum.c" \
      -o "$OUT/ext4-flexbg-selftest" || exit 1

if "$OUT/ext4-flexbg-selftest" >"$OUT/flexbg.log" 2>&1; then
  echo "ext4 flexbg: $(tail -1 "$OUT/flexbg.log")"
else
  echo "ext4 flexbg: failed"
  grep -E 'FAIL|panic' "$OUT/flexbg.log" | head -12
  exit 1
fi