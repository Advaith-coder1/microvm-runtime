//! Guest physical memory: anonymous allocation, private (CoW) file mappings for fast fork,
//! madvise-based prefetch, dirty-page accounting, sparse snapshot images, and image diffing.
//! The userfaultfd pager at the bottom is scaffolding only and is not functional yet.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::ptr;
use std::fs;

use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 4096;
/// madvise(2) advice value MADV_POPULATE_WRITE (Linux 5.14+). Not exported by every libc crate version.
pub const MADV_POPULATE_WRITE: libc::c_int = 23;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backing {
    /// Zero-filled anonymous memory owned by this process.
    Anonymous,
    /// MAP_PRIVATE view of a snapshot file. Writes are copy-on-write and never reach the file.
    PrivateFile,
}

/// Owns one host mapping that backs the guest's RAM at guest physical address 0.
pub struct GuestMemory {
    ptr: *mut u8,
    len: usize,
    backing: Backing,
}

// The mapping is plain memory with no thread affinity; the VM owns it exclusively.
unsafe impl Send for GuestMemory {}

impl GuestMemory {
    /// Allocates zeroed anonymous memory. MAP_NORESERVE means pages are only committed on touch.
    pub fn anonymous(len: usize) -> Result<Self> {
        check_len(len)?;
        // SAFETY: anonymous private mapping with no requested address; the result is checked.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self { ptr: p as *mut u8, len, backing: Backing::Anonymous })
    }

    /// Maps a snapshot memory image MAP_PRIVATE. Untouched pages are shared with the page cache;
    /// the first write to a page triggers a copy-on-write fault that creates a private copy.
    pub fn from_snapshot_file(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        check_len(len)?;
        // SAFETY: the fd is valid for the duration of the call; the mapping outlives the file handle,
        // which is allowed by mmap(2).
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self { ptr: p as *mut u8, len, backing: Backing::PrivateFile })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn backing(&self) -> Backing {
        self.backing
    }

    /// Host virtual address, as required by KVM_SET_USER_MEMORY_REGION.
    pub fn host_addr(&self) -> u64 {
        self.ptr as u64
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr/len describe a live mapping owned by self.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: ptr/len describe a live mapping owned exclusively by self.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    /// Copies `data` into guest physical memory at `gpa`.
    pub fn write_at(&mut self, gpa: u64, data: &[u8]) -> Result<()> {
        let range = self.range(gpa, data.len())?;
        self.as_mut_slice()[range].copy_from_slice(data);
        Ok(())
    }

    /// Zeroes `len` bytes of guest physical memory starting at `gpa`.
    pub fn zero_at(&mut self, gpa: u64, len: usize) -> Result<()> {
        let range = self.range(gpa, len)?;
        self.as_mut_slice()[range].fill(0);
        Ok(())
    }

    fn range(&self, gpa: u64, len: usize) -> Result<std::ops::Range<usize>> {
        let start = usize::try_from(gpa).map_err(|_| Error::Vmm(format!("gpa {gpa:#x} out of range")))?;
        let end = start
            .checked_add(len)
            .filter(|&e| e <= self.len)
            .ok_or_else(|| Error::Vmm(format!("guest range {gpa:#x}+{len:#x} exceeds memory of {:#x} bytes", self.len)))?;
        Ok(start..end)
    }

    /// madvise(2) over the whole region.
    pub fn advise(&self, advice: libc::c_int) -> Result<()> {
        // SAFETY: the range is exactly the mapping owned by self.
        let rc = unsafe { libc::madvise(self.ptr as *mut libc::c_void, self.len, advice) };
        if rc != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    /// Asks the kernel to read ahead the snapshot pages (MADV_WILLNEED). Cheap and non-blocking in spirit.
    pub fn prefetch(&self) -> Result<()> {
        self.advise(libc::MADV_WILLNEED)
    }

    /// Pre-faults every page for writing (MADV_POPULATE_WRITE). Removes first-write fault latency
    /// at the cost of copying every page up front. Fails with EINVAL on kernels older than 5.14.
    pub fn populate_write(&self) -> Result<()> {
        self.advise(MADV_POPULATE_WRITE)
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: unmaps the exact region mapped in the constructors.
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

fn check_len(len: usize) -> Result<()> {
    if len == 0 || len % PAGE_SIZE != 0 {
        return Err(Error::Vmm(format!("guest memory size {len} must be a non-zero multiple of 4 KiB")));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SnapshotStats {
    pub pages_total: usize,
    pub zero_pages: usize,
}

/// Writes the full guest memory to `path`. All-zero pages are skipped with a seek, so the
/// file is sparse and fresh guests produce small images on disk.
pub fn write_memory_image(mem: &GuestMemory, path: &Path) -> Result<SnapshotStats> {
    let mut f = File::create(path)?;
    let mut stats = SnapshotStats::default();
    for chunk in mem.as_slice().chunks(PAGE_SIZE) {
        stats.pages_total += 1;
        if chunk.iter().all(|&b| b == 0) {
            stats.zero_pages += 1;
            f.seek(SeekFrom::Current(chunk.len() as i64))?;
        } else {
            f.write_all(chunk)?;
        }
    }
    f.set_len(mem.len() as u64)?;
    f.sync_all()?;
    Ok(stats)
}

/// Number of pages marked dirty in a KVM_GET_DIRTY_LOG bitmap (one bit per 4 KiB page).
pub fn dirty_page_count(bitmap: &[u64]) -> usize {
    bitmap.iter().map(|w| w.count_ones() as usize).sum()
}

/// Indices of dirty pages, in ascending order.
pub fn dirty_page_indices(bitmap: &[u64]) -> Vec<usize> {
    let mut out = Vec::new();
    for (word_idx, &word) in bitmap.iter().enumerate() {
        let mut w = word;
        while w != 0 {
            let bit = w.trailing_zeros() as usize;
            out.push(word_idx * 64 + bit);
            w &= w - 1;
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct DiffReport {
    pub size_a: u64,
    pub size_b: u64,
    pub pages_compared: usize,
    pub differing: Vec<usize>,
}

/// Compares two memory images page by page and lists the indices of pages that differ.
/// Streams the files in 4 KiB reads, so memory use is constant regardless of image size.
pub fn diff_images(a: &Path, b: &Path) -> Result<DiffReport> {
    let fa = File::open(a)?;
    let fb = File::open(b)?;
    let size_a = fa.metadata()?.len();
    let size_b = fb.metadata()?.len();
    let mut ra = BufReader::new(fa);
    let mut rb = BufReader::new(fb);
    let mut pa = vec![0u8; PAGE_SIZE];
    let mut pb = vec![0u8; PAGE_SIZE];
    let mut differing = Vec::new();
    let mut idx = 0usize;
    loop {
        let na = read_page(&mut ra, &mut pa)?;
        let nb = read_page(&mut rb, &mut pb)?;
        if na == 0 && nb == 0 {
            break;
        }
        if na != nb || pa[..na] != pb[..nb] {
            differing.push(idx);
        }
        idx += 1;
    }
    Ok(DiffReport { size_a, size_b, pages_compared: idx, differing })
}

fn read_page(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = r.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// Scaffolding for lazy snapshot restore. The intended design is to register the guest region
/// with userfaultfd (UFFDIO_REGISTER), serve each missing page from the snapshot file with
/// UFFDIO_COPY on a worker thread, and use this as an alternative to the MAP_PRIVATE fork path.
/// Nothing here talks to the kernel yet.
pub mod userfaultfd {
    use crate::error::{Error, Result};

    #[derive(Debug)]
    pub struct UffdPager {
        _private: (),
    }

    impl UffdPager {
        pub fn new() -> Result<Self> {
            Err(Error::Unsupported(
                "userfaultfd pager is scaffolding only; use the MAP_PRIVATE fork path".into(),
            ))
        }
    }
}

/// Removes a file if it exists. Used when replacing a snapshot directory in place.
pub fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_bitmap_helpers() {
        let bm = [0b1010u64, 1u64 << 63];
        assert_eq!(dirty_page_count(&bm), 3);
        assert_eq!(dirty_page_indices(&bm), vec![1, 3, 127]);
    }

    #[test]
    fn rejects_unaligned_sizes() {
        assert!(GuestMemory::anonymous(1000).is_err());
        assert!(GuestMemory::anonymous(0).is_err());
    }

    #[test]
    fn anonymous_memory_round_trip() {
        let mut m = GuestMemory::anonymous(PAGE_SIZE * 4).unwrap();
        m.write_at(4096, b"abc").unwrap();
        assert_eq!(&m.as_slice()[4096..4099], b"abc");
        assert!(m.write_at((PAGE_SIZE * 4) as u64, b"x").is_err());
    }
}
