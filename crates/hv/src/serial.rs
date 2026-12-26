//! The serial console: whichever 16550 the firmware names, or COM1 if it names none.
//!
//! Cloud servers do not necessarily have a UART at the classic port. AWS puts one behind PCI memory and says so in
//! the ACPI SPCR table.
use crate::arch::{self, inb, outb};
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const COM1: u16 = 0x3F8;
const TRANSMIT: u16 = 0;
const INTERRUPT_ENABLE: u16 = 1;
const LINE_STATUS: u16 = 5;
const TRANSMIT_EMPTY: u8 = 0x20;

/// Registers a 16550 occupies.
pub const REGISTERS: u16 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Uart {
    Port(u16),
    /// Byte-wide registers in memory, below 4 GiB and within one 2 MiB page.
    Memory(u64),
}

static LOCK: AtomicBool = AtomicBool::new(false);
/// Address of a memory-mapped UART, or zero while `PORT` is in use.
static MEMORY: AtomicU64 = AtomicU64::new(0);
static PORT: AtomicU64 = AtomicU64::new(COM1 as u64);

/// `named` comes from the firmware, which has already set its speed. COM1 has to be set up from scratch.
pub fn init(named: Option<Uart>) {
    match named {
        Some(Uart::Memory(address)) => {
            // SAFETY: firmware says these are device registers, so they must not be cached.
            unsafe { arch::map_uncached(address) };
            MEMORY.store(address, Ordering::Relaxed);
        }
        Some(Uart::Port(port)) => PORT.store(port.into(), Ordering::Relaxed),
        None => {
            // 115200 8N1, FIFO on, interrupts off.
            for (offset, value) in [(1, 0x00), (3, 0x80), (0, 0x01), (1, 0x00), (3, 0x03), (2, 0xC7), (4, 0x03)] {
                write(offset, value);
            }
        }
    }
    // Nobody handles its interrupts, and one left pending would keep waking a sleeping partition.
    write(INTERRUPT_ENABLE, 0);
}

fn read(register: u16) -> u8 {
    match MEMORY.load(Ordering::Relaxed) {
        0 => inb(PORT.load(Ordering::Relaxed) as u16 + register),
        // SAFETY: a UART register, mapped uncached by `init`.
        base => unsafe { ((base + u64::from(register)) as *const u8).read_volatile() },
    }
}

fn write(register: u16, value: u8) {
    // SAFETY: a UART register, in port space or mapped uncached by `init`.
    unsafe {
        match MEMORY.load(Ordering::Relaxed) {
            0 => outb(PORT.load(Ordering::Relaxed) as u16 + register, value),
            base => ((base + u64::from(register)) as *mut u8).write_volatile(value),
        }
    }
}

fn put(byte: u8) {
    // Bounded wait: a machine without a UART must not hang the housekeeping core.
    for _ in 0..100_000 {
        if read(LINE_STATUS) & TRANSMIT_EMPTY != 0 {
            break;
        }
    }
    write(TRANSMIT, byte);
}

struct Console;

impl Write for Console {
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

/// Waits for everything printed so far to leave the UART, so that a reset does not cut it off.
pub fn drain() {
    const EVERYTHING_SENT: u8 = 0x40;
    for _ in 0..1_000_000 {
        if read(LINE_STATUS) & EVERYTHING_SENT != 0 {
            break;
        }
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
    let _ = Console.write_fmt(args);
    LOCK.store(false, Ordering::Release);
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => { $crate::serial::print(format_args!("{}\n", format_args!($($arg)*))) };
}
