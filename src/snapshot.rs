//! Snapshot directory format:
//!   mem.bin    full guest memory (sparse; all-zero pages are holes)
//!   vcpu.bin   magic + lengths + raw kvm_regs + kvm_sregs bytes (same kernel ABI on restore)
//!   dirty.bin  KVM_GET_DIRTY_LOG bitmap, little-endian u64 words, taken at snapshot time
//!   meta.txt   key=value lines
//!
//! Device state is NOT captured yet (serial registers and virtio transports reset on fork).

use std::fs;
use std::mem::size_of;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use kvm_bindings::{kvm_regs, kvm_sregs};

use crate::error::{Error, Result};
use crate::memory::{self, write_memory_image};
use crate::vmm::{VcpuState, Vm};

pub const MEM_FILE: &str = "mem.bin";
pub const VCPU_FILE: &str = "vcpu.bin";
pub const DIRTY_FILE: &str = "dirty.bin";
pub const META_FILE: &str = "meta.txt";
const MAGIC: &[u8; 8] = b"MVMSNAP1";

#[derive(Debug, Clone)]
pub struct Meta {
    pub mem_bytes: u64,
    pub dirty_pages: u64,
    pub zero_pages: u64,
    pub created_unix: u64,
    pub note: String,
}

impl Meta {
    pub fn read(dir: &Path) -> Result<Self> {
        let text = fs::read_to_string(dir.join(META_FILE))?;
        let mut m = Meta { mem_bytes: 0, dirty_pages: 0, zero_pages: 0, created_unix: 0, note: String::new() };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match k {
                "mem_bytes" => m.mem_bytes = v.parse().map_err(|_| bad("mem_bytes"))?,
                "dirty_pages" => m.dirty_pages = v.parse().map_err(|_| bad("dirty_pages"))?,
                "zero_pages" => m.zero_pages = v.parse().map_err(|_| bad("zero_pages"))?,
                "created_unix" => m.created_unix = v.parse().map_err(|_| bad("created_unix"))?,
                "note" => m.note = v.to_string(),
                _ => {}
            }
        }
        Ok(m)
    }
}

fn bad(field: &str) -> Error {
    Error::Snapshot(format!("meta.txt has an invalid {field}"))
}

/// Writes a complete snapshot of a paused VM into `dir`.
pub fn create(dir: &Path, vm: &Vm, note: &str) -> Result<Meta> {
    fs::create_dir_all(dir)?;
    let state = vm.get_state()?;
    let dirty = vm.dirty_bitmap()?;
    let stats = write_memory_image(vm.memory(), &dir.join(MEM_FILE))?;
    write_vcpu(&dir.join(VCPU_FILE), &state)?;
    let dirty_bytes: Vec<u8> = dirty.iter().flat_map(|w| w.to_le_bytes()).collect();
    fs::write(dir.join(DIRTY_FILE), dirty_bytes)?;

    let meta = Meta {
        mem_bytes: vm.memory().len() as u64,
        dirty_pages: memory::dirty_page_count(&dirty) as u64,
        zero_pages: stats.zero_pages as u64,
        created_unix: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        note: note.to_string(),
    };
    let text = format!(
        "mem_bytes={}\ndirty_pages={}\nzero_pages={}\ncreated_unix={}\nnote={}\n",
        meta.mem_bytes, meta.dirty_pages, meta.zero_pages, meta.created_unix, meta.note
    );
    fs::write(dir.join(META_FILE), text)?;
    Ok(meta)
}

pub fn read_vcpu(path: &Path) -> Result<VcpuState> {
    let b = fs::read(path)?;
    let regs_len = size_of::<kvm_regs>();
    let sregs_len = size_of::<kvm_sregs>();
    let header = MAGIC.len() + 16;
    if b.len() != header + regs_len + sregs_len || &b[..MAGIC.len()] != MAGIC {
        return Err(Error::Snapshot(format!("{} is not a valid vCPU snapshot for this build", path.display())));
    }
    let r_len = u64::from_le_bytes(b[8..16].try_into().unwrap()) as usize;
    let s_len = u64::from_le_bytes(b[16..24].try_into().unwrap()) as usize;
    if r_len != regs_len || s_len != sregs_len {
        return Err(Error::Snapshot("vCPU snapshot was written by an incompatible KVM ABI build".into()));
    }
    let regs = from_bytes::<kvm_regs>(&b[header..header + regs_len]);
    let sregs = from_bytes::<kvm_sregs>(&b[header + regs_len..]);
    Ok(VcpuState { regs, sregs })
}

pub fn read_dirty(dir: &Path) -> Result<Vec<u64>> {
    let b = fs::read(dir.join(DIRTY_FILE))?;
    if b.len() % 8 != 0 {
        return Err(Error::Snapshot("dirty.bin length is not a multiple of 8".into()));
    }
    Ok(b.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect())
}

fn write_vcpu(path: &Path, s: &VcpuState) -> Result<()> {
    let mut out = Vec::with_capacity(MAGIC.len() + 16 + size_of::<kvm_regs>() + size_of::<kvm_sregs>());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(size_of::<kvm_regs>() as u64).to_le_bytes());
    out.extend_from_slice(&(size_of::<kvm_sregs>() as u64).to_le_bytes());
    out.extend_from_slice(as_bytes(&s.regs));
    out.extend_from_slice(as_bytes(&s.sregs));
    fs::write(path, out)?;
    Ok(())
}

/// Views a plain-old-data KVM struct as bytes. kvm_regs and kvm_sregs contain only integers
/// and integer padding, so every bit pattern is a valid value.
fn as_bytes<T: Copy>(v: &T) -> &[u8] {
    // SAFETY: T is a repr(C) struct of integers; reading its bytes is sound.
    unsafe { std::slice::from_raw_parts(v as *const T as *const u8, size_of::<T>()) }
}

fn from_bytes<T: Copy>(b: &[u8]) -> T {
    assert_eq!(b.len(), size_of::<T>());
    // SAFETY: length checked above; read_unaligned tolerates any alignment; T is integer-only.
    unsafe { std::ptr::read_unaligned(b.as_ptr() as *const T) }
}
