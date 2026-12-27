# agent-microvm

A minimal KVM micro-VM runtime in Rust. It boots a real-mode demo or an uncompressed x86-64
Linux kernel, snapshots a paused VM, and forks copy-on-write children from that snapshot.

Status: the source is complete but has not been compiled or run in the environment where it
was written. That environment had no Rust toolchain and no /dev/kvm. Run `cargo build` and
the test suite first on a Linux x86-64 host with KVM.

## Commands

    agent-microvm boot  [--demo | --kernel F [--initrd F] [--cmdline S]] [--mem MiB] [--vsock-cid N]
    agent-microvm warm  --out DIR [--demo | --kernel F ...] [--mem MiB]
    agent-microvm fork  --snapshot DIR [--count N] [--vsock-cid N]
    agent-microvm diff  DIR            # list dirty pages recorded at snapshot time
    agent-microvm diff  DIR_A DIR_B    # compare two memory images page by page

Defaults: 256 MiB of guest RAM. The default kernel command line is
`console=ttyS0 earlyprintk=serial,ttyS0 reboot=t panic=-1 noapic nokaslr`.

## Quick start (demo, no kernel needed)

    cargo build --release
    ./target/release/agent-microvm boot --demo
    # prints "warm" then "fork" from the guest over COM1, then halts

## Modules

- src/main.rs: CLI. Hand-written argument parsing, so there are no CLI dependencies. Dispatches
  to the four commands and maps errors to exit codes (2 for usage, 1 for runtime).
- src/vmm.rs: `Vm` owns the Kvm, VmFd, VcpuFd, guest memory, and device bus. It sets the TSS
  and identity-map addresses, registers memory, sets CPUID, and runs the exit loop. Exits:
  IoIn/IoOut and MMIO go to the device bus, HLT becomes `Exit::Halt`, the snapshot port becomes
  `Exit::Snapshot`, and the debug-exit port becomes `Exit::DebugExit(code)`. Dirty logging is
  enabled only for `warm`.
- src/memory.rs: `GuestMemory` is either an anonymous mapping (MAP_NORESERVE) or a MAP_PRIVATE
  view of a snapshot file. It also has madvise helpers: `prefetch()` uses MADV_WILLNEED and
  `populate_write()` uses MADV_POPULATE_WRITE (value 23, Linux 5.14+). Other helpers: writing
  a sparse image (zero pages become holes), counting and listing dirty bits from
  KVM_GET_DIRTY_LOG, and streaming page-by-page diff of two images. `userfaultfd::UffdPager`
  is a placeholder that returns Unsupported.
- src/boot.rs: two boot modes.
  - `real_mode` loads raw 16-bit code at 0x1000 and sets CS base 0.
  - `linux64` parses a vmlinux ELF64 (PT_LOAD segments at physical addresses at or above 1 MiB).
    It writes the command line at 0x20000, boot_params (zero page) at 0x7000 with e820 and
    optional initrd (placed at the top of RAM, 2 MiB aligned), a 3-entry GDT at 0x500, and
    PML4/PDPT/PD at 0x9000-0xbfff covering the first 1 GiB identity and at the high-half base
    0xffffffff80000000. It starts in 64-bit long mode with RSI = zero page and RIP = ELF entry.
  - bzImage is rejected. Pass an uncompressed vmlinux.
- src/snapshot.rs: snapshot directory format. `mem.bin` is the full memory image (sparse).
  `vcpu.bin` holds the regs and sregs as raw structs with a magic and size header, so a build
  with a different KVM ABI refuses to load it. `dirty.bin` is the dirty bitmap at snapshot time.
  `meta.txt` holds key=value metadata.
- src/devices/mod.rs: device bus for port I/O and MMIO. Built-in ports are COM1 (0x3f8-0x3ff),
  snapshot trigger 0x510, and debug exit 0x501. Unclaimed reads return 0xff.
- src/devices/serial.rs: 8250/16550-compatible UART. THR/RBR, IER, LCR with DLAB divisor,
  LSR (THRE/TEMT, and DR when input is queued), and MSR. Interrupts are not delivered.
- src/devices/virtio_mmio.rs: virtio-MMIO v2 transport skeleton. It implements the magic,
  version, device, and vendor registers, features with VERSION_1, queue selection, status
  handshake with reset, and interrupt ack. Virtqueue processing is not implemented. Device
  models implement the `VirtioDevice` trait.
- src/devices/virtio_vsock.rs: virtio-vsock device model (id 19). It has the 44-byte packet
  header codec with a round-trip test, CID validation (0-2 reserved), ephemeral ports, an
  in-process connection buffer, and the config space carrying guest_cid. Virtqueue data
  movement is not implemented.
- src/error.rs: `Error` enum (Io, Kvm, Vmm, Boot, Snapshot, Unsupported, Usage).

## How fork works

1. `warm` boots the guest with dirty logging enabled on memory slot 0.
2. The guest does its setup (the demo writes "warm", then dirties a page). It then writes 1 to
   port 0x510. The VMM returns `Exit::Snapshot` with the vCPU paused just after the OUT.
3. `warm` reads the vCPU registers and sregs, calls KVM_GET_DIRTY_LOG, and writes memory,
   vCPU state, and the bitmap to the snapshot directory.
4. `fork` maps `mem.bin` with MAP_PRIVATE. Pages are shared with the page cache until written.
   The first write to a page causes a kernel copy-on-write fault that creates a private anonymous
   copy. The snapshot file is never modified.
5. `fork` creates a new VM, registers the private mapping, restores the vCPU state, and runs.
   It prints restore and run times in microseconds to stderr for each child.
   `--count N` repeats this N times sequentially.

Current limits: device state is not captured in snapshots, so the serial UART and virtio
transports reset on fork. The restore path is sequential, not parallel. Use
`MADV_POPULATE_WRITE` (through `GuestMemory::populate_write`) or `prefetch` to tune it.

## Testing

Unit tests run without KVM:

    cargo test

They cover the ELF parser, boot-state construction, the e820 and zero-page layout, the dirty
bitmap helpers, memory bounds checks, the serial UART, virtio-MMIO registers, and the vsock
header codec.

End-to-end tests need `/dev/kvm` (user in the `kvm` group, or nested virtualization):

    ./target/release/agent-microvm boot --demo
    ./target/release/agent-microvm warm --demo --out /tmp/snap
    ./target/release/agent-microvm fork --snapshot /tmp/snap --count 3
    ./target/release/agent-microvm diff /tmp/snap

Kernel path: build a kernel from `kernel/tinyconfig.fragment` (see `kernel/build.sh`), make an
initramfs with `benchmarks/build_initramfs.sh`, then run
`agent-microvm boot --kernel kernel/vmlinux --initrd guest/initrd.cpio.gz`.

## Guest files

- guest/init.sh: POSIX shell PID 1. It mounts /proc, /sys, and /dev, reads `agent.cmd=` from
  the kernel command line, runs it, writes 0 to port 0x501, then powers off.
- guest/init.c: optional static musl PID 1 with the same behaviour. Build with
  `musl-gcc -static -O2 -o init guest/init.c`.
- kernel/tinyconfig.fragment: documented kernel options for a small, fast-booting guest
  (serial console, paravirt clock, no ACPI, PCI, modules, or SMP, initramfs, virtio-MMIO and vsock).
- kernel/build.sh: applies the fragment on top of tinyconfig and builds vmlinux.

## Benchmarks

- benchmarks/run_benchmarks.sh VMLINUX INITRAMFS [N]: times boot, warm, and fork over N
  iterations and writes CSV to benchmarks/results/.
- benchmarks/compare_docker_firecracker.py: cold-start comparison against `docker run`,
  agent-microvm, and Firecracker (if `--firecracker-config` is given and the binary is on PATH).
  Writes raw samples and prints p50/p95 summaries.

Sub-50 ms boot is a target, not a measured result. Measure it on your hardware before relying on it.

## Requirements

- Linux x86-64 with KVM (kvm_intel or kvm_amd) and read/write access to /dev/kvm.
- Rust stable toolchain.
- For the kernel path: an uncompressed vmlinux built from the fragment, and an initramfs.
- For benchmarks: docker (optional), python3, and cpio and gzip.

## Roadmap

- Phase 2 completion: serial and virtio-MMIO device state in snapshots, interrupt delivery
  (PIC or IOAPIC), and a working virtqueue for vsock.
- Phase 3: userfaultfd-based lazy restore (replacing the placeholder), parallel fork, a host
  control API for spawn, snapshot, and destroy, and resource limits with cleanup on error.
