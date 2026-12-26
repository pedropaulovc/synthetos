//! SynthetOS static partitioning hypervisor.
//!
//! Core 0 keeps house: it plans memory, starts the other cores, relays partition consoles to the
//! serial port and enforces the deadline. Every other core runs exactly one partition and is never
//! scheduled, preempted or interrupted.
#![no_std]
#![no_main]

mod arch;
mod cpu;
mod firmware;
mod loader;
mod serial;
mod vcpu;
mod vmx;

use core::arch::global_asm;
use core::fmt;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use firmware::{Firmware, MAX_CORES};
use synthetos_abi::{Attack, BootInfo, CONSOLE, Console, Role};
use synthetos_plan::{Extent, FRAME, Link, Plan, PlanError, audit};
use vcpu::{EPT, Launch, STATUS, State};

global_asm!(include_str!("boot.s"), options(att_syntax));

static GUEST: &[u8] = include_bytes!(env!("GUEST_ELF"));
const PARTITION_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PARTITIONS: usize = 3;

/// `[entry point, private physical base]` for each core, set before the core starts.
static LAUNCH: [[AtomicU64; 2]; MAX_CORES] = [const { [const { AtomicU64::new(0) }; 2] }; MAX_CORES];

/// Set when hypervisor code itself faults on any core. Isolation can no longer be trusted, so the
/// housekeeping core abandons the run.
static ABORT: AtomicBool = AtomicBool::new(false);

/// Deliberate hypervisor faults on core 1, to test that they are reported and never hang the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Inject {
    None,
    BadHostState,
    HostException,
}

static INJECT: AtomicU64 = AtomicU64::new(Inject::None as u64);

pub fn injected(core: usize) -> Inject {
    match INJECT.load(Ordering::Relaxed) {
        1 if core == 1 => Inject::BadHostState,
        2 if core == 1 => Inject::HostException,
        _ => Inject::None,
    }
}

unsafe extern "C" {
    static __image_end: u8;
}

#[unsafe(no_mangle)]
extern "C" fn bsp_main(info: u64, magic: u32) -> ! {
    serial::init();
    println!("SynthetOS hypervisor");
    // SAFETY: register values straight from the entry stub.
    let result = unsafe { Firmware::read(magic, info) }.and_then(|fw| supervise(&fw));
    let verdict = if result == Ok(()) { "ok" } else { "failed" };
    if let Err(why) = result {
        println!("ERROR {why}");
    }
    println!("RESULT {verdict}");
    power_off()
}

/// A fault in the hypervisor itself. The housekeeping core ends the run; any other core raises `ABORT`
/// and stops, leaving housekeeping to report it.
pub fn fatal(what: fmt::Arguments) -> ! {
    const BOOT_CORE: u64 = 1 << 8;
    println!("FATAL {what}");
    ABORT.store(true, Ordering::Release);
    if arch::rdmsr(arch::APIC_BASE) & BOOT_CORE != 0 {
        println!("RESULT failed");
        power_off();
    }
    arch::halt_forever()
}

/// Bochs and QEMU exit ports; both are no-ops on real machines, which then reset so that a one-shot
/// GRUB entry returns to Linux.
fn power_off() -> ! {
    // SAFETY: nothing is left to run.
    unsafe {
        b"Shutdown".iter().for_each(|b| arch::outb(0x8900, *b));
        arch::outb(0xF4, 0);
        arch::spin_cycles(2_000_000_000);
        arch::outb(0xCF9, 0x06);
    }
    arch::halt_forever()
}

fn supervise(fw: &Firmware) -> Result<(), &'static str> {
    println!("BOOT cores={} cmdline=\"{}\"", fw.apic_count, fw.command_line());
    if !cpu::has_x2apic() {
        return Err("CPU has no x2APIC");
    }
    cpu::silence_legacy_interrupts();
    cpu::init(0);
    let attack = Attack::parse(fw.option("attack").unwrap_or("none")).ok_or("unknown attack")?;
    let count = if attack == Attack::None { 2 } else { MAX_PARTITIONS };
    let inject = match fw.option("inject").unwrap_or("none") {
        "none" => Inject::None,
        "bad_host_state" => Inject::BadHostState,
        "host_exception" => Inject::HostException,
        _ => return Err("unknown fault to inject"),
    };
    INJECT.store(inject as u64, Ordering::Relaxed);
    let apic = place(fw, count)?;

    let plan = plan_memory(fw, count).map_err(describe)?;
    load_partitions(&plan, fw, attack, &apic)?;
    for (core, &id) in apic.iter().enumerate().take(count + 1).skip(1) {
        cpu::start(core, id)?;
    }
    watch(&plan, fw.number("deadline", 60_000_000_000), &apic)?;
    report(&plan, attack)
}

/// Picks one hyperthread on each of `count` physical cores, none shared with housekeeping. A sibling
/// thread shares L1, L2 and execution ports, so it would not be a dedicated core.
fn place(fw: &Firmware, count: usize) -> Result<[u32; MAX_CORES], &'static str> {
    let mut chosen = [0; MAX_CORES];
    chosen[0] = arch::rdmsr(arch::X2APIC_ID) as u32;
    let mut placed = 1;
    for &id in &fw.apic_ids[..fw.apic_count] {
        if placed > count {
            break;
        }
        if chosen[..placed].iter().any(|&c| cpu::physical_core(c) == cpu::physical_core(id)) {
            continue;
        }
        println!("PLACE p{} apic={id} physical_core={}", placed - 1, cpu::physical_core(id));
        chosen[placed] = id;
        placed += 1;
    }
    if placed <= count {
        return Err("not enough physical cores: one per partition plus one for housekeeping");
    }
    Ok(chosen)
}

fn describe(error: PlanError) -> &'static str {
    println!("PLAN {error:?}");
    "memory plan rejected"
}

/// Partition `p` runs on core `p + 1`. Partitions 0 and 1 are linked and do the work. Partition 2, if
/// present, is hostile; its own link to 1 gives it a read-only page to try to abuse.
fn plan_memory(fw: &Firmware, count: usize) -> Result<Plan, PlanError> {
    let hypervisor = Extent { base: 0, bytes: ((&raw const __image_end) as u64).next_multiple_of(FRAME) };
    let needed = count as u64 * PARTITION_BYTES + 4 * FRAME;
    let base = fw
        .ram()
        .iter()
        .filter(|r| r.base < 1 << 32)
        .map(|r| (r.base.max(hypervisor.bytes).next_multiple_of(FRAME), r.end()))
        .find(|&(start, end)| start + needed <= end && start + needed <= 1 << 32)
        .ok_or(PlanError::OutsideRam)?
        .0;
    let mut plan = Plan::new(hypervisor);
    for p in 0..count as u64 {
        plan.add_partition(Extent { base: base + p * PARTITION_BYTES, bytes: PARTITION_BYTES }, fw.ram())?;
    }
    let shared = base + count as u64 * PARTITION_BYTES;
    plan.add_link(Link { a: 0, b: 1, written_by_a: shared, written_by_b: shared + FRAME }, fw.ram())?;
    if count == MAX_PARTITIONS {
        plan.add_link(Link { a: 1, b: 2, written_by_a: shared + 2 * FRAME, written_by_b: shared + 3 * FRAME }, fw.ram())?;
    }

    for p in 0..count {
        // SAFETY: core p + 1 has not started, so its tables are ours to fill in.
        unsafe { (*EPT.get(p + 1)).build(&plan, p)? };
    }
    // SAFETY: built above and never modified again.
    let tables: [_; MAX_PARTITIONS] = core::array::from_fn(|p| unsafe { &*EPT.get(p + 1) });
    let audited = audit(&plan, &tables[..count])?;
    println!("AUDIT ok partitions={count} leaves={} hypervisor_bytes={}", audited.leaves, hypervisor.bytes);
    Ok(plan)
}

fn load_partitions(plan: &Plan, fw: &Firmware, attack: Attack, apic: &[u32]) -> Result<(), &'static str> {
    for link in plan.links() {
        for page in [link.written_by_a, link.written_by_b] {
            // SAFETY: link pages are planned RAM and no partition is running.
            unsafe { core::ptr::write_bytes(page as *mut u8, 0, FRAME as usize) };
        }
    }
    for p in 0..plan.partitions() {
        let memory = plan.memory(p);
        let entry = loader::load(GUEST, memory)?;
        let link = plan.links()[p.saturating_sub(1)];
        let pages = if p == link.a { (link.written_by_a, link.written_by_b) } else { (link.written_by_b, link.written_by_a) };
        loader::map(memory, pages);
        let target_pa = match attack {
            Attack::ReadHypervisor => (&raw const LAUNCH) as u64,
            _ => plan.memory(0).base,
        };
        loader::write_boot_info(
            memory,
            BootInfo {
                role: [Role::Initiator, Role::Responder, Role::Attacker][p],
                attack,
                private_pa: memory.base,
                target_pa,
                target_apic_id: apic[1].into(),
                round_trips: fw.number("round_trips", 10_000),
                stream_messages: fw.number("stream", 20_000),
                canary_exits: fw.number("canary", 0),
            },
        );
        LAUNCH[p + 1][0].store(entry, Ordering::Relaxed);
        LAUNCH[p + 1][1].store(memory.base, Ordering::Release);
    }
    Ok(())
}

#[unsafe(no_mangle)]
extern "C" fn ap_main(core: usize) -> ! {
    cpu::init(core);
    cpu::report_online(core);
    if injected(core) == Inject::HostException {
        // SAFETY: raises #UD, which must reach `host_exception`.
        unsafe { core::arch::asm!("ud2") };
    }
    let private_pa = LAUNCH[core][1].load(Ordering::Acquire);
    let why = vcpu::run(&Launch { core, entry: LAUNCH[core][0].load(Ordering::Relaxed), private_pa });
    println!("ERROR core {core}: {why}");
    arch::halt_forever()
}

/// Relays consoles until every partition has stopped. Partitions still running at the deadline are
/// stopped by NMI; a core that ignores those too ends the run.
fn watch(plan: &Plan, deadline: u64, apic: &[u32]) -> Result<(), &'static str> {
    const NMI_ATTEMPTS: u32 = 200;
    let started = arch::tsc();
    let mut relays = [const { Relay { cursor: 0, line: [0; 160], len: 0 } }; MAX_PARTITIONS];
    let mut attempts = 0;
    let outcome = loop {
        let stopped = (0..plan.partitions()).all(|p| !matches!(STATUS[p + 1].state(), State::Idle | State::Running));
        for (p, relay) in relays.iter_mut().enumerate().take(plan.partitions()) {
            relay.poll(p, plan.memory(p));
        }
        if ABORT.load(Ordering::Acquire) {
            break Err("the hypervisor faulted on another core");
        }
        if (1..=plan.partitions()).any(|core| STATUS[core].state() == State::Failed) {
            break Err("a core could not launch its partition");
        }
        if stopped {
            break Ok(());
        }
        if attempts == NMI_ATTEMPTS {
            break Err("a core stopped responding");
        }
        if arch::tsc() - started > deadline {
            let running = (1..=plan.partitions()).filter(|&c| STATUS[c].state() == State::Running);
            running.for_each(|core| cpu::send_nmi(apic[core]));
            arch::spin_cycles(1_000_000);
            attempts += 1;
        }
        core::hint::spin_loop();
    };
    relays.iter_mut().enumerate().for_each(|(p, relay)| relay.flush(p));
    outcome
}

/// Copies one partition's console to the serial port a whole line at a time.
struct Relay {
    cursor: u64,
    line: [u8; 160],
    len: usize,
}

impl Relay {
    fn poll(&mut self, p: usize, memory: Extent) {
        // SAFETY: always-initialised atomics inside planned RAM; the guest's writes are untrusted data.
        let console = unsafe { &*((memory.base + CONSOLE) as *const Console) };
        let mut cursor = self.cursor;
        console.drain(&mut cursor, |byte| self.accept(p, byte));
        self.cursor = cursor;
    }

    fn accept(&mut self, p: usize, byte: u8) {
        if byte == b'\n' || self.len == self.line.len() {
            self.flush(p);
        }
        if byte != b'\n' {
            self.line[self.len] = byte;
            self.len += 1;
        }
    }

    fn flush(&mut self, p: usize) {
        if self.len > 0 {
            println!("[p{p}] {}", core::str::from_utf8(&self.line[..self.len]).unwrap_or("?"));
            self.len = 0;
        }
    }
}

fn report(plan: &Plan, attack: Attack) -> Result<(), &'static str> {
    let mut healthy = true;
    for p in 0..plan.partitions() {
        let s = &STATUS[p + 1];
        let get = |v: &AtomicU64| v.load(Ordering::Relaxed);
        println!(
            "PARTITION p{p} state={:?} code={} exits={} cpuid_exits={} hot_windows={} hot_exits={}",
            s.state(),
            get(&s.code),
            get(&s.exits),
            get(&s.cpuid_exits),
            get(&s.hot_windows),
            get(&s.hot_exits)
        );
        if s.state() == State::Killed {
            let reason = get(&s.reason);
            println!(
                "KILLED p{p} reason={} raw={reason:#x} qualification={:#x} gpa={:#x} rip={:#x}",
                vcpu::reason_name(reason),
                get(&s.qualification),
                get(&s.guest_physical),
                get(&s.rip)
            );
        }
        let expected = if p == 2 && attack != Attack::None { State::Killed } else { State::Done };
        let clean = p == 2 || (get(&s.code) == 0 && get(&s.hot_exits) == 0 && get(&s.hot_windows) > 0);
        healthy &= s.state() == expected && clean;
    }
    if healthy { Ok(()) } else { Err("a partition did not end as expected") }
}

#[repr(C)]
struct ExceptionFrame {
    registers: [u64; 15],
    vector: u64,
    error: u64,
    rip: u64,
}

#[unsafe(no_mangle)]
extern "C" fn host_exception(frame: &ExceptionFrame) {
    // An NMI in root mode means the partition was already leaving; the sender will retry.
    if frame.vector == 2 {
        return;
    }
    let cr2: u64;
    // SAFETY: reading CR2 has no side effects.
    unsafe { core::arch::asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack)) };
    fatal(format_args!("host exception {} error={:#x} rip={:#x} cr2={cr2:#x}", frame.vector, frame.error, frame.rip))
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    fatal(format_args!("{info}"))
}
