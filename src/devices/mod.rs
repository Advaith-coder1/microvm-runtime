//! Device bus: port I/O and MMIO dispatch to registered devices.
//! Built-in: 8250 serial on COM1 (0x3f8), a snapshot trigger port (0x510), and a debug-exit port (0x501).

pub mod serial;
pub mod virtio_mmio;
pub mod virtio_vsock;

use std::io::Write;

use crate::error::{Error, Result};

pub const SERIAL_BASE: u16 = 0x3f8;
pub const SNAPSHOT_PORT: u16 = 0x510;
pub const DEBUG_EXIT_PORT: u16 = 0x501;
/// Base guest-physical address used for virtio-MMIO slots (above guest RAM in practice).
pub const MMIO_VIRTIO_BASE: u64 = 0xd000_0000;
pub const MMIO_SLOT_SIZE: u64 = 0x1000;

/// Port-IO device interface.
pub trait PioDevice {
    fn read(&mut self, offset: u16, data: &mut [u8]);
    fn write(&mut self, offset: u16, data: &[u8]) -> IoAction;
}

/// Memory-mapped device interface. Offsets are relative to the device base.
pub trait MmioDevice {
    fn read(&mut self, offset: u64, data: &mut [u8]);
    fn write(&mut self, offset: u64, data: &[u8]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoAction {
    None,
    /// Guest asked for a snapshot point.
    Snapshot,
    /// Guest asked to exit with this status.
    Exit(u8),
}

struct PioRange {
    base: u16,
    len: u16,
    dev: Box<dyn PioDevice>,
}

struct MmioRange {
    base: u64,
    len: u64,
    dev: Box<dyn MmioDevice>,
}

pub struct Devices {
    serial: serial::Serial8250,
    pio: Vec<PioRange>,
    mmio: Vec<MmioRange>,
}

impl Devices {
    pub fn new(console: Box<dyn Write>) -> Self {
        Self { serial: serial::Serial8250::new(console), pio: Vec::new(), mmio: Vec::new() }
    }

    pub fn add_pio(&mut self, base: u16, len: u16, dev: Box<dyn PioDevice>) -> Result<()> {
        if self.pio.iter().any(|r| overlaps16(r.base, r.len, base, len)) {
            return Err(Error::Vmm(format!("port range {base:#x}+{len} overlaps an existing device")));
        }
        self.pio.push(PioRange { base, len, dev });
        Ok(())
    }

    pub fn add_mmio(&mut self, base: u64, len: u64, dev: Box<dyn MmioDevice>) -> Result<()> {
        if self.mmio.iter().any(|r| r.base < base + len && base < r.base + r.len) {
            return Err(Error::Vmm(format!("MMIO range {base:#x}+{len:#x} overlaps an existing device")));
        }
        self.mmio.push(MmioRange { base, len, dev });
        Ok(())
    }

    pub fn io_in(&mut self, port: u16, data: &mut [u8]) {
        if (SERIAL_BASE..SERIAL_BASE + serial::SERIAL_LEN).contains(&port) {
            self.serial.read(port - SERIAL_BASE, data);
            return;
        }
        if let Some(r) = self.pio.iter_mut().find(|r| port >= r.base && port < r.base + r.len) {
            r.dev.read(port - r.base, data);
            return;
        }
        data.fill(0xff);
    }

    pub fn io_out(&mut self, port: u16, data: &[u8]) -> Result<IoAction> {
        if (SERIAL_BASE..SERIAL_BASE + serial::SERIAL_LEN).contains(&port) {
            self.serial.write(port - SERIAL_BASE, data);
            return Ok(IoAction::None);
        }
        match port {
            SNAPSHOT_PORT => return Ok(IoAction::Snapshot),
            DEBUG_EXIT_PORT => return Ok(IoAction::Exit(data.first().copied().unwrap_or(0))),
            _ => {}
        }
        if let Some(r) = self.pio.iter_mut().find(|r| port >= r.base && port < r.base + r.len) {
            return Ok(r.dev.write(port - r.base, data));
        }
        Ok(IoAction::None)
    }

    pub fn mmio_read(&mut self, addr: u64, data: &mut [u8]) {
        match self.mmio.iter_mut().find(|r| addr >= r.base && addr < r.base + r.len) {
            Some(r) => r.dev.read(addr - r.base, data),
            None => data.fill(0xff),
        }
    }

    pub fn mmio_write(&mut self, addr: u64, data: &[u8]) -> Result<()> {
        if let Some(r) = self.mmio.iter_mut().find(|r| addr >= r.base && addr < r.base + r.len) {
            r.dev.write(addr - r.base, data);
        }
        Ok(())
    }
}

fn overlaps16(a: u16, al: u16, b: u16, bl: u16) -> bool {
    (a as u32) < (b as u32 + bl as u32) && (b as u32) < (a as u32 + al as u32)
}
