//! COM1, written only by the housekeeping core except when a core is about to stop for good.
use crate::arch::{inb, outb};
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};

const COM1: u16 = 0x3F8;
static LOCK: AtomicBool = AtomicBool::new(false);

pub fn init() {
    // 115200 8N1, FIFO on, interrupts off.
    for (offset, value) in [(1, 0x00), (3, 0x80), (0, 0x01), (1, 0x00), (3, 0x03), (2, 0xC7), (4, 0x03)] {
        // SAFETY: standard 16550 initialisation.
        unsafe { outb(COM1 + offset, value) };
    }
}

pub fn put(byte: u8) {
    // Bounded wait: a machine without a UART must not hang the housekeeping core.
    for _ in 0..100_000 {
        if inb(COM1 + 5) & 0x20 != 0 {
            break;
        }
    }
    // SAFETY: transmit register of COM1.
    unsafe { outb(COM1, byte) };
}

struct Port;

impl Write for Port {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            if byte == b'\n' {
                put(b'\r');
            }
            put(byte);
        }
        Ok(())
    }
}

pub fn print(args: fmt::Arguments) {
    // Bounded, because a core that faults while printing would otherwise wait for itself.
    for _ in 0..50_000_000 {
        if !LOCK.swap(true, Ordering::Acquire) {
            break;
        }
        core::hint::spin_loop();
    }
    let _ = Port.write_fmt(args);
    LOCK.store(false, Ordering::Release);
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => { $crate::serial::print(format_args!("{}\n", format_args!($($arg)*))) };
}
