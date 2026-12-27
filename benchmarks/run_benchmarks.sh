#!/bin/sh
# Boot and fork latency benchmark for agent-microvm.
# Requires: a built binary (cargo build --release), a vmlinux, and an initramfs.
# Usage: benchmarks/run_benchmarks.sh VMLINUX INITRAMFS [ITERATIONS]
# Writes raw timings to benchmarks/results/<timestamp>.csv
set -eu
KERNEL="${1:?usage: run_benchmarks.sh VMLINUX INITRAMFS [N]}"
INITRD="${2:?usage: run_benchmarks.sh VMLINUX INITRAMFS [N]}"
N="${3:-20}"
HERE="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$HERE/target/release/agent-microvm"
OUTDIR="$HERE/benchmarks/results"
mkdir -p "$OUTDIR"
CSV="$OUTDIR/$(date -u +%Y%m%dT%H%M%SZ).csv"
echo "iteration,boot_wall_ms,snapshot_ms,fork_restore_us,fork_run_us" > "$CSV"

SNAP="$(mktemp -d)"
trap 'rm -rf "$SNAP"' EXIT

for i in $(seq 1 "$N"); do
    t0=$(date +%s%N)
    "$BIN" boot --kernel "$KERNEL" --initrd "$INITRD" --cmdline "console=ttyS0 reboot=t panic=-1 noapic nokaslr agent.cmd=true" >/dev/null 2>"$SNAP/boot.log" || true
    t1=$(date +%s%N)
    rm -rf "$SNAP/s"
    t2=$(date +%s%N)
    "$BIN" warm --out "$SNAP/s" --kernel "$KERNEL" --initrd "$INITRD" >/dev/null 2>"$SNAP/warm.log" || true
    t3=$(date +%s%N)
    fork_line=$("$BIN" fork --snapshot "$SNAP/s" 2>&1 >/dev/null | grep 'fork 0:' || true)
    restore=$(echo "$fork_line" | sed -n 's/.*restore_us=\([0-9]*\).*/\1/p')
    run=$(echo "$fork_line" | sed -n 's/.*run_us=\([0-9]*\).*/\1/p')
    echo "$i,$(( (t1 - t0) / 1000000 )),$(( (t3 - t2) / 1000000 )),${restore:-},${run:-}" >> "$CSV"
done
echo "results: $CSV"
