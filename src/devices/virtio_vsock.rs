//! AF_VSOCK-style host/guest IPC over virtio-vsock (device id 19).
//!
//! Skeleton only. It defines the packet header and the connection table, and provides an
//! in-process loopback for tests. Virtqueue plumbing (rx/tx/event queues) is not wired yet.
//! Protocol: guest CID 3 by default; host CID 2 is reserved, as in the vsock spec.

use std::collections::HashMap;

use super::virtio_mmio::VirtioDevice;

pub const DEVICE_ID: u32 = 19;
pub const HOST_CID: u64 = 2;
pub const RESERVED_CID_MAX: u64 = 2;
pub const QUEUE_RX: usize = 0;
pub const QUEUE_TX: usize = 1;
pub const QUEUE_EVENT: usize = 2;

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Request = 1,
    Response = 2,
    Rst = 3,
    Shutdown = 4,
    Rw = 5,
    CreditUpdate = 6,
    CreditRequest = 7,
}

impl Op {
    pub fn from_u16(v: u16) -> Option<Self> {
        Some(match v {
            1 => Op::Request,
            2 => Op::Response,
            3 => Op::Rst,
            4 => Op::Shutdown,
            5 => Op::Rw,
            6 => Op::CreditUpdate,
            7 => Op::CreditRequest,
            _ => return None,
        })
    }
}

/// Wire header from the virtio-vsock specification (44 bytes, little-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PacketHeader {
    pub src_cid: u64,
    pub dst_cid: u64,
    pub src_port: u32,
    pub dst_port: u32,
    pub len: u32,
    pub type_: u16,
    pub op: u16,
    pub flags: u32,
    pub buf_alloc: u32,
    pub fwd_cnt: u32,
}

pub const HEADER_LEN: usize = 44;

impl PacketHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        b[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..30].copy_from_slice(&self.type_.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        b[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < HEADER_LEN {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        Some(Self {
            src_cid: u64_at(0),
            dst_cid: u64_at(8),
            src_port: u32_at(16),
            dst_port: u32_at(20),
            len: u32_at(24),
            type_: u16::from_le_bytes([b[28], b[29]]),
            op: u16::from_le_bytes([b[30], b[31]]),
            flags: u32_at(32),
            buf_alloc: u32_at(36),
            fwd_cnt: u32_at(40),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnKey {
    pub local_port: u32,
    pub peer_cid: u64,
    pub peer_port: u32,
}

#[derive(Debug, Default)]
pub struct VirtioVsock {
    guest_cid: u64,
    conns: HashMap<ConnKey, Vec<u8>>,
    next_port: u32,
}

impl VirtioVsock {
    pub fn new(guest_cid: u64) -> Self {
        Self { guest_cid, conns: HashMap::new(), next_port: 49152 }
    }

    pub fn guest_cid(&self) -> u64 {
        self.guest_cid
    }

    /// Validates a CID chosen for a guest. CIDs 0-2 are reserved.
    pub fn valid_guest_cid(cid: u64) -> bool {
        cid > RESERVED_CID_MAX && cid < u32::MAX as u64
    }

    /// Allocates an ephemeral local port.
    pub fn alloc_port(&mut self) -> u32 {
        let p = self.next_port;
        self.next_port = if self.next_port == 65535 { 49152 } else { self.next_port + 1 };
        p
    }

    pub fn open(&mut self, key: ConnKey) {
        self.conns.entry(key).or_default();
    }

    /// Pushes payload from the peer into the connection buffer (in-process loopback helper).
    pub fn deliver(&mut self, key: ConnKey, payload: &[u8]) -> Option<usize> {
        let buf = self.conns.get_mut(&key)?;
        buf.extend_from_slice(payload);
        Some(buf.len())
    }

    pub fn drain(&mut self, key: ConnKey) -> Vec<u8> {
        self.conns.get_mut(&key).map(std::mem::take).unwrap_or_default()
    }

    pub fn close(&mut self, key: ConnKey) -> bool {
        self.conns.remove(&key).is_some()
    }
}

impl VirtioDevice for VirtioVsock {
    fn device_id(&self) -> u32 {
        DEVICE_ID
    }
    fn features(&self) -> u64 {
        0
    }
    fn queue_count(&self) -> usize {
        3
    }
    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // struct virtio_vsock_config { le64 guest_cid; }
        let bytes = self.guest_cid.to_le_bytes();
        for (i, d) in data.iter_mut().enumerate() {
            let idx = offset as usize + i;
            *d = bytes.get(idx).copied().unwrap_or(0);
        }
    }
    fn reset(&mut self) {
        self.conns.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let h = PacketHeader { src_cid: 3, dst_cid: 2, src_port: 1000, dst_port: 52, len: 5, type_: 1, op: Op::Rw as u16, flags: 0, buf_alloc: 4096, fwd_cnt: 0 };
        let enc = h.encode();
        assert_eq!(enc.len(), HEADER_LEN);
        assert_eq!(PacketHeader::decode(&enc), Some(h));
    }

    #[test]
    fn cid_rules_and_ports() {
        assert!(!VirtioVsock::valid_guest_cid(2));
        assert!(VirtioVsock::valid_guest_cid(3));
        let mut v = VirtioVsock::new(3);
        assert_eq!(v.alloc_port(), 49152);
        assert_eq!(v.alloc_port(), 49153);
    }

    #[test]
    fn loopback_buffer() {
        let mut v = VirtioVsock::new(3);
        let k = ConnKey { local_port: 52, peer_cid: 2, peer_port: 1000 };
        v.open(k);
        assert_eq!(v.deliver(k, b"hi"), Some(2));
        assert_eq!(v.drain(k), b"hi".to_vec());
        assert!(v.close(k));
    }
}
