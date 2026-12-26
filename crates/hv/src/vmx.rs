//! VT-x primitives: VMCS access, field encodings and control-word negotiation.
use crate::arch::{self, cpuid, rdmsr, wrmsr};
use core::arch::asm;

pub const FEATURE_CONTROL: u32 = 0x3A;
pub const BASIC: u32 = 0x480;
pub const CR0_FIXED0: u32 = 0x486;
pub const CR0_FIXED1: u32 = 0x487;
pub const CR4_FIXED0: u32 = 0x488;
pub const CR4_FIXED1: u32 = 0x489;
pub const PROC2_CAP: u32 = 0x48B;
pub const TRUE_PIN_CAP: u32 = 0x48D;
pub const TRUE_PROC_CAP: u32 = 0x48E;
pub const TRUE_EXIT_CAP: u32 = 0x48F;
pub const TRUE_ENTRY_CAP: u32 = 0x490;

/// VMCS field encodings. The eight guest segments are laid out in ES CS SS DS FS GS LDTR TR order, two
/// apart, so only the ES encoding of each group is named.
pub mod field {
    macro_rules! fields { ($($name:ident = $value:literal,)*) => { $(pub const $name: u64 = $value;)* } }
    fields! {
        VPID = 0x0000, GUEST_ES = 0x0800,
        HOST_ES = 0x0C00, HOST_CS = 0x0C02, HOST_SS = 0x0C04, HOST_DS = 0x0C06, HOST_FS = 0x0C08, HOST_GS = 0x0C0A, HOST_TR = 0x0C0C,
        MSR_BITMAP = 0x2004, EPT_POINTER = 0x201A, GUEST_PHYSICAL = 0x2400,
        LINK_POINTER = 0x2800, GUEST_DEBUGCTL = 0x2802, GUEST_EFER = 0x2806, HOST_EFER = 0x2C02,
        PIN = 0x4000, PROC = 0x4002, EXCEPTIONS = 0x4004, CR3_TARGETS = 0x400A, EXIT = 0x400C,
        EXIT_MSR_STORES = 0x400E, EXIT_MSR_LOADS = 0x4010, ENTRY = 0x4012, ENTRY_MSR_LOADS = 0x4014,
        ENTRY_EVENT = 0x4016, PROC2 = 0x401E, INSTRUCTION_ERROR = 0x4400, REASON = 0x4402, INSTRUCTION_LENGTH = 0x440C,
        GUEST_ES_LIMIT = 0x4800, GUEST_GDTR_LIMIT = 0x4810, GUEST_IDTR_LIMIT = 0x4812, GUEST_ES_ACCESS = 0x4814,
        GUEST_INTERRUPTIBILITY = 0x4824, GUEST_ACTIVITY = 0x4826, GUEST_SYSENTER_CS = 0x482A, HOST_SYSENTER_CS = 0x4C00,
        CR0_MASK = 0x6000, CR4_MASK = 0x6002, CR0_SHADOW = 0x6004, CR4_SHADOW = 0x6006, QUALIFICATION = 0x6400,
        GUEST_CR0 = 0x6800, GUEST_CR3 = 0x6802, GUEST_CR4 = 0x6804, GUEST_ES_BASE = 0x6806, GUEST_GDTR_BASE = 0x6816,
        GUEST_IDTR_BASE = 0x6818, GUEST_DR7 = 0x681A, GUEST_RSP = 0x681C, GUEST_RIP = 0x681E, GUEST_RFLAGS = 0x6820,
        GUEST_PENDING_DEBUG = 0x6822, GUEST_SYSENTER_ESP = 0x6824, GUEST_SYSENTER_EIP = 0x6826,
        HOST_CR0 = 0x6C00, HOST_CR3 = 0x6C02, HOST_CR4 = 0x6C04, HOST_FS_BASE = 0x6C06, HOST_GS_BASE = 0x6C08,
        HOST_TR_BASE = 0x6C0A, HOST_GDTR_BASE = 0x6C0C, HOST_IDTR_BASE = 0x6C0E, HOST_SYSENTER_ESP = 0x6C10,
        HOST_SYSENTER_EIP = 0x6C12, HOST_RSP = 0x6C14, HOST_RIP = 0x6C16,
    }
}

pub const CR4_VMXE: u64 = 1 << 13;

pub mod control {
    pub const PIN_NMI_EXITING: u32 = 1 << 3;
    pub const PROC_IO_EXITING: u32 = 1 << 24;
    pub const PROC_MSR_BITMAPS: u32 = 1 << 28;
    pub const PROC_SECONDARY: u32 = 1 << 31;
    pub const PROC2_EPT: u32 = 1 << 1;
    pub const PROC2_RDTSCP: u32 = 1 << 3;
    pub const PROC2_VPID: u32 = 1 << 5;
    pub const PROC2_WBINVD_EXITING: u32 = 1 << 6;
    pub const PROC2_INVPCID: u32 = 1 << 12;
    /// Without this bit UMWAIT, UMONITOR and TPAUSE raise #UD inside a partition.
    pub const PROC2_USER_WAIT: u32 = 1 << 26;
    pub const EXIT_HOST_64: u32 = 1 << 9;
    pub const EXIT_SAVE_EFER: u32 = 1 << 20;
    pub const EXIT_LOAD_EFER: u32 = 1 << 21;
    pub const ENTRY_LONG_MODE: u32 = 1 << 9;
    pub const ENTRY_LOAD_EFER: u32 = 1 << 15;
}

/// Controls that make the CPU leave the partition on ordinary operations. All must be off for the
/// zero-exit claim to hold, so they are checked rather than assumed.
const FORBIDDEN_PIN: u32 = 1 << 0; // external interrupts
const FORBIDDEN_PROC: u32 = 1 << 2 | 1 << 7 | 1 << 9 | 1 << 10 | 1 << 11 | 1 << 12 | 1 << 15 | 1 << 16 | 1 << 19 | 1 << 20 | 1 << 23 | 1 << 29 | 1 << 30;

pub struct Controls {
    pub pin: u32,
    pub proc: u32,
    pub proc2: u32,
    pub exit: u32,
    pub entry: u32,
}

/// Merges the wanted bits with those the CPU forces on, refusing if a wanted bit is unavailable.
fn negotiate(capability: u32, wanted: u32, what: &'static str) -> Result<u32, &'static str> {
    let cap = rdmsr(capability);
    let (must_be_one, may_be_one) = (cap as u32, (cap >> 32) as u32);
    if wanted & !may_be_one != 0 {
        return Err(what);
    }
    Ok(wanted | must_be_one)
}

pub fn has_user_wait() -> bool {
    cpuid(0, 0)[0] >= 7 && cpuid(7, 0)[2] & (1 << 5) != 0
}

impl Controls {
    pub fn negotiate() -> Result<Self, &'static str> {
        use control::*;
        if rdmsr(BASIC) & (1 << 55) == 0 {
            return Err("no TRUE control MSRs");
        }
        let user_wait = if has_user_wait() { PROC2_USER_WAIT } else { 0 };
        let proc2 = PROC2_EPT | PROC2_RDTSCP | PROC2_VPID | PROC2_WBINVD_EXITING | PROC2_INVPCID | user_wait;
        let controls = Self {
            pin: negotiate(TRUE_PIN_CAP, PIN_NMI_EXITING, "pin-based controls unavailable")?,
            proc: negotiate(TRUE_PROC_CAP, PROC_IO_EXITING | PROC_MSR_BITMAPS | PROC_SECONDARY, "processor controls unavailable")?,
            proc2: negotiate(PROC2_CAP, proc2, "EPT, VPID, INVPCID or user-wait unavailable")?,
            exit: negotiate(TRUE_EXIT_CAP, EXIT_HOST_64 | EXIT_SAVE_EFER | EXIT_LOAD_EFER, "exit controls unavailable")?,
            entry: negotiate(TRUE_ENTRY_CAP, ENTRY_LONG_MODE | ENTRY_LOAD_EFER, "entry controls unavailable")?,
        };
        if controls.pin & FORBIDDEN_PIN != 0 || controls.proc & FORBIDDEN_PROC != 0 {
            return Err("CPU forces an exit that would break zero interposition");
        }
        Ok(controls)
    }
}

fn check(failed: bool, what: &'static str) -> Result<(), &'static str> {
    if failed { Err(what) } else { Ok(()) }
}

/// Enters VMX root operation on this core.
///
/// # Safety
/// `region` must be a 4 KiB-aligned page used for nothing else.
pub unsafe fn enter_root(region: *mut u32) -> Result<(), &'static str> {
    if cpuid(1, 0)[2] & (1 << 5) == 0 {
        return Err("CPU has no VT-x");
    }
    let feature = rdmsr(FEATURE_CONTROL);
    match (feature & 1 != 0, feature & 4 != 0) {
        (true, false) => return Err("firmware locked VT-x off"),
        (true, true) => {}
        // SAFETY: the MSR is unlocked, so this enables VMXON outside SMX and locks the setting.
        (false, _) => unsafe { wrmsr(FEATURE_CONTROL, feature | 5) },
    }
    // SAFETY: applies the CR bits VMX operation requires, then VMXON on a private region.
    unsafe {
        arch::set_cr0((arch::cr0() | rdmsr(CR0_FIXED0)) & rdmsr(CR0_FIXED1));
        arch::set_cr4((arch::cr4() | CR4_VMXE | rdmsr(CR4_FIXED0)) & rdmsr(CR4_FIXED1));
        region.write_volatile(rdmsr(BASIC) as u32 & 0x7fff_ffff);
        let pa = region as u64;
        let failed: u8;
        asm!("vmxon [{}]", "setbe {}", in(reg) &pa, out(reg_byte) failed);
        check(failed != 0, "VMXON failed")
    }
}

/// Initialises and loads a VMCS. The first VMCLEAR makes the CPU let go of a VMCS left from an earlier
/// partition, whose memory may not be written while active. The second initialises the region once it
/// carries its revision identifier, which is the order the manual asks for.
///
/// # Safety
/// `region` must be a 4 KiB-aligned page owned by this core.
pub unsafe fn load_vmcs(region: *mut u32) -> Result<(), &'static str> {
    // SAFETY: per the function contract; this core is in VMX root operation.
    unsafe {
        vmclear(region)?;
        region.write_volatile(rdmsr(BASIC) as u32 & 0x7fff_ffff);
        vmclear(region)?;
        let pa = region as u64;
        let failed: u8;
        asm!("vmptrld [{}]", "setbe {}", in(reg) &pa, out(reg_byte) failed);
        check(failed != 0, "VMPTRLD failed")
    }
}

unsafe fn vmclear(region: *mut u32) -> Result<(), &'static str> {
    let pa = region as u64;
    let failed: u8;
    // SAFETY: as for `load_vmcs`.
    unsafe { asm!("vmclear [{}]", "setbe {}", in(reg) &pa, out(reg_byte) failed) };
    check(failed != 0, "VMCLEAR failed")
}

pub fn read(field: u64) -> u64 {
    let value;
    // SAFETY: a VMCS is current on every core that calls this; VMREAD has no side effects.
    unsafe { asm!("vmread {}, {}", out(reg) value, in(reg) field, options(nostack)) };
    value
}

pub fn write(field: u64, value: u64) -> Result<(), &'static str> {
    let failed: u8;
    // SAFETY: only changes this core's VMCS; bad values are rejected at VM entry.
    unsafe { asm!("vmwrite {}, {}", "setbe {}", in(reg) field, in(reg) value, out(reg_byte) failed, options(nostack)) };
    check(failed != 0, "VMWRITE to an unsupported field")
}

/// Drops all cached EPT translations on this core.
pub fn flush_ept() {
    let descriptor = [0u64; 2];
    // SAFETY: all-context INVEPT only discards cached translations.
    unsafe { asm!("invept {}, [{}]", in(reg) 2u64, in(reg) &descriptor, options(nostack)) };
}
