#!/bin/sh
# Packs guest/init.sh (or a static init binary) plus a busybox-static userland into an initramfs.
# Usage: benchmarks/build_initramfs.sh OUT.cpio.gz [BUSYBOX_STATIC_PATH]
set -eu
OUT="${1:?usage: build_initramfs.sh OUT.cpio.gz [busybox]}"
BB="${2:-$(command -v busybox || true)}"
HERE="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="$(mktemp -d)"
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT/bin" "$ROOT/sbin" "$ROOT/proc" "$ROOT/sys" "$ROOT/dev" "$ROOT/tmp"
if [ -n "$BB" ] && [ -x "$BB" ]; then
    cp "$BB" "$ROOT/bin/busybox"
    for app in sh sleep dd mount poweroff cat echo; do
        ln -s busybox "$ROOT/bin/$app"
    done
else
    echo "warning: no busybox given; the init script will have no userland" >&2
fi
cp "$HERE/guest/init.sh" "$ROOT/init"
chmod 755 "$ROOT/init"
(cd "$ROOT" && find . | cpio -o -H newc --quiet | gzip -9) > "$OUT"
echo "wrote $OUT ($(wc -c < "$OUT") bytes)"
