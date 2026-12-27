//! agent-microvm CLI.
//!
//!   boot  [--demo | --kernel VMLINUX [--initrd F] [--cmdline S]] [--mem MiB] [--vsock-cid N]
//!   warm  --out DIR [--demo | --kernel VMLINUX ...] [--mem MiB]
//!   fork  --snapshot DIR [--count N] [--vsock-cid N]
//!   diff  DIR [DIR2]
//!
//! Argument parsing is hand-written to keep the dependency tree small.
#![allow(dead_code)]

mod boot;
mod devices;
mod error;
mod memory;
mod snapshot;
mod vmm;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use devices::{Devices, MMIO_SLOT_SIZE, MMIO_VIRTIO_BASE};
use devices::virtio_mmio::VirtioMmio;
use devices::virtio_vsock::VirtioVsock;
use error::{Error, Result};
use memory::GuestMemory;
use vmm::{Exit, VcpuState, Vm};

const MIB: usize = 1 << 20;
const DEFAULT_MEM_MIB: usize = 256;
const DEFAULT_CMDLINE: &str = "console=ttyS0 earlyprintk=serial,ttyS0 reboot=t panic=-1 noapic nokaslr";

const USAGE: &str = "\
usage:
  agent-microvm boot  [--demo | --kernel F [--initrd F] [--cmdline S]] [--mem MiB] [--vsock-cid N]
  agent-microvm warm  --out DIR [--demo | --kernel F ...] [--mem MiB]
  agent-microvm fork  --snapshot DIR [--count N] [--vsock-cid N]
  agent-microvm diff  DIR [DIR2]";

#[derive(Default)]
struct Opts {
    kernel: Option<PathBuf>,
    initrd: Option<PathBuf>,
    cmdline: Option<String>,
    mem_mib: Option<usize>,
    demo: bool,
    out: Option<PathBuf>,
    snapshot: Option<PathBuf>,
    count: Option<usize>,
    vsock_cid: Option<u64>,
    positional: Vec<String>,
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => ExitCode::from(code),
        Err(Error::Usage(msg)) => {
            eprintln!("agent-microvm: {msg}\n\n{USAGE}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("agent-microvm: {e}");
            ExitCode::from(1)
        }
    }
}

fn real_main() -> Result<u8> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = args.split_first() else {
        return Err(Error::Usage("missing command".into()));
    };
    let opts = parse_opts(rest)?;
    match cmd.as_str() {
        "boot" => cmd_boot(&opts),
        "warm" => cmd_warm(&opts),
        "fork" => cmd_fork(&opts),
        "diff" => cmd_diff(&opts),
        "help" | "-h" | "--help" => {
            println!("{USAGE}");
            Ok(0)
        }
        other => Err(Error::Usage(format!("unknown command '{other}'"))),
    }
}

fn parse_opts(args: &[String]) -> Result<Opts> {
    let mut o = Opts::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--kernel" => o.kernel = Some(next_val(&mut it, a)?.into()),
            "--initrd" => o.initrd = Some(next_val(&mut it, a)?.into()),
            "--cmdline" => o.cmdline = Some(next_val(&mut it, a)?),
            "--mem" => o.mem_mib = Some(parse_num(&next_val(&mut it, a)?, a)? as usize),
            "--out" => o.out = Some(next_val(&mut it, a)?.into()),
            "--snapshot" => o.snapshot = Some(next_val(&mut it, a)?.into()),
            "--count" => o.count = Some(parse_num(&next_val(&mut it, a)?, a)? as usize),
            "--vsock-cid" => o.vsock_cid = Some(parse_num(&next_val(&mut it, a)?, a)?),
            "--demo" => o.demo = true,
            s if s.starts_with("--") => return Err(Error::Usage(format!("unknown option '{s}'"))),
            _ => o.positional.push(a.clone()),
        }
    }
    Ok(o)
}

fn next_val(it: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<String> {
    it.next().cloned().ok_or_else(|| Error::Usage(format!("{flag} needs a value")))
}

fn parse_num(s: &str, flag: &str) -> Result<u64> {
    s.parse::<u64>().map_err(|_| Error::Usage(format!("{flag} expects a number, got '{s}'")))
}

fn default_devices(vsock_cid: Option<u64>) -> Result<Devices> {
    let mut d = Devices::new(Box::new(io::stdout()));
    if let Some(cid) = vsock_cid {
        d.add_mmio(MMIO_VIRTIO_BASE, MMIO_SLOT_SIZE, Box::new(VirtioMmio::new(VirtioVsock::new(cid))))?;
    }
    Ok(d)
}

/// Loads either the Linux kernel (with optional initrd) or the built-in real-mode demo.
fn load_guest(mem: &mut GuestMemory, o: &Opts) -> Result<VcpuState> {
    match &o.kernel {
        Some(path) => {
            let kernel = fs::read(path)?;
            let initrd = match &o.initrd {
                Some(p) => Some(fs::read(p)?),
                None => None,
            };
            let cfg = boot::LinuxConfig {
                kernel,
                initrd,
                cmdline: o.cmdline.clone().unwrap_or_else(|| DEFAULT_CMDLINE.to_string()),
            };
            boot::linux64(mem, &cfg)
        }
        None => {
            if o.initrd.is_some() || o.cmdline.is_some() {
                return Err(Error::Usage("--initrd and --cmdline require --kernel".into()));
            }
            boot::real_mode(mem, &boot::demo_program(), boot::REAL_MODE_LOAD)
        }
    }
}

fn mem_bytes(o: &Opts) -> usize {
    o.mem_mib.unwrap_or(DEFAULT_MEM_MIB) * MIB
}

/// Runs until HLT or a debug-exit write, returning the process exit code.
fn run_to_completion(vm: &mut Vm) -> Result<u8> {
    loop {
        match vm.run()? {
            Exit::Halt => {
                eprintln!("[host] guest halted (HLT)");
                return Ok(0);
            }
            Exit::DebugExit(code) => {
                eprintln!("[host] guest requested exit with code {code}");
                return Ok(code);
            }
            Exit::Snapshot => eprintln!("[host] snapshot port written; ignored in this mode (use warm)"),
        }
    }
}

fn cmd_boot(o: &Opts) -> Result<u8> {
    let mem = GuestMemory::anonymous(mem_bytes(o))?;
    let mut vm = Vm::new(mem, default_devices(o.vsock_cid)?, false)?;
    let state = load_guest(vm.memory_mut(), o)?;
    vm.set_state(&state)?;
    let t = Instant::now();
    let code = run_to_completion(&mut vm)?;
    eprintln!("[host] boot: guest ran for {} us", t.elapsed().as_micros());
    Ok(code)
}

fn cmd_warm(o: &Opts) -> Result<u8> {
    let out = o.out.clone().ok_or_else(|| Error::Usage("warm requires --out DIR".into()))?;
    let mem = GuestMemory::anonymous(mem_bytes(o))?;
    // Dirty logging is required so the snapshot records which pages the guest touched.
    let mut vm = Vm::new(mem, default_devices(o.vsock_cid)?, true)?;
    let state = load_guest(vm.memory_mut(), o)?;
    vm.set_state(&state)?;
    match vm.run()? {
        Exit::Snapshot => {}
        Exit::Halt => return Err(Error::Vmm("guest halted before reaching the snapshot point".into())),
        Exit::DebugExit(c) => {
            return Err(Error::Vmm(format!("guest exited with code {c} before reaching the snapshot point")))
        }
    }
    let t = Instant::now();
    let meta = snapshot::create(&out, &vm, if o.kernel.is_some() { "kernel" } else { "demo" })?;
    eprintln!(
        "[host] snapshot written to {}: {} MiB memory, {} dirty pages, {} zero pages, {} us",
        out.display(),
        meta.mem_bytes / MIB as u64,
        meta.dirty_pages,
        meta.zero_pages,
        t.elapsed().as_micros()
    );
    Ok(0)
}

fn cmd_fork(o: &Opts) -> Result<u8> {
    let dir = o.snapshot.clone().ok_or_else(|| Error::Usage("fork requires --snapshot DIR".into()))?;
    let count = o.count.unwrap_or(1).max(1);
    let mut code = 0u8;
    for i in 0..count {
        let t0 = Instant::now();
        let mem = GuestMemory::from_snapshot_file(&dir.join(snapshot::MEM_FILE))?;
        let mut vm = Vm::new(mem, default_devices(o.vsock_cid)?, false)?;
        let state = snapshot::read_vcpu(&dir.join(snapshot::VCPU_FILE))?;
        vm.set_state(&state)?;
        let restore_us = t0.elapsed().as_micros();
        let t1 = Instant::now();
        code = run_to_completion(&mut vm)?;
        eprintln!("[host] fork {i}: restore_us={restore_us} run_us={}", t1.elapsed().as_micros());
    }
    Ok(code)
}

fn cmd_diff(o: &Opts) -> Result<u8> {
    match o.positional.as_slice() {
        [dir] => {
            let dir = Path::new(dir);
            let meta = snapshot::Meta::read(dir)?;
            let dirty = snapshot::read_dirty(dir)?;
            let idx = memory::dirty_page_indices(&dirty);
            println!("snapshot: {}", dir.display());
            println!("memory: {} bytes, note: {}, created_unix: {}", meta.mem_bytes, meta.note, meta.created_unix);
            println!("dirty pages recorded: {}", idx.len());
            for p in idx.iter().take(256) {
                println!("  page {p:>8}  gpa {:#010x}", p * memory::PAGE_SIZE);
            }
            if idx.len() > 256 {
                println!("  ... {} more", idx.len() - 256);
            }
            Ok(0)
        }
        [a, b] => {
            let r = memory::diff_images(&Path::new(a).join(snapshot::MEM_FILE), &Path::new(b).join(snapshot::MEM_FILE))?;
            println!("sizes: {} vs {} bytes", r.size_a, r.size_b);
            println!("compared {} pages, {} differ", r.pages_compared, r.differing.len());
            for p in r.differing.iter().take(256) {
                println!("  page {p:>8}  gpa {:#010x}", p * memory::PAGE_SIZE);
            }
            Ok(if r.differing.is_empty() { 0 } else { 1 })
        }
        _ => Err(Error::Usage("diff takes one snapshot DIR (dirty pages) or two (memory diff)".into())),
    }
}
