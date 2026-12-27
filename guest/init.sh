#!/bin/sh
# Minimal PID 1 for agent-microvm guests. Busybox-static or musl-static binaries work.
# Packed into the initramfs as /init (see benchmarks/build_initramfs.sh).
# Mounts the basic pseudo filesystems, reports to the serial console, runs an optional
# workload from the kernel cmdline (agent.cmd=...), then powers off via the debug-exit port.

export PATH=/bin:/sbin:/usr/bin:/usr/sbin

mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
mount -t devtmpfs devtmpfs /dev 2>/dev/null || mknod -m 666 /dev/null c 1 3
mkdir -p /dev/pts && mount -t devpts devpts /dev/pts 2>/dev/null

echo "init: started at $(cat /proc/uptime 2>/dev/null | cut -d' ' -f1)s"

CMD=""
for arg in $(cat /proc/cmdline); do
    case "$arg" in
        agent.cmd=*) CMD="${arg#agent.cmd=}" ;;
    esac
done

if [ -n "$CMD" ]; then
    echo "init: running workload: $CMD"
    sh -c "$CMD"
    echo "init: workload exit status $?"
fi

echo "init: halting"
# Write to the debug-exit port (0x501) through /dev/port when available; otherwise fall back to poweroff.
if [ -e /dev/port ]; then
    printf '\000' | dd of=/dev/port bs=1 seek=$((0x501)) count=1 2>/dev/null
fi
poweroff -f 2>/dev/null
echo o > /proc/sysrq-trigger 2>/dev/null
exec sleep 1000000
