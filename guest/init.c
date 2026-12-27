/*
 * Optional static PID 1 for agent-microvm guests (musl-compatible, no libc-specific calls
 * beyond POSIX + Linux mount/reboot). Build: musl-gcc -static -O2 -o init init.c
 * Prints a banner, runs agent.cmd= from the kernel command line if present, then halts via
 * the debug-exit port 0x501 (needs CAP_SYS_RAWIO; PID 1 in a microVM has it) and falls back
 * to reboot(RB_POWER_OFF).
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/io.h>

static void mount_basics(void) {
    mount("proc", "/proc", "proc", 0, NULL);
    mount("sysfs", "/sys", "sysfs", 0, NULL);
    mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);
}

static char *find_cmd(void) {
    static char buf[2048];
    int fd = open("/proc/cmdline", O_RDONLY);
    if (fd < 0) return NULL;
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) return NULL;
    buf[n] = 0;
    char *p = strstr(buf, "agent.cmd=");
    if (!p) return NULL;
    p += strlen("agent.cmd=");
    char *end = strchr(p, ' ');
    if (end) *end = 0;
    return p;
}

int main(void) {
    mount_basics();
    printf("init: pid 1 up\n");
    fflush(stdout);

    char *cmd = find_cmd();
    if (cmd) {
        printf("init: running %s\n", cmd);
        fflush(stdout);
        int rc = system(cmd);
        printf("init: workload rc=%d\n", rc);
        fflush(stdout);
    }

    printf("init: halting\n");
    fflush(stdout);
    sync();
    if (iopl(3) == 0) {
        outb(0, 0x501); /* debug-exit port: guest exit code 0 */
    }
    reboot(RB_POWER_OFF);
    for (;;) pause();
    return 0;
}
