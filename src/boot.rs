//! Guest boot setup.
//!
//! Two modes:
//!  * real_mode: raw 16-bit code placed at a fixed address, used for the demo and tests.
//!  * linux64: uncompressed x86-64 ELF (vmlinux) loaded at its physical addresses, with the
//!    Linux 64-bit boot protocol (zero page / boot_params at 0x7000, e820 map, cmdline at 0x20000,
//!    optional initrd placed at the top of RAM), a minimal GDT at 0x500, and identity plus
//!    high-half page tables (first 1 GiB, 2 MiB pages) at 0x9000-0xbfff.
//!
//! Memory layout below 1 MiB:
//!   0x0500  GDT (3 entries)
//!   0x1000  real-mode demo code
//!   0x6ff0  initial stack top (long mode)
//!   0x7000  zero page (boot_params)
//!   0x9000  PML4, 0xa000 PDPT, 0xb000 PD
//!   0x20000 kernel command line
//! Kernel segments load at their ELF p_paddr (must be >= 1 MiB).

use kvm_bindings::{kvm_dtable, kvm_regs, kvm_segment, kvm_sregs};

use crate::error::{Error, Result};
use crate::memory::GuestMemory;
use crate::vmm::VcpuState;

pub const REAL_MODE_LOAD: u64 = 0x1000;
pub const GDT_ADDR: u64 = 0x500;
pub const ZERO_PAGE_ADDR: u64 = 0x7000;
pub const BOOT_STACK_TOP: u64 = 0x6ff0;
pub const CMDLINE_ADDR: u64 = 0x2_0000;
pub const CMDLINE_MAX: usize = 2048;
pub const PML4_ADDR: u64 = 0x9000;
pub const PDPT_ADDR: u64 = 0xa000;
pub const PD_ADDR: u64 = 0xb000;
pub const KERNEL_MIN_ADDR: u64 = 0x10_0000;
pub const KERNEL_HIGH_BASE: u64 = 0xffff_ffff_8000_0000;
/// Early page tables map this much memory at identity and at the kernel high-half base.
pub const MAPPED_LIMIT: u64 = 1 << 30;

const HUGE_PAGE: u64 = 0x20_0000;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;

const BOOT_CS: u16 = 0x08;
const BOOT_DS: u16 = 0x10;
const CR0_PE: u64 = 1 << 0;
const CR0_ET: u64 = 1 << 4;
const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

const ZP_E820_ENTRIES: usize = 0x1e8;
const ZP_HDR_MAGIC: usize = 0x202;
const ZP_HDR_VERSION: usize = 0x206;
const ZP_TYPE_OF_LOADER: usize = 0x210;
const ZP_LOADFLAGS: usize = 0x211;
const ZP_RAMDISK_IMAGE: usize = 0x218;
const ZP_RAMDISK_SIZE: usize = 0x21c;
const ZP_CMD_LINE_PTR: usize = 0x228;
const ZP_CMDLINE_SIZE: usize = 0x238;
const ZP_E820_TABLE: usize = 0x2d0;
const SETUP_HEADER_MAGIC: u32 = 0x5372_6448; // "HdrS"
const PROTOCOL_VERSION: u16 = 0x020f;
const LOADFLAG_LOADED_HIGH: u8 = 0x01;
const LOADFLAG_CAN_USE_HEAP: u8 = 0x80;
const LOADER_TYPE_UNDEFINED: u8 = 0xff;
const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;

pub struct LinuxConfig {
    /// Raw bytes of an uncompressed x86-64 ELF vmlinux.
    pub kernel: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfSegment {
    pub paddr: u64,
    pub offset: usize,
    pub filesz: usize,
    pub memsz: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfImage {
    pub entry: u64,
    pub segments: Vec<ElfSegment>,
}

/// Parses a little-endian ELF64 x86-64 executable and returns its PT_LOAD segments.
pub fn parse_elf64(b: &[u8]) -> Result<ElfImage> {
    if b.len() < ELF64_EHDR_SIZE || &b[0..4] != b"\x7fELF" {
        return Err(Error::Boot("kernel is not an ELF file".into()));
    }
    if b[4] != 2 {
        return Err(Error::Boot("kernel is not ELF64 (bzImage is not supported; pass vmlinux)".into()));
    }
    if b[5] != 1 {
        return Err(Error::Boot("kernel ELF is not little-endian".into()));
    }
    if u16_at(b, 18)? != EM_X86_64 {
        return Err(Error::Boot("kernel ELF is not x86-64".into()));
    }
    let entry = u64_at(b, 24)?;
    let phoff = u64_at(b, 32)? as usize;
    let phentsize = u16_at(b, 54)? as usize;
    let phnum = u16_at(b, 56)? as usize;
    if phentsize < ELF64_PHDR_SIZE {
        return Err(Error::Boot(format!("bad program header size {phentsize}")));
    }
    let mut segments = Vec::new();
    for i in 0..phnum {
        let base = phoff
            .checked_add(i * phentsize)
            .ok_or_else(|| Error::Boot("program header offset overflow".into()))?;
        if u32_at(b, base)? != PT_LOAD {
            continue;
        }
        let offset = u64_at(b, base + 8)? as usize;
        let paddr = u64_at(b, base + 24)?;
        let filesz = u64_at(b, base + 32)? as usize;
        let memsz = u64_at(b, base + 40)? as usize;
        if offset.checked_add(filesz).map_or(true, |e| e > b.len()) {
            return Err(Error::Boot("PT_LOAD segment extends past end of file".into()));
        }
        if memsz < filesz {
            return Err(Error::Boot("PT_LOAD memsz smaller than filesz".into()));
        }
        segments.push(ElfSegment { paddr, offset, filesz, memsz });
    }
    if segments.is_empty() {
        return Err(Error::Boot("ELF has no PT_LOAD segments".into()));
    }
    Ok(ElfImage { entry, segments })
}

/// Loads a vmlinux and prepares the vCPU state for 64-bit entry. Returns the state to apply.
pub fn linux64(mem: &mut GuestMemory, cfg: &LinuxConfig) -> Result<VcpuState> {
    let elf = parse_elf64(&cfg.kernel)?;
    let mem_len = mem.len() as u64;
    if mem_len <= KERNEL_MIN_ADDR {
        return Err(Error::Boot("guest memory must be larger than 1 MiB".into()));
    }

    let mut kernel_end = 0u64;
    for seg in &elf.segments {
        let end = seg
            .paddr
            .checked_add(seg.memsz as u64)
            .ok_or_else(|| Error::Boot("kernel segment address overflow".into()))?;
        if seg.paddr < KERNEL_MIN_ADDR {
            return Err(Error::Boot(format!("kernel segment at {:#x} is below 1 MiB", seg.paddr)));
        }
        if end > MAPPED_LIMIT || end > mem_len {
            return Err(Error::Boot(format!("kernel segment ending at {end:#x} does not fit")));
        }
        mem.write_at(seg.paddr, &cfg.kernel[seg.offset..seg.offset + seg.filesz])?;
        mem.zero_at(seg.paddr + seg.filesz as u64, seg.memsz - seg.filesz)?;
        kernel_end = kernel_end.max(end);
    }

    if cfg.cmdline.len() >= CMDLINE_MAX {
        return Err(Error::Boot(format!("kernel command line exceeds {CMDLINE_MAX} bytes")));
    }
    let mut cmd = cfg.cmdline.as_bytes().to_vec();
    cmd.push(0);
    mem.write_at(CMDLINE_ADDR, &cmd)?;

    let ramdisk = match &cfg.initrd {
        None => None,
        Some(img) => {
            let size = img.len() as u64;
            let top = mem_len.min(MAPPED_LIMIT);
            let addr = top
                .checked_sub(size)
                .map(|a| a & !(HUGE_PAGE - 1))
                .ok_or_else(|| Error::Boot("initrd larger than guest memory".into()))?;
            if addr < kernel_end {
                return Err(Error::Boot("initrd would overlap the kernel; increase --mem".into()));
            }
            if addr > u32::MAX as u64 {
                return Err(Error::Boot("initrd address above 4 GiB is not supported by the boot protocol".into()));
            }
            mem.write_at(addr, img)?;
            Some((addr, size))
        }
    };

    write_zero_page(mem, cfg.cmdline.len() as u64, ramdisk)?;
    write_page_tables(mem)?;
    let gdt: [u64; 3] = [0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff];
    let gdt_bytes: Vec<u8> = gdt.iter().flat_map(|e| e.to_le_bytes()).collect();
    mem.write_at(GDT_ADDR, &gdt_bytes)?;

    let entry = entry_point(elf.entry, mem_len)?;

    let mut sregs = kvm_sregs::default();
    sregs.cs = long_seg(BOOT_CS, 0xb, true);
    sregs.ds = long_seg(BOOT_DS, 3, false);
    sregs.es = long_seg(BOOT_DS, 3, false);
    sregs.fs = long_seg(BOOT_DS, 3, false);
    sregs.gs = long_seg(BOOT_DS, 3, false);
    sregs.ss = long_seg(BOOT_DS, 3, false);
    sregs.tr = kvm_segment { base: 0, limit: 0xffff, selector: 0, type_: 0xb, present: 1, s: 0, ..Default::default() };
    sregs.gdt = kvm_dtable { base: GDT_ADDR, limit: (gdt_bytes.len() - 1) as u16, ..Default::default() };
    sregs.cr0 = CR0_PE | CR0_ET | CR0_PG;
    sregs.cr3 = PML4_ADDR;
    sregs.cr4 = CR4_PAE;
    sregs.efer = EFER_LME | EFER_LMA;

    let regs = kvm_regs {
        rip: entry,
        rsi: ZERO_PAGE_ADDR,
        rsp: BOOT_STACK_TOP,
        rflags: 0x2,
        ..Default::default()
    };
    Ok(VcpuState { regs, sregs })
}

/// Loads raw real-mode code at `load_at` and starts the vCPU there with CS:IP = 0:load_at.
pub fn real_mode(mem: &mut GuestMemory, code: &[u8], load_at: u64) -> Result<VcpuState> {
    mem.write_at(load_at, code)?;
    let mut sregs = kvm_sregs::default();
    sregs.cs = real_seg(0, 0xb);
    for s in [&mut sregs.ds, &mut sregs.es, &mut sregs.fs, &mut sregs.gs, &mut sregs.ss] {
        *s = real_seg(0, 3);
    }
    let regs = kvm_regs { rip: load_at, rflags: 0x2, ..Default::default() };
    Ok(VcpuState { regs, sregs })
}

/// Real-mode program that dirties one guest page, prints "warm", requests a snapshot via
/// port 0x510, then prints "fork" and halts. A forked child prints only "fork".
pub fn demo_program() -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&[0xC6, 0x06, 0x00, 0x50, 0x42]); // mov byte [0x5000], 0x42
    p.extend_from_slice(&[0xBA, 0xF8, 0x03]); // mov dx, 0x3f8
    for &c in b"warm\n" {
        p.extend_from_slice(&[0xB0, c, 0xEE]); // mov al, c ; out dx, al
    }
    p.extend_from_slice(&[0xBA, 0x10, 0x05]); // mov dx, 0x510
    p.extend_from_slice(&[0xB0, 0x01, 0xEE]); // mov al, 1 ; out dx, al   (snapshot point)
    p.extend_from_slice(&[0xBA, 0xF8, 0x03]); // mov dx, 0x3f8
    for &c in b"fork\n" {
        p.extend_from_slice(&[0xB0, c, 0xEE]);
    }
    p.push(0xF4); // hlt
    p
}

fn real_seg(selector: u16, type_: u8) -> kvm_segment {
    kvm_segment { base: 0, limit: 0xffff, selector, type_, present: 1, s: 1, ..Default::default() }
}

fn long_seg(selector: u16, type_: u8, code: bool) -> kvm_segment {
    kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector,
        type_,
        present: 1,
        s: 1,
        l: if code { 1 } else { 0 },
        g: 1,
        ..Default::default()
    }
}

fn entry_point(entry: u64, mem_len: u64) -> Result<u64> {
    let identity_ok = entry < MAPPED_LIMIT.min(mem_len);
    let high_ok = entry >= KERNEL_HIGH_BASE && entry - KERNEL_HIGH_BASE < MAPPED_LIMIT.min(mem_len);
    if identity_ok || high_ok {
        Ok(entry)
    } else {
        Err(Error::Boot(format!("kernel entry {entry:#x} is outside the early mapping")))
    }
}

/// Builds boot_params at ZERO_PAGE_ADDR with the e820 map, cmdline pointer, and optional initrd.
fn write_zero_page(mem: &mut GuestMemory, cmdline_len: u64, ramdisk: Option<(u64, u64)>) -> Result<()> {
    let mut zp = [0u8; 4096];
    put_u32(&mut zp, ZP_HDR_MAGIC, SETUP_HEADER_MAGIC);
    put_u16(&mut zp, ZP_HDR_VERSION, PROTOCOL_VERSION);
    zp[ZP_TYPE_OF_LOADER] = LOADER_TYPE_UNDEFINED;
    zp[ZP_LOADFLAGS] = LOADFLAG_LOADED_HIGH | LOADFLAG_CAN_USE_HEAP;
    if let Some((addr, size)) = ramdisk {
        put_u32(&mut zp, ZP_RAMDISK_IMAGE, addr as u32);
        put_u32(&mut zp, ZP_RAMDISK_SIZE, size as u32);
    }
    put_u32(&mut zp, ZP_CMD_LINE_PTR, CMDLINE_ADDR as u32);
    put_u32(&mut zp, ZP_CMDLINE_SIZE, cmdline_len as u32);

    let map = e820_map(mem.len() as u64);
    for (i, (addr, size, ty)) in map.iter().enumerate() {
        let off = ZP_E820_TABLE + i * 20;
        put_u64(&mut zp, off, *addr);
        put_u64(&mut zp, off + 8, *size);
        put_u32(&mut zp, off + 16, *ty);
    }
    zp[ZP_E820_ENTRIES] = map.len() as u8;
    mem.write_at(ZERO_PAGE_ADDR, &zp)
}

fn e820_map(mem_len: u64) -> Vec<(u64, u64, u32)> {
    vec![
        (0, 0x9_fc00, E820_RAM),
        (0x9_fc00, KERNEL_MIN_ADDR - 0x9_fc00, E820_RESERVED),
        (KERNEL_MIN_ADDR, mem_len - KERNEL_MIN_ADDR, E820_RAM),
    ]
}

/// Identity map and high-half map of the first 1 GiB using 2 MiB pages.
fn write_page_tables(mem: &mut GuestMemory) -> Result<()> {
    let mut pml4 = [0u64; 512];
    pml4[0] = PDPT_ADDR | 0x3;
    pml4[511] = PDPT_ADDR | 0x3;
    let mut pdpt = [0u64; 512];
    pdpt[0] = PD_ADDR | 0x3;
    pdpt[510] = PD_ADDR | 0x3;
    let mut pd = [0u64; 512];
    for (i, e) in pd.iter_mut().enumerate() {
        *e = ((i as u64) << 21) | 0x83; // present | writable | page-size
    }
    write_table(mem, PML4_ADDR, &pml4)?;
    write_table(mem, PDPT_ADDR, &pdpt)?;
    write_table(mem, PD_ADDR, &pd)
}

fn write_table(mem: &mut GuestMemory, addr: u64, t: &[u64; 512]) -> Result<()> {
    let bytes: Vec<u8> = t.iter().flat_map(|e| e.to_le_bytes()).collect();
    mem.write_at(addr, &bytes)
}

fn slice_at(b: &[u8], off: usize, n: usize) -> Result<&[u8]> {
    off.checked_add(n)
        .and_then(|end| b.get(off..end))
        .ok_or_else(|| Error::Boot(format!("truncated ELF at offset {off:#x}")))
}
fn u16_at(b: &[u8], off: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(slice_at(b, off, 2)?.try_into().unwrap()))
}
fn u32_at(b: &[u8], off: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(slice_at(b, off, 4)?.try_into().unwrap()))
}
fn u64_at(b: &[u8], off: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(slice_at(b, off, 8)?.try_into().unwrap()))
}
fn put_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}
fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_elf(entry: u64, paddr: u64, payload: &[u8], memsz: u64) -> Vec<u8> {
        let mut b = vec![0u8; ELF64_EHDR_SIZE + ELF64_PHDR_SIZE];
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[6] = 1;
        b[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        b[24..32].copy_from_slice(&entry.to_le_bytes());
        b[32..40].copy_from_slice(&(ELF64_EHDR_SIZE as u64).to_le_bytes());
        b[52..54].copy_from_slice(&(ELF64_EHDR_SIZE as u16).to_le_bytes());
        b[54..56].copy_from_slice(&(ELF64_PHDR_SIZE as u16).to_le_bytes());
        b[56..58].copy_from_slice(&1u16.to_le_bytes());
        let ph = ELF64_EHDR_SIZE;
        b[ph..ph + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        let data_off = (ELF64_EHDR_SIZE + ELF64_PHDR_SIZE) as u64;
        b[ph + 8..ph + 16].copy_from_slice(&data_off.to_le_bytes());
        b[ph + 24..ph + 32].copy_from_slice(&paddr.to_le_bytes());
        b[ph + 32..ph + 40].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        b[ph + 40..ph + 48].copy_from_slice(&memsz.to_le_bytes());
        b.extend_from_slice(payload);
        b
    }

    #[test]
    fn parses_synthetic_elf() {
        let img = synth_elf(0xffff_ffff_8100_0000, 0x100_0000, &[1, 2, 3, 4], 0x100);
        let parsed = parse_elf64(&img).unwrap();
        assert_eq!(parsed.entry, 0xffff_ffff_8100_0000);
        assert_eq!(parsed.segments.len(), 1);
        assert_eq!(parsed.segments[0].paddr, 0x100_0000);
        assert_eq!(parsed.segments[0].filesz, 4);
        assert_eq!(parsed.segments[0].memsz, 0x100);
    }

    #[test]
    fn rejects_non_elf() {
        assert!(parse_elf64(b"not an elf at all, just some bytes padding padding padding padding padding padding").is_err());
    }

    #[test]
    fn linux64_sets_up_boot_state() {
        let img = synth_elf(0xffff_ffff_8100_0000, 0x100_0000, &[0xcc; 64], 0x2000);
        let mut mem = GuestMemory::anonymous(64 * 1024 * 1024).unwrap();
        let cfg = LinuxConfig { kernel: img, initrd: Some(vec![7u8; 8192]), cmdline: "console=ttyS0".into() };
        let st = linux64(&mut mem, &cfg).unwrap();
        assert_eq!(st.regs.rip, 0xffff_ffff_8100_0000);
        assert_eq!(st.regs.rsi, ZERO_PAGE_ADDR);
        assert_eq!(st.sregs.cr3, PML4_ADDR);
        assert_eq!(mem.as_slice()[ZP_E820_ENTRIES as usize], 3);
        assert_eq!(&mem.as_slice()[CMDLINE_ADDR as usize..CMDLINE_ADDR as usize + 13], b"console=ttyS0");
        assert_eq!(mem.as_slice()[0x100_0000], 0xcc);
    }
}
