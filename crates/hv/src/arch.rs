//! Thin wrappers over privileged instructions. Ring 0 only.
use core::arch::asm;

pub const EFER: u32 = 0xC000_0080;
pub const APIC_BASE: u32 = 0x1B;
pub const X2APIC_ID: u32 = 0x802;
pub const X2APIC_SVR: u32 = 0x80F;
pub const X2APIC_ICR: u32 = 0x830;
pub const UMWAIT_CONTROL: u32 = 0xE1;

pub fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: ring 0; a bad MSR index raises #GP, which the host IDT reports.
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack)) };
    (u64::from(hi) << 32) | u64::from(lo)
}

/// # Safety
/// The caller vouches for the architectural effect of the write.
pub unsafe fn wrmsr(msr: u32, value: u64) {
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nostack)) };
}

pub fn cpuid(leaf: u32, subleaf: u32) -> [u32; 4] {
    let r = core::arch::x86_64::__cpuid_count(leaf, subleaf);
    [r.eax, r.ebx, r.ecx, r.edx]
}

pub fn tsc() -> u64 {
    // SAFETY: RDTSC has no side effects.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// # Safety
/// Port I/O can reconfigure hardware.
pub unsafe fn outb(port: u16, value: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack)) };
}

pub fn inb(port: u16) -> u8 {
    let value;
    // SAFETY: only used on the UART status register and the PIC, whose reads are harmless.
    unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack)) };
    value
}

macro_rules! control_register {
    ($read:ident, $write:ident, $name:literal) => {
        pub fn $read() -> u64 {
            let value;
            // SAFETY: reading a control register has no side effects.
            unsafe { asm!(concat!("mov {}, ", $name), out(reg) value, options(nomem, nostack)) };
            value
        }
        /// # Safety
        /// The caller vouches for the new processor mode.
        #[allow(dead_code)]
        pub unsafe fn $write(value: u64) {
            unsafe { asm!(concat!("mov ", $name, ", {}"), in(reg) value, options(nostack)) };
        }
    };
}
control_register!(cr0, set_cr0, "cr0");
control_register!(cr3, set_cr3, "cr3");
control_register!(cr4, set_cr4, "cr4");

/// Turns off caching for the 2 MiB page holding `address`.
///
/// # Safety
/// Only before the other cores start, since they share these tables, and only for device registers below 4 GiB.
pub unsafe fn map_uncached(address: u64) {
    const CACHE_DISABLE_WRITE_THROUGH: u64 = 0x18;
    unsafe extern "C" {
        static mut boot_pds: [u64; 2048];
    }
    unsafe {
        let entry = (&raw mut boot_pds).cast::<u64>().add((address >> 21) as usize);
        entry.write_volatile(entry.read_volatile() | CACHE_DISABLE_WRITE_THROUGH);
        asm!("invlpg [{}]", in(reg) address, options(nostack));
    }
}

pub fn halt_forever() -> ! {
    loop {
        // SAFETY: parks the core; NMIs return here.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

pub fn spin_cycles(cycles: u64) {
    let start = tsc();
    while tsc().wrapping_sub(start) < cycles {
        core::hint::spin_loop();
    }
}
