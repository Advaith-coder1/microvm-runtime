#!/bin/sh
# Builds an uncompressed vmlinux for agent-microvm from a Linux source tree.
# Usage: kernel/build.sh /path/to/linux-src [jobs]
set -eu
SRC="${1:?usage: kernel/build.sh LINUX_SRC [JOBS]}"
JOBS="${2:-$(nproc)}"
HERE="$(cd "$(dirname "$0")" && pwd)"
cd "$SRC"
make tinyconfig
cat "$HERE/tinyconfig.fragment" >> .config
make olddefconfig
make -j"$JOBS" vmlinux
cp vmlinux "$HERE/vmlinux"
echo "built $HERE/vmlinux"
