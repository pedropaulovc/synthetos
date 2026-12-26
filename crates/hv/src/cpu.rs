//! Per-core state: descriptor tables, stacks, startup IPIs and x2APIC.
use crate::arch::{self, cpuid, rdmsr, wrmsr};
use crate::firmware::MAX_CORES;
use core::arch::asm;
use core::cell::UnsafeCell;
use core::ptr::{addr_of_mut, copy_nonoverlapping};
use core::sync::atomic::{AtomicBool, Ordering};

pub const CODE: u16 = 0x08;
pub const DATA: u16 = 0x10;
pub const TSS: u16 = 0x18;
const STACK_BYTES: usize = 32 * 1024;
const TRAMPOLINE: u64 = 0x8000;

unsafe extern "C" {
    static trampoline_start: u8;
    static trampoline_end: u8;
    static exception_stubs: u8;
    static mut ap_boot_stack: u64;
    static mut ap_boot_core: u64;
}

/// Data owned by one core, reachable from others only before that core starts.
#[repr(transparent)]
pub struct PerCore<T>([UnsafeCell<T>; MAX_CORES]);

// SAFETY: by convention each element is touched only by its own core once that core is running.
unsafe impl<T> Sync for PerCore<T> {}

impl<T> PerCore<T> {
    pub const fn new(cells: [UnsafeCell<T>; MAX_CORES]) -> Self {
        Self(cells)
    }

    pub fn get(&self, core: usize) -> *mut T {
        self.0[core].get()
    }
}

#[repr(C, align(4096))]
struct Stack([u8; STACK_BYTES]);

#[repr(C, align(16))]
struct Descriptors {
    gdt: [u64; 5],
    tss: [u32; 26],
}

static STACKS: PerCore<Stack> = PerCore::new([const { UnsafeCell::new(Stack([0; STACK_BYTES])) }; MAX_CORES]);
static NMI_STACKS: PerCore<Stack> = PerCore::new([const { UnsafeCell::new(Stack([0; STACK_BYTES])) }; MAX_CORES]);
static DESCRIPTORS: PerCore<Descriptors> = PerCore::new([const { UnsafeCell::new(Descriptors { gdt: [0; 5], tss: [0; 26] }) }; MAX_CORES]);
static IDT: PerCore<[u128; 32]> = PerCore::new([const { UnsafeCell::new([0; 32]) }; MAX_CORES]);
static ONLINE: [AtomicBool; MAX_CORES] = [const { AtomicBool::new(false) }; MAX_CORES];

#[repr(C, packed)]
struct TableRegister {
    limit: u16,
    base: u64,
}

pub fn stack_top(core: usize) -> u64 {
    STACKS.get(core) as u64 + STACK_BYTES as u64
}

pub fn tss_base(core: usize) -> u64 {
    // SAFETY: only takes the address of the field.
    unsafe { addr_of_mut!((*DESCRIPTORS.get(core)).tss) as u64 }
}

pub fn gdt_base(core: usize) -> u64 {
    // SAFETY: only takes the address of the field.
    unsafe { addr_of_mut!((*DESCRIPTORS.get(core)).gdt) as u64 }
}

pub fn idt_base(core: usize) -> u64 {
    IDT.get(core) as u64
}

/// Gives this core its own GDT, TSS and IDT, and switches its local APIC to x2APIC mode.
pub fn init(core: usize) {
    let tss = tss_base(core);
    // SAFETY: called once per core on that core; the tables are static and correctly formed.
    unsafe {
        let d = &mut *DESCRIPTORS.get(core);
        let nmi_stack = NMI_STACKS.get(core) as u64 + STACK_BYTES as u64;
        d.tss[9] = nmi_stack as u32; // IST1
        d.tss[10] = (nmi_stack >> 32) as u32;
        d.tss[25] = 104 << 16; // no I/O bitmap
        d.gdt = [0, 0x00AF_9B00_0000_FFFF, 0x00CF_9300_0000_FFFF, tss_descriptor(tss), tss >> 32];
        let gdtr = TableRegister { limit: 39, base: gdt_base(core) };
        asm!(
            "lgdt [{gdtr}]",
            "push {code}", "lea {t}, [rip + 2f]", "push {t}", "retfq", "2:",
            "mov ds, {data:x}", "mov es, {data:x}", "mov ss, {data:x}",
            "ltr {tss:x}",
            gdtr = in(reg) &raw const gdtr, code = const CODE as i32, t = out(reg) _,
            data = in(reg) DATA, tss = in(reg) TSS,
        );
        let idt = &mut *IDT.get(core);
        for (vector, gate) in idt.iter_mut().enumerate() {
            let handler = (&raw const exception_stubs) as u64 + vector as u64 * 16;
            *gate = interrupt_gate(handler, u8::from(vector == 2 || vector == 8));
        }
        let idtr = TableRegister { limit: 511, base: idt_base(core) };
        asm!("lidt [{}]", in(reg) &raw const idtr);
        wrmsr(arch::APIC_BASE, rdmsr(arch::APIC_BASE) | 0xC00);
        wrmsr(arch::X2APIC_SVR, 0x1FF);
    }
}

fn tss_descriptor(base: u64) -> u64 {
    103 | (base & 0xff_ffff) << 16 | 0x89 << 40 | (base >> 24 & 0xff) << 56
}

fn interrupt_gate(handler: u64, ist: u8) -> u128 {
    let low = handler & 0xffff | u64::from(CODE) << 16 | u64::from(ist) << 32 | 0x8E << 40 | (handler >> 16 & 0xffff) << 48;
    u128::from(low) | u128::from(handler >> 32) << 64
}

pub fn has_x2apic() -> bool {
    arch::cpuid(1, 0)[2] & (1 << 21) != 0
}

/// Identifies the physical core behind an x2APIC ID by dropping the hyperthread bits.
pub fn physical_core(apic_id: u32) -> u32 {
    const TOPOLOGY: u32 = 0xB;
    const HYPERTHREAD_LEVEL: u32 = 1;
    if arch::cpuid(0, 0)[0] < TOPOLOGY {
        return apic_id;
    }
    // Subleaves list the levels, ending with type 0. Only the hyperthread level's shift is wanted.
    let kind = |level: &[u32; 4]| (level[2] >> 8) & 0xff;
    let mut levels = (0..8).map(|subleaf| arch::cpuid(TOPOLOGY, subleaf)).take_while(|level| kind(level) != 0);
    let shift = levels.find(|level| kind(level) == HYPERTHREAD_LEVEL).map_or(0, |level| level[0] & 0x1f);
    apic_id >> shift
}

/// Sends an interprocessor interrupt. In x2APIC mode the ICR write is not ordered after earlier stores,
/// so without the fences the target could start before it can see what was written for it.
fn send_ipi(apic_id: u32, command: u64) {
    // SAFETY: callers pass only INIT, startup or NMI commands aimed at a single core.
    unsafe {
        asm!("mfence", "lfence", options(nostack, preserves_flags));
        wrmsr(arch::X2APIC_ICR, (u64::from(apic_id) << 32) | command);
    }
}

/// Makes the target either leave its partition or run the host NMI handler.
pub fn send_nmi(apic_id: u32) {
    send_ipi(apic_id, 0x4400);
}

/// At least the 10 ms the architecture asks for, on any clock up to 6 GHz.
const INIT_SETTLE_CYCLES: u64 = 60_000_000;

/// INIT-SIPI-SIPI, then waits for the core to report in.
pub fn start(core: usize, apic_id: u32) -> Result<(), &'static str> {
    // SAFETY: low memory at 0x8000 is conventional RAM reserved for the trampoline; no core is
    // executing it because cores are started strictly one at a time.
    unsafe {
        let start = &raw const trampoline_start;
        let len = (&raw const trampoline_end) as usize - start as usize;
        copy_nonoverlapping(start, TRAMPOLINE as *mut u8, len);
        ap_boot_stack = stack_top(core);
        ap_boot_core = core as u64;
    }
    send_ipi(apic_id, 0x4500);
    arch::spin_cycles(INIT_SETTLE_CYCLES);
    for _ in 0..2 {
        send_ipi(apic_id, 0x4600 | TRAMPOLINE >> 12);
        let started = arch::tsc();
        while arch::tsc() - started < 100_000_000 {
            if ONLINE[core].load(Ordering::Acquire) {
                return Ok(());
            }
            core::hint::spin_loop();
        }
    }
    Err("core did not answer its startup IPI")
}

pub fn report_online(core: usize) {
    ONLINE[core].store(true, Ordering::Release);
}

const UNCORE_LIMIT: u32 = 0x620;
const UNCORE_CURRENT: u32 = 0x621;

/// Mesh clock now, and its allowed range, in units of 100 MHz.
#[derive(Debug)]
#[allow(dead_code)] // read through Debug
pub struct Uncore {
    now: u64,
    min: u64,
    max: u64,
}

/// These registers exist on Sapphire Rapids and Emerald Rapids servers, but not in an emulator that copies the CPU
/// model, so they are read only when the command line asks.
pub fn uncore() -> Uncore {
    let limit = rdmsr(UNCORE_LIMIT);
    Uncore { now: rdmsr(UNCORE_CURRENT) & 0x7f, min: limit >> 8 & 0x7f, max: limit & 0x7f }
}

/// Holds the mesh at its maximum clock until reset.
pub fn pin_uncore() {
    let limit = rdmsr(UNCORE_LIMIT);
    let max = limit & 0x7f;
    // SAFETY: the minimum may be anything up to the maximum. Everything else stays as the firmware set it.
    unsafe { wrmsr(UNCORE_LIMIT, limit & !0x7f00 | max << 8) };
}

const MCU_OPT_CTRL: u32 = 0x123;
const IGNORE_UMONITOR: u64 = 1 << 6;

static UMONITOR_ALLOWED: AtomicBool = AtomicBool::new(false);
static TURBO_ALLOWED: AtomicBool = AtomicBool::new(false);

/// What this CPU does with UMONITOR.
#[derive(Debug, PartialEq, Eq)]
pub enum Umonitor {
    /// The CPU has no switch for it, so it does what the manual says.
    Works,
    /// The switch exists and is set to watch.
    SwitchedOn,
    /// It arms nothing, so UMWAIT returns at once. Microcode for Sapphire Rapids and later servers sets this by
    /// default, because arming too many addresses slows every core (Intel document 826393).
    Ignored,
}

pub fn umonitor() -> Umonitor {
    const ARCH_CAPABILITIES: u32 = 0x10A;
    let has_capabilities = cpuid(0, 0)[0] >= 7 && cpuid(7, 0)[3] & (1 << 29) != 0;
    if !has_capabilities || rdmsr(ARCH_CAPABILITIES) & (1 << 29) == 0 {
        return Umonitor::Works;
    }
    if rdmsr(MCU_OPT_CTRL) & IGNORE_UMONITOR == 0 { Umonitor::SwitchedOn } else { Umonitor::Ignored }
}

/// Lets partitions launched from now on arm the address monitor even where microcode turned it off.
pub fn allow_umonitor() {
    UMONITOR_ALLOWED.store(true, Ordering::Release);
}

/// Lets partitions launched from now on run above the nominal clock.
pub fn allow_turbo() {
    TURBO_ALLOWED.store(true, Ordering::Release);
}

/// Asks for the highest clock on this core. Nobody else will: Linux's frequency driver is gone, and firmware leaves
/// the core at its nominal clock.
/// Emulators that copy a CPU model claim these registers but do not have them, so this runs only when asked for.
fn request_turbo() {
    const PERF_CTL: u32 = 0x199;
    const TURBO_RATIO_LIMIT: u32 = 0x1AD;
    const PM_ENABLE: u32 = 0x770;
    const HWP_CAPABILITIES: u32 = 0x771;
    const HWP_REQUEST: u32 = 0x774;
    let power = if cpuid(0, 0)[0] >= 6 { cpuid(6, 0)[0] } else { 0 };
    let (has_turbo, has_hwp) = (power & (1 << 1) != 0, power & (1 << 7) != 0);
    if has_hwp && rdmsr(PM_ENABLE) & 1 != 0 {
        let highest = rdmsr(HWP_CAPABILITIES) & 0xff;
        // SAFETY: minimum and maximum both at the CPU's own highest level; the CPU still enforces its limits.
        unsafe { wrmsr(HWP_REQUEST, highest << 8 | highest) };
        return;
    }
    if has_turbo && cpuid(1, 0)[2] & (1 << 7) != 0 {
        // SAFETY: a ratio the CPU itself lists; it still enforces its power and thermal limits.
        unsafe { wrmsr(PERF_CTL, (rdmsr(TURBO_RATIO_LIMIT) & 0xff) << 8) };
    }
}

/// Each partition core calls this before a launch; both settings are per thread.
pub fn tune() {
    if TURBO_ALLOWED.load(Ordering::Acquire) {
        request_turbo();
    }
    if UMONITOR_ALLOWED.load(Ordering::Acquire) && umonitor() == Umonitor::Ignored {
        // SAFETY: the switch exists, and clearing it restores UMONITOR's documented behaviour.
        unsafe { wrmsr(MCU_OPT_CTRL, rdmsr(MCU_OPT_CTRL) & !IGNORE_UMONITOR) };
    }
}

/// Interrupts waiting in this core's local APIC. Partitions run with interrupts masked, so one would stay pending
/// for good, and a pending interrupt ends UMWAIT at once.
pub fn pending_interrupts() -> u32 {
    const X2APIC_IRR: u32 = 0x820;
    (0..8).map(|i| (rdmsr(X2APIC_IRR + i) as u32).count_ones()).sum()
}

/// The last resort for restarting a machine: an exception with no handler to take it.
pub fn triple_fault() -> ! {
    let nothing = TableRegister { limit: 0, base: 0 };
    // SAFETY: resetting the machine is the point.
    unsafe { asm!("lidt [{}]", "ud2", in(reg) &raw const nothing, options(noreturn)) }
}

/// Masks the legacy PICs so that nothing can interrupt any core.
pub fn silence_legacy_interrupts() {
    // SAFETY: masks all 8259 inputs.
    unsafe {
        arch::outb(0x21, 0xff);
        arch::outb(0xA1, 0xff);
    }
}
