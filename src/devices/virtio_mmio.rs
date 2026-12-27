//! Virtio-MMIO transport (virtio 1.x, legacy-free register layout).
//! This is a skeleton: it implements the identification and feature registers and the status
//! handshake so a guest driver can probe and negotiate. Virtqueue processing is not implemented;
//! a device plugs in through the `VirtioDevice` trait.

use super::MmioDevice;

pub const MAGIC: u32 = 0x7472_6976; // "virt"
pub const VERSION: u32 = 2;
pub const VENDOR: u32 = 0x4d56_4d; // "MVM"

pub const REG_MAGIC: u64 = 0x000;
pub const REG_VERSION: u64 = 0x004;
pub const REG_DEVICE_ID: u64 = 0x008;
pub const REG_VENDOR_ID: u64 = 0x00c;
pub const REG_DEVICE_FEATURES: u64 = 0x010;
pub const REG_DEVICE_FEATURES_SEL: u64 = 0x014;
pub const REG_DRIVER_FEATURES: u64 = 0x020;
pub const REG_DRIVER_FEATURES_SEL: u64 = 0x024;
pub const REG_QUEUE_SEL: u64 = 0x030;
pub const REG_QUEUE_NUM_MAX: u64 = 0x034;
pub const REG_QUEUE_NUM: u64 = 0x038;
pub const REG_QUEUE_READY: u64 = 0x044;
pub const REG_QUEUE_NOTIFY: u64 = 0x050;
pub const REG_INTERRUPT_STATUS: u64 = 0x060;
pub const REG_INTERRUPT_ACK: u64 = 0x064;
pub const REG_STATUS: u64 = 0x070;
pub const REG_CONFIG: u64 = 0x100;

pub const STATUS_ACKNOWLEDGE: u32 = 1;
pub const STATUS_DRIVER: u32 = 2;
pub const STATUS_DRIVER_OK: u32 = 4;
pub const STATUS_FEATURES_OK: u32 = 8;
pub const STATUS_FAILED: u32 = 0x80;
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

/// Implemented by concrete virtio device models (vsock, net, blk, ...).
pub trait VirtioDevice {
    fn device_id(&self) -> u32;
    fn features(&self) -> u64;
    fn queue_count(&self) -> usize;
    /// Reads device-specific config space at `offset`.
    fn read_config(&self, offset: u64, data: &mut [u8]);
    /// Called when the guest kicks queue `queue`. Default: no processing.
    fn queue_notify(&mut self, _queue: u32) {}
    fn reset(&mut self) {}
}

pub struct VirtioMmio<D: VirtioDevice> {
    dev: D,
    features_sel: u32,
    driver_features: [u32; 2],
    driver_features_sel: u32,
    queue_sel: u32,
    queue_num: Vec<u32>,
    queue_ready: Vec<bool>,
    interrupt_status: u32,
    status: u32,
}

impl<D: VirtioDevice> VirtioMmio<D> {
    pub fn new(dev: D) -> Self {
        let n = dev.queue_count();
        Self {
            dev,
            features_sel: 0,
            driver_features: [0; 2],
            driver_features_sel: 0,
            queue_sel: 0,
            queue_num: vec![0; n],
            queue_ready: vec![false; n],
            interrupt_status: 0,
            status: 0,
        }
    }

    pub fn device(&self) -> &D {
        &self.dev
    }

    pub fn status(&self) -> u32 {
        self.status
    }

    fn read_reg(&self, off: u64) -> u32 {
        let q = self.queue_sel as usize;
        match off {
            REG_MAGIC => MAGIC,
            REG_VERSION => VERSION,
            REG_DEVICE_ID => self.dev.device_id(),
            REG_VENDOR_ID => VENDOR,
            REG_DEVICE_FEATURES => {
                let f = self.dev.features() | VIRTIO_F_VERSION_1;
                if self.features_sel == 0 { f as u32 } else { (f >> 32) as u32 }
            }
            REG_QUEUE_NUM_MAX => if q < self.queue_num.len() { 256 } else { 0 },
            REG_QUEUE_READY => self.queue_ready.get(q).copied().unwrap_or(false) as u32,
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            _ => 0,
        }
    }

    fn write_reg(&mut self, off: u64, v: u32) {
        let q = self.queue_sel as usize;
        match off {
            REG_DEVICE_FEATURES_SEL => self.features_sel = v,
            REG_DRIVER_FEATURES => {
                let i = (self.driver_features_sel & 1) as usize;
                self.driver_features[i] = v;
            }
            REG_DRIVER_FEATURES_SEL => self.driver_features_sel = v,
            REG_QUEUE_SEL => self.queue_sel = v,
            REG_QUEUE_NUM => {
                if let Some(n) = self.queue_num.get_mut(q) {
                    *n = v;
                }
            }
            REG_QUEUE_READY => {
                if let Some(r) = self.queue_ready.get_mut(q) {
                    *r = v == 1;
                }
            }
            REG_QUEUE_NOTIFY => self.dev.queue_notify(v),
            REG_INTERRUPT_ACK => self.interrupt_status &= !v,
            REG_STATUS => {
                if v == 0 {
                    self.dev.reset();
                    self.queue_ready.iter_mut().for_each(|r| *r = false);
                    self.interrupt_status = 0;
                    self.driver_features = [0; 2];
                }
                self.status = v;
            }
            _ => {}
        }
    }
}

impl<D: VirtioDevice> MmioDevice for VirtioMmio<D> {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if offset >= REG_CONFIG {
            self.dev.read_config(offset - REG_CONFIG, data);
            return;
        }
        let v = self.read_reg(offset);
        let bytes = v.to_le_bytes();
        let n = data.len().min(4);
        data[..n].copy_from_slice(&bytes[..n]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let mut b = [0u8; 4];
        let n = data.len().min(4);
        b[..n].copy_from_slice(&data[..n]);
        self.write_reg(offset, u32::from_le_bytes(b));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Null;
    impl VirtioDevice for Null {
        fn device_id(&self) -> u32 { 42 }
        fn features(&self) -> u64 { 0 }
        fn queue_count(&self) -> usize { 2 }
        fn read_config(&self, _o: u64, d: &mut [u8]) { d.fill(0) }
    }

    fn rd(m: &mut VirtioMmio<Null>, off: u64) -> u32 {
        let mut b = [0u8; 4];
        m.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn identification_registers() {
        let mut m = VirtioMmio::new(Null);
        assert_eq!(rd(&mut m, REG_MAGIC), MAGIC);
        assert_eq!(rd(&mut m, REG_VERSION), 2);
        assert_eq!(rd(&mut m, REG_DEVICE_ID), 42);
    }

    #[test]
    fn status_handshake() {
        let mut m = VirtioMmio::new(Null);
        m.write(REG_STATUS, &(STATUS_ACKNOWLEDGE | STATUS_DRIVER).to_le_bytes());
        assert_eq!(m.status(), 3);
        m.write(REG_STATUS, &0u32.to_le_bytes());
        assert_eq!(m.status(), 0);
    }
}
