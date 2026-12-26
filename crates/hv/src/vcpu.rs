//! One partition on one core: VMCS setup, launch and the exit handler.
//!
//! The handler is deliberately almost empty. CPUID exits unconditionally on Intel and is emulated,
//! VMCALL carries three lifecycle markers, and an NMI is how the housekeeping core stops a partition.
//! Every other exit means the partition tried something outside its plan, so it is stopped for good.
use crate::arch::{self, cpuid, rdmsr};
use crate::cpu::{self, PerCore};
use crate::firmware::MAX_CORES;
use crate::vmx::{self, field};
use crate::{Inject, injected, println};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};
use synthetos_abi::{self as abi, BOOT_INFO, PAGE_TABLES, PRIVATE_VA, STACK_TOP};
use synthetos_plan::EptTables;

#[repr(C, align(4096))]
struct Page([u8; 4096]);

static VMXON: PerCore<Page> = PerCore::new([const { UnsafeCell::new(Page([0; 4096])) }; MAX_CORES]);
static VMCS: PerCore<Page> = PerCore::new([const { UnsafeCell::new(Page([0; 4096])) }; MAX_CORES]);
static MSR_BITMAP: PerCore<Page> = PerCore::new([const { UnsafeCell::new(Page([0xff; 4096])) }; MAX_CORES]);
pub static EPT: PerCore<EptTables> = PerCore::new([const { UnsafeCell::new(EptTables::new()) }; MAX_CORES]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum State {
    Idle,
    Running,
    Done,
    Killed,
    Failed,
}

/// `Status::hot_start` while no measured window is open.
const NO_WINDOW: u64 = u64::MAX;

/// Written by the partition's core, read by the housekeeping core.
pub struct Status {
    state: AtomicU64,
    pub code: AtomicU64,
    pub exits: AtomicU64,
    pub cpuid_exits: AtomicU64,
    /// Interrupts pending on the core at launch.
    pub pending: AtomicU64,
    pub hot_start: AtomicU64,
    pub hot_exits: AtomicU64,
    pub hot_windows: AtomicU64,
    pub reason: AtomicU64,
    pub qualification: AtomicU64,
    pub guest_physical: AtomicU64,
    pub rip: AtomicU64,
}

impl Status {
    const fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            code: AtomicU64::new(0),
            exits: AtomicU64::new(0),
            cpuid_exits: AtomicU64::new(0),
            pending: AtomicU64::new(0),
            hot_start: AtomicU64::new(NO_WINDOW),
            hot_exits: AtomicU64::new(0),
            hot_windows: AtomicU64::new(0),
            reason: AtomicU64::new(0),
            qualification: AtomicU64::new(0),
            guest_physical: AtomicU64::new(0),
            rip: AtomicU64::new(0),
        }
    }

    pub fn state(&self) -> State {
        match self.state.load(Ordering::Acquire) {
            0 => State::Idle,
            1 => State::Running,
            2 => State::Done,
            3 => State::Killed,
            _ => State::Failed,
        }
    }

    /// Only for the housekeeping core, and only while the partition's core is waiting for work.
    pub fn reset(&self) {
        // Destructured so that a new field cannot be forgotten here.
        let Self { state: _, code, exits, cpuid_exits, pending, hot_start, hot_exits, hot_windows, reason, qualification, guest_physical, rip } = self;
        for field in [code, exits, cpuid_exits, pending, hot_exits, hot_windows, reason, qualification, guest_physical, rip] {
            field.store(0, Ordering::Relaxed);
        }
        hot_start.store(NO_WINDOW, Ordering::Relaxed);
        self.set(State::Idle);
    }

    fn set(&self, state: State) {
        self.state.store(state as u64, Ordering::Release);
    }
}

pub static STATUS: [Status; MAX_CORES] = [const { Status::new() }; MAX_CORES];

/// Guest registers as pushed by `vm_exit_stub`, followed by the core index stored at HOST_RSP.
#[repr(C)]
pub struct Registers {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rdi: u64,
    rsi: u64,
    rbp: u64,
    rbx: u64,
    rdx: u64,
    rcx: u64,
    rax: u64,
    core: u64,
}

unsafe extern "C" {
    fn vm_exit_stub();
    fn vm_launch(boot_info: u64) -> !;
    fn await_next_partition(core: usize, stack: u64) -> !;
}

/// MSRs a partition may touch directly. Everything else exits and stops it. Notably absent: the
/// x2APIC ICR (0x830). With it a partition could send INIT to another partition's core.
const MSR_READ_WRITE: &[(u32, u32)] = &[
    (0xC1, 0xC8),               // general-purpose performance counters
    (0x174, 0x176),             // SYSENTER
    (0x186, 0x18D),             // event selectors
    (0x309, 0x30C),             // fixed counters
    (0x38D, 0x390),             // counter control
    (0x6E0, 0x6E0),             // TSC deadline
    (0x808, 0x808),             // TPR
    (0x80B, 0x80B),             // EOI
    (0x832, 0x832),             // LVT timer
    (0x838, 0x838),             // timer initial count
    (0x83E, 0x83F),             // timer divide, self-IPI
    (0xC000_0080, 0xC000_0084), // EFER, SYSCALL
    (0xC000_0100, 0xC000_0103), // FS, GS, kernel GS, TSC_AUX
];
const MSR_READ_ONLY: &[(u32, u32)] = &[(0x10, 0x10), (0xE7, 0xE8), (0x802, 0x802), (0x839, 0x839)];

fn open_msrs(bitmap: &mut [u8; 4096], ranges: &[(u32, u32)], base: usize) {
    for msr in ranges.iter().flat_map(|&(first, last)| first..=last) {
        let half = if msr >= 0xC000_0000 { 0x400 } else { 0 };
        let bit = (msr & 0x1fff) as usize;
        bitmap[base + half + bit / 8] &= !(1 << (bit % 8));
    }
}

pub struct Launch {
    pub core: usize,
    pub entry: u64,
    pub private_pa: u64,
}

/// Enables VT-x on this core. Once per core, before its first partition.
pub fn enter_root(core: usize) -> Result<(), &'static str> {
    // SAFETY: the page belongs to this core.
    unsafe { vmx::enter_root(VMXON.get(core).cast()) }
}

/// Turns this core over to its partition for good.
pub fn run(launch: &Launch) -> ! {
    let status = &STATUS[launch.core];
    let result = prepare(launch);
    if let Err(why) = result {
        // In this order: once housekeeping sees the failure it resets the machine.
        println!("ERROR core {}: {why}", launch.core);
        status.set(State::Failed);
        arch::halt_forever();
    }
    status.pending.store(cpu::pending_interrupts().into(), Ordering::Relaxed);
    status.set(State::Running);
    // SAFETY: `prepare` loaded a complete VMCS whose EPT confines the guest to its plan.
    unsafe { vm_launch(PRIVATE_VA + BOOT_INFO) }
}

fn prepare(launch: &Launch) -> Result<(), &'static str> {
    let core = launch.core;
    // SAFETY: these per-core pages belong to this core.
    let bitmap = unsafe {
        vmx::load_vmcs(VMCS.get(core).cast())?;
        &mut (*MSR_BITMAP.get(core)).0
    };
    open_msrs(bitmap, MSR_READ_WRITE, 0);
    open_msrs(bitmap, MSR_READ_WRITE, 0x800);
    open_msrs(bitmap, MSR_READ_ONLY, 0);
    if vmx::has_user_wait() {
        // SAFETY: 0 = no operating-system cap on UMWAIT duration, C0.2 allowed.
        unsafe { arch::wrmsr(arch::UMWAIT_CONTROL, 0) };
    }
    cpu::tune();
    write_controls(core)?;
    write_guest(launch)?;
    write_host(core)?;
    vmx::flush_ept();
    Ok(())
}

fn write_all(fields: &[(u64, u64)]) -> Result<(), &'static str> {
    fields.iter().try_for_each(|&(f, v)| vmx::write(f, v))
}

fn write_controls(core: usize) -> Result<(), &'static str> {
    let c = vmx::Controls::negotiate()?;
    // SAFETY: the EPT was built and audited before this core started.
    let ept = unsafe { (*EPT.get(core)).eptp() };
    // Bits the guest may not change: any attempt exits and ends the partition. Partitions live in 64-bit
    // mode for good, and turning caching off would slow every partition down.
    const CR0_PE_NE_PG: u64 = 1 | 1 << 5 | 1 << 31;
    const CR0_CACHE_BITS: u64 = 3 << 29;
    const CR4_PAE: u64 = 1 << 5;
    write_all(&[
        (field::PIN, c.pin.into()),
        (field::PROC, c.proc.into()),
        (field::PROC2, c.proc2.into()),
        (field::EXIT, c.exit.into()),
        (field::ENTRY, c.entry.into()),
        (field::VPID, core as u64 + 1),
        (field::EPT_POINTER, ept),
        (field::MSR_BITMAP, MSR_BITMAP.get(core) as u64),
        (field::EXCEPTIONS, 0),
        (field::CR3_TARGETS, 0),
        (field::EXIT_MSR_STORES, 0),
        (field::EXIT_MSR_LOADS, 0),
        (field::ENTRY_MSR_LOADS, 0),
        (field::ENTRY_EVENT, 0),
        (field::CR0_MASK, CR0_PE_NE_PG | CR0_CACHE_BITS),
        (field::CR0_SHADOW, CR0_PE_NE_PG),
        (field::CR4_MASK, CR4_PAE | vmx::CR4_VMXE),
        (field::CR4_SHADOW, CR4_PAE),
    ])
}

fn write_guest(launch: &Launch) -> Result<(), &'static str> {
    const FLAT_CODE: u64 = 0xA09B;
    const FLAT_DATA: u64 = 0xC093;
    const BUSY_TSS: u64 = 0x8B;
    const UNUSABLE: u64 = 0x1_0000;
    // Order follows the VMCS: ES CS SS DS FS GS LDTR TR.
    let access = [FLAT_DATA, FLAT_CODE, FLAT_DATA, FLAT_DATA, FLAT_DATA, FLAT_DATA, UNUSABLE, BUSY_TSS];
    let selectors = [cpu::DATA, cpu::CODE, cpu::DATA, cpu::DATA, cpu::DATA, cpu::DATA, 0, cpu::TSS];
    for (i, (access, selector)) in access.into_iter().zip(selectors).enumerate() {
        let i = i as u64 * 2;
        let limit = if access == BUSY_TSS { 103 } else { 0xffff_ffff };
        write_all(&[(field::GUEST_ES + i, selector.into()), (field::GUEST_ES_LIMIT + i, limit), (field::GUEST_ES_ACCESS + i, access), (field::GUEST_ES_BASE + i, 0)])?;
    }
    const EFER_SCE_LME_LMA_NXE: u64 = 0xD01;
    const CR4_PAE_FXSR_XMM: u64 = 1 << 5 | 1 << 9 | 1 << 10;
    write_all(&[
        (field::GUEST_CR0, 0x8001_0033),
        (field::GUEST_CR3, launch.private_pa + PAGE_TABLES),
        (field::GUEST_CR4, (CR4_PAE_FXSR_XMM | vmx::CR4_VMXE | rdmsr(vmx::CR4_FIXED0)) & rdmsr(vmx::CR4_FIXED1)),
        (field::GUEST_EFER, EFER_SCE_LME_LMA_NXE),
        (field::GUEST_RIP, launch.entry),
        (field::GUEST_RSP, PRIVATE_VA + STACK_TOP - 8),
        (field::GUEST_RFLAGS, 2),
        (field::GUEST_DR7, 0x400),
        (field::GUEST_GDTR_BASE, 0),
        (field::GUEST_GDTR_LIMIT, 0),
        (field::GUEST_IDTR_BASE, 0),
        (field::GUEST_IDTR_LIMIT, 0),
        (field::GUEST_INTERRUPTIBILITY, 0),
        (field::GUEST_ACTIVITY, 0),
        (field::GUEST_PENDING_DEBUG, 0),
        (field::GUEST_SYSENTER_CS, 0),
        (field::GUEST_SYSENTER_ESP, 0),
        (field::GUEST_SYSENTER_EIP, 0),
        (field::GUEST_DEBUGCTL, 0),
        (field::LINK_POINTER, u64::MAX),
    ])
}

fn write_host(core: usize) -> Result<(), &'static str> {
    // HOST_RSP is 8 below a 16-byte boundary so the stub's 15 pushes leave the stack aligned.
    let rsp = cpu::stack_top(core) - 8;
    // SAFETY: top of this core's own stack, which `run` never returns into once launched.
    unsafe { (rsp as *mut u64).write_volatile(core as u64) };
    write_all(&[
        (field::HOST_CR0, arch::cr0()),
        (field::HOST_CR3, arch::cr3()),
        (field::HOST_CR4, arch::cr4()),
        (field::HOST_EFER, rdmsr(arch::EFER)),
        (field::HOST_CS, if injected(core) == Inject::BadHostState { 0 } else { cpu::CODE.into() }),
        (field::HOST_SS, cpu::DATA.into()),
        (field::HOST_DS, cpu::DATA.into()),
        (field::HOST_ES, cpu::DATA.into()),
        (field::HOST_FS, 0),
        (field::HOST_GS, 0),
        (field::HOST_TR, cpu::TSS.into()),
        (field::HOST_FS_BASE, 0),
        (field::HOST_GS_BASE, 0),
        (field::HOST_TR_BASE, cpu::tss_base(core)),
        (field::HOST_GDTR_BASE, cpu::gdt_base(core)),
        (field::HOST_IDTR_BASE, cpu::idt_base(core)),
        (field::HOST_SYSENTER_CS, 0),
        (field::HOST_SYSENTER_ESP, 0),
        (field::HOST_SYSENTER_EIP, 0),
        (field::HOST_RSP, rsp),
        (field::HOST_RIP, vm_exit_stub as *const () as u64),
    ])
}

const REASON_CPUID: u64 = 10;
const REASON_VMCALL: u64 = 18;

#[unsafe(no_mangle)]
extern "C" fn vm_exit_handler(regs: &mut Registers) {
    let status = &STATUS[regs.core as usize];
    let exits = status.exits.fetch_add(1, Ordering::Relaxed) + 1;
    let reason = vmx::read(field::REASON);
    let window = status.hot_start.load(Ordering::Relaxed);
    match (reason & 0xffff, regs.rax) {
        (REASON_CPUID, _) => {
            status.cpuid_exits.fetch_add(1, Ordering::Relaxed);
            emulate_cpuid(regs);
        }
        // Markers out of order fall through to `kill`, so a guest cannot fake a clean window.
        (REASON_VMCALL, abi::HYPERCALL_HOT_BEGIN) if window == NO_WINDOW => status.hot_start.store(exits, Ordering::Relaxed),
        (REASON_VMCALL, abi::HYPERCALL_HOT_END) if window != NO_WINDOW => {
            // Exits strictly between the two markers.
            status.hot_exits.fetch_add(exits - window - 1, Ordering::Relaxed);
            status.hot_windows.fetch_add(1, Ordering::Relaxed);
            status.hot_start.store(NO_WINDOW, Ordering::Relaxed);
        }
        // Success may not be claimed with a window still open; a failing guest may stop at any point.
        (REASON_VMCALL, abi::HYPERCALL_DONE) if window == NO_WINDOW || regs.rbx != 0 => {
            status.code.store(regs.rbx, Ordering::Relaxed);
            retire(regs.core as usize, State::Done);
        }
        _ => kill(regs.core as usize, reason),
    }
    let next = vmx::read(field::GUEST_RIP) + vmx::read(field::INSTRUCTION_LENGTH);
    let _ = vmx::write(field::GUEST_RIP, next);
}

fn kill(core: usize, reason: u64) -> ! {
    let status = &STATUS[core];
    status.reason.store(reason, Ordering::Relaxed);
    status.qualification.store(vmx::read(field::QUALIFICATION), Ordering::Relaxed);
    status.guest_physical.store(vmx::read(field::GUEST_PHYSICAL), Ordering::Relaxed);
    status.rip.store(vmx::read(field::GUEST_RIP), Ordering::Relaxed);
    retire(core, State::Killed)
}

/// Publishes the outcome and sends the core back for more work. Publishing is the last time it touches
/// anything of the partition's, because the housekeeping core may then reuse the memory.
///
/// Registers the guest could write directly (SYSCALL MSRs, counters, the timer) are not scrubbed. Reusing
/// a core is for test suites; a deployed partition keeps its core until reset.
fn retire(core: usize, state: State) -> ! {
    STATUS[core].set(state);
    // SAFETY: drops this core's exit-handling frames and starts over on its own stack.
    unsafe { await_next_partition(core, cpu::stack_top(core)) }
}

fn emulate_cpuid(regs: &mut Registers) {
    let leaf = regs.rax as u32;
    let mut out = match leaf {
        0x4000_0000 => [0x4000_0000, u32::from_le_bytes(*b"Synt"), u32::from_le_bytes(*b"hetO"), u32::from_le_bytes(*b"S HV")],
        _ => cpuid(leaf, regs.rcx as u32),
    };
    if leaf == 1 {
        out[2] = out[2] & !(1 << 5) | 1 << 31; // hide VT-x, admit to a hypervisor
    }
    [regs.rax, regs.rbx, regs.rcx, regs.rdx] = out.map(u64::from);
}

#[unsafe(no_mangle)]
extern "C" fn vm_launch_failed() -> ! {
    crate::fatal(format_args!("VMLAUNCH failed, VM-instruction error {}", vmx::read(field::INSTRUCTION_ERROR)))
}

#[unsafe(no_mangle)]
extern "C" fn vm_resume_failed() -> ! {
    crate::fatal(format_args!("VMRESUME failed, VM-instruction error {}", vmx::read(field::INSTRUCTION_ERROR)))
}

pub fn reason_name(reason: u64) -> &'static str {
    if reason >> 31 != 0 {
        return "entry_failure";
    }
    match reason & 0xffff {
        0 => "nmi_or_exception",
        2 => "triple_fault",
        3 => "init_signal",
        10 => "cpuid",
        13 => "invd",
        18 => "vmcall",
        19..=27 => "vmx_instruction",
        28 => "control_register",
        30 => "port_io",
        31 => "rdmsr",
        32 => "wrmsr",
        48 => "ept_violation",
        49 => "ept_misconfiguration",
        54 => "wbinvd",
        55 => "xsetbv",
        _ => "other",
    }
}
