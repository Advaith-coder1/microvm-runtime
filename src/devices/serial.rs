//! 8250/16550-compatible UART on COM1. Transmit goes to the host console writer; receive is
//! fed from an input queue (empty by default). Interrupts are not delivered (no PIC/IOAPIC yet);
//! the guest is expected to poll LSR.

use std::collections::VecDeque;
use std::io::Write;

pub const SERIAL_LEN: u16 = 8;

const THR_RBR: u16 = 0;
const IER: u16 = 1;
const IIR_FCR: u16 = 2;
const LCR: u16 = 3;
const MCR: u16 = 4;
const LSR: u16 = 5;
const MSR: u16 = 6;
const SCR: u16 = 7;

const LSR_DR: u8 = 0x01;
const LSR_THRE: u8 = 0x20;
const LSR_TEMT: u8 = 0x40;
const LCR_DLAB: u8 = 0x80;

pub struct Serial8250 {
    out: Box<dyn Write>,
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    divisor: u16,
    rx: VecDeque<u8>,
}

impl Serial8250 {
    pub fn new(out: Box<dyn Write>) -> Self {
        Self { out, ier: 0, lcr: 0, mcr: 0, scr: 0, divisor: 1, rx: VecDeque::new() }
    }

    /// Queues bytes for the guest to read through RBR.
    pub fn push_input(&mut self, bytes: &[u8]) {
        self.rx.extend(bytes.iter().copied());
    }

    pub fn read(&mut self, off: u16, data: &mut [u8]) {
        let v = match off {
            THR_RBR if self.lcr & LCR_DLAB != 0 => self.divisor as u8,
            THR_RBR => self.rx.pop_front().unwrap_or(0),
            IER if self.lcr & LCR_DLAB != 0 => (self.divisor >> 8) as u8,
            IER => self.ier,
            IIR_FCR => 0x01, // no interrupt pending, FIFOs disabled
            LCR => self.lcr,
            MCR => self.mcr,
            LSR => {
                let dr = if self.rx.is_empty() { 0 } else { LSR_DR };
                dr | LSR_THRE | LSR_TEMT
            }
            MSR => 0xb0, // CTS, DSR, DCD asserted
            SCR => self.scr,
            _ => 0,
        };
        data.fill(v);
    }

    pub fn write(&mut self, off: u16, data: &[u8]) {
        let v = data.first().copied().unwrap_or(0);
        match off {
            THR_RBR if self.lcr & LCR_DLAB != 0 => self.divisor = (self.divisor & 0xff00) | v as u16,
            THR_RBR => {
                // Transmit; errors on the host console are deliberately ignored like a real UART.
                let _ = self.out.write_all(&[v]);
                let _ = self.out.flush();
            }
            IER if self.lcr & LCR_DLAB != 0 => self.divisor = (self.divisor & 0x00ff) | ((v as u16) << 8),
            IER => self.ier = v,
            IIR_FCR => {}
            LCR => self.lcr = v,
            MCR => self.mcr = v,
            SCR => self.scr = v,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn transmit_and_status() {
        let sink = Sink(Arc::new(Mutex::new(Vec::new())));
        let mut s = Serial8250::new(Box::new(sink.clone()));
        s.write(THR_RBR, b"H");
        s.write(THR_RBR, b"i");
        assert_eq!(&*sink.0.lock().unwrap(), b"Hi");
        let mut b = [0u8];
        s.read(LSR, &mut b);
        assert_eq!(b[0] & (LSR_THRE | LSR_TEMT), LSR_THRE | LSR_TEMT);
    }

    #[test]
    fn receive_queue() {
        let sink = Sink(Arc::new(Mutex::new(Vec::new())));
        let mut s = Serial8250::new(Box::new(sink));
        s.push_input(b"x");
        let mut b = [0u8];
        s.read(LSR, &mut b);
        assert_eq!(b[0] & LSR_DR, LSR_DR);
        s.read(THR_RBR, &mut b);
        assert_eq!(b[0], b'x');
    }
}
