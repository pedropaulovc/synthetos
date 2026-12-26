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
use firmware::{BootInformation, Firmware, MAX_CORES};
use synthetos_abi::{Attack, BootInfo, CONSOLE, Console, Role, WaitProbe};
use synthetos_plan::{Extent, FRAME, Link, Plan, PlanError, audit};
use vcpu::{EPT, Launch, STATUS, State};

global_asm!(include_str!("boot.s"), options(att_syntax));

static GUEST: &[u8] = include_bytes!(env!("GUEST_ELF"));
const PARTITION_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PARTITIONS: usize = 3;

/// Where a core waits for its next partition. One per core and on its own cache lines, because an idle core
/// polls its mailbox while others are being measured.
#[repr(align(128))]
struct Mailbox {
    entry: AtomicU64,
    /// Physical base of the partition's private memory. Nonzero means go.
    base: AtomicU64,
}

static MAILBOX: [Mailbox; MAX_CORES] = [const { Mailbox { entry: AtomicU64::new(0), base: AtomicU64::new(0) } }; MAX_CORES];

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
    // SAFETY: register values straight from the entry stub.
    let boot = unsafe { BootInformation::new(magic, info) };
    let console = boot.as_ref().ok().and_then(BootInformation::console);
    serial::init(console);
    println!("\nSynthetOS hypervisor, console {console:?}");
    let result = boot.and_then(|boot| Firmware::read(&boot)).and_then(|fw| supervise(&fw));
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

/// Ends the run. Emulators stop at their exit ports; real machines ignore those and reset, so that a
/// one-shot GRUB entry returns to Linux.
fn power_off() -> ! {
    const RESET_CONTROL: u16 = 0xCF9;
    const KEYBOARD_COMMAND: u16 = 0x64;
    serial::drain();
    // SAFETY: nothing is left to run. Each step is a stronger or older way to reset than the last.
    unsafe {
        b"Shutdown".iter().for_each(|b| arch::outb(0x8900, *b));
        arch::outb(0xF4, 0);
        arch::spin_cycles(2_000_000_000);
        arch::outb(RESET_CONTROL, 0x02);
        arch::spin_cycles(1_000_000);
        arch::outb(RESET_CONTROL, 0x06);
        arch::spin_cycles(2_000_000_000);
        arch::outb(KEYBOARD_COMMAND, 0xFE);
        arch::spin_cycles(2_000_000_000);
    }
    cpu::triple_fault()
}

/// One launch of the test partitions and what should come of it.
#[derive(Clone, Copy)]
struct Scenario {
    name: &'static str,
    attack: Attack,
    canary_exits: u64,
    round_trips: u64,
    stream_messages: u64,
    deadline: u64,
    wait_probe: WaitProbe,
}

impl Scenario {
    fn new(name: &'static str, attack: Attack) -> Self {
        Self { name, attack, canary_exits: 0, round_trips: 10_000, stream_messages: 20_000, deadline: 60_000_000_000, wait_probe: WaitProbe::Skip }
    }

    /// Sized by the command line, and with the wait probe.
    fn measured(self, fw: &Firmware) -> Self {
        Self {
            round_trips: fw.number("round_trips", self.round_trips),
            stream_messages: fw.number("stream", self.stream_messages),
            deadline: fw.number("deadline", self.deadline),
            wait_probe: WaitProbe::Run,
            ..self
        }
    }

    fn partitions(&self) -> usize {
        if self.attack == Attack::None { 2 } else { MAX_PARTITIONS }
    }
}

fn supervise(fw: &Firmware) -> Result<(), &'static str> {
    println!("BOOT cores={} cmdline=\"{}\"", fw.apic_count, fw.command_line());
    if !cpu::has_x2apic() {
        return Err("CPU has no x2APIC");
    }
    cpu::silence_legacy_interrupts();
    cpu::init(0);
    // Reads model-specific registers, so it needs the exception handlers.
    describe_cpu();
    let inject = match fw.option("inject").unwrap_or("none") {
        "none" => Inject::None,
        "bad_host_state" => Inject::BadHostState,
        "host_exception" => Inject::HostException,
        _ => return Err("unknown fault to inject"),
    };
    INJECT.store(inject as u64, Ordering::Relaxed);
    let drift = fw.option("suite") == Some("drift");
    if fw.option("umonitor") == Some("on") && !drift {
        cpu::allow_umonitor();
    }
    if fw.option("uncore") == Some("pin") && !drift {
        cpu::pin_uncore();
    }
    if fw.option("turbo") == Some("on") && !drift {
        cpu::allow_turbo();
    }
    match fw.option("suite") {
        None => run_one(fw),
        Some("all") => run_suite(fw),
        Some("drift") => run_drift(fw),
        Some(_) => Err("unknown suite"),
    }
}

fn run_one(fw: &Firmware) -> Result<(), &'static str> {
    let attack = Attack::parse(fw.option("attack").unwrap_or("none")).ok_or("unknown attack")?;
    let scenario = Scenario { canary_exits: fw.number("canary", 0), ..Scenario::new("single", attack).measured(fw) };
    let apic = start_cores(fw, scenario.partitions())?;
    let plan = execute(fw, &scenario, &apic)?;
    report(&plan, &scenario)
}

/// Every scenario in one boot, because a real server takes minutes to restart. The canary is a control:
/// it passes only if its deliberate exits are counted and the run is judged a failure.
fn run_suite(fw: &Firmware) -> Result<(), &'static str> {
    const CANARY_EXITS: u64 = 3;
    let apic = start_cores(fw, MAX_PARTITIONS)?;
    let clean = Scenario::new("none", Attack::None);
    let canary = Scenario { name: "canary", canary_exits: CANARY_EXITS, ..clean };
    let attacks = Attack::ALL.iter().filter(|(_, attack)| *attack != Attack::None).map(|&(name, attack)| {
        let usual = Scenario::new(name, attack);
        // Only its deadline ends a hang. A billion cycles is several times what the other two partitions need.
        if attack == Attack::Hang { Scenario { deadline: 1_000_000_000, ..usual } } else { usual }
    });
    let (mut passed, mut total) = (0, 0);
    let show_uncore = fw.option("uncore").is_some();
    for scenario in [clean.measured(fw), canary].into_iter().chain(attacks) {
        if show_uncore {
            println!("MESH before {}: {:?}", scenario.name, cpu::uncore());
        }
        let plan = execute(fw, &scenario, &apic)?;
        if show_uncore {
            println!("MESH after {}: {:?}", scenario.name, cpu::uncore());
        }
        let verdict = report(&plan, &scenario);
        // The canary's exits must be the only thing wrong with its run.
        let pass = if scenario.canary_exits > 0 { verdict.is_err() && finished(1, CANARY_EXITS) && finished(2, 0) } else { verdict.is_ok() };
        println!("SCENARIO {} {}", scenario.name, if pass { "pass" } else { "FAIL" });
        passed += u32::from(pass);
        total += 1;
    }
    println!("SUITE {passed}/{total}");
    if passed == total { Ok(()) } else { Err("not every scenario passed") }
}

/// The same measurement many times over, to see whether latency holds still. Each setting named on the command line
/// (`umonitor=on`, `uncore=pin`, `turbo=on`) is switched on in that order, one per phase, after a phase without any.
fn run_drift(fw: &Firmware) -> Result<(), &'static str> {
    const ROUNDS_PER_PHASE: u64 = 6;
    let settings: [(&str, &str, fn()); 3] = [("umonitor", "on", cpu::allow_umonitor), ("uncore", "pin", cpu::pin_uncore), ("turbo", "on", cpu::allow_turbo)];
    // The mesh registers do not exist in an emulator, so they are read only when the command line names them.
    let show_uncore = fw.option("uncore").is_some();
    let apic = start_cores(fw, 2)?;
    let probing = Scenario::new("drift", Attack::None).measured(fw);
    let plain = Scenario { wait_probe: WaitProbe::Skip, ..probing };
    let wanted = settings.iter().filter(|(name, value, _)| fw.option(name) == Some(value));
    let phases = core::iter::once(None).chain(wanted.map(Some));
    let mut round = 0;
    for setting in phases {
        if let Some((name, value, switch_on)) = setting {
            println!("DRIFT now with {name}={value}");
            switch_on();
        }
        for i in 0..ROUNDS_PER_PHASE {
            let scenario = if i == 0 { probing } else { plain };
            println!("DRIFT round={round} uncore={:?}", show_uncore.then(cpu::uncore));
            let plan = execute(fw, &scenario, &apic)?;
            println!("DRIFT round={round} after uncore={:?}", show_uncore.then(cpu::uncore));
            report(&plan, &scenario)?;
            round += 1;
        }
    }
    Ok(())
}

fn describe_cpu() {
    let signature = arch::cpuid(1, 0)[0];
    let base = signature >> 8 & 0xf;
    let family = if base == 0xf { base + (signature >> 20 & 0xff) } else { base };
    let extended_model = if matches!(base, 6 | 0xf) { signature >> 12 & 0xf0 } else { 0 };
    let model = extended_model | signature >> 4 & 0xf;
    // Leaf 0x15: TSC = crystal * EBX / EAX. Zero when the CPU does not say.
    let [denominator, numerator, crystal, _] = if arch::cpuid(0, 0)[0] >= 0x15 { arch::cpuid(0x15, 0) } else { [0; 4] };
    let tsc_hz = (u64::from(crystal) * u64::from(numerator)).checked_div(denominator.into()).unwrap_or(0);
    println!("CPU family={family} model={model:#x} stepping={} tsc_hz={tsc_hz} user_wait={} umonitor={:?}", signature & 0xf, vmx::has_user_wait(), cpu::umonitor());
}

fn start_cores(fw: &Firmware, count: usize) -> Result<[u32; MAX_CORES], &'static str> {
    let apic = place(fw, count)?;
    for (core, &id) in apic.iter().enumerate().take(count + 1).skip(1) {
        cpu::start(core, id)?;
    }
    Ok(apic)
}

/// Loads the partitions, launches them together and waits for all of them to stop. An error means the
/// hypervisor or a core failed, not a partition, and nothing further can be trusted to run.
fn execute(fw: &Firmware, scenario: &Scenario, apic: &[u32]) -> Result<Plan, &'static str> {
    let plan = plan_memory(fw, scenario.partitions()).map_err(describe)?;
    load_partitions(&plan, scenario, apic)?;
    watch(&plan, scenario.deadline, apic)?;
    Ok(plan)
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
        // SAFETY: core p + 1 is not running a partition, so its tables are ours. It drops cached
        // translations before its next launch.
        unsafe {
            (*EPT.get(p + 1)).clear();
            (*EPT.get(p + 1)).build(&plan, p)?;
        }
    }
    // SAFETY: built above and not modified again until every partition has stopped.
    let tables: [_; MAX_PARTITIONS] = core::array::from_fn(|p| unsafe { &*EPT.get(p + 1) });
    let audited = audit(&plan, &tables[..count])?;
    println!("AUDIT ok partitions={count} leaves={} hypervisor_bytes={}", audited.leaves, hypervisor.bytes);
    Ok(plan)
}

/// Fills in every partition first and only then releases the cores, so that none sees a peer half loaded.
fn load_partitions(plan: &Plan, scenario: &Scenario, apic: &[u32]) -> Result<(), &'static str> {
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
        let target_pa = match scenario.attack {
            Attack::ReadHypervisor => (&raw const MAILBOX) as u64,
            _ => plan.memory(0).base,
        };
        loader::write_boot_info(
            memory,
            BootInfo {
                role: [Role::Initiator, Role::Responder, Role::Attacker][p],
                attack: scenario.attack,
                private_pa: memory.base,
                target_pa,
                target_apic_id: apic[1].into(),
                round_trips: scenario.round_trips,
                stream_messages: scenario.stream_messages,
                canary_exits: scenario.canary_exits,
                wait_probe: scenario.wait_probe,
            },
        );
        MAILBOX[p + 1].entry.store(entry, Ordering::Relaxed);
        STATUS[p + 1].reset();
    }
    for p in 0..plan.partitions() {
        MAILBOX[p + 1].base.store(plan.memory(p).base, Ordering::Release);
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
    if let Err(why) = vcpu::enter_root(core) {
        fatal(format_args!("core {core}: {why}"));
    }
    partition_loop(core)
}

/// Waits for a partition, runs it, and comes back here through `await_next_partition` when it stops.
#[unsafe(no_mangle)]
extern "C" fn partition_loop(core: usize) -> ! {
    let mailbox = &MAILBOX[core];
    // Read-only polling keeps the line shared, so waiting costs the other cores nothing.
    while mailbox.base.load(Ordering::Acquire) == 0 {
        core::hint::spin_loop();
    }
    let private_pa = mailbox.base.swap(0, Ordering::AcqRel);
    vcpu::run(&Launch { core, entry: mailbox.entry.load(Ordering::Relaxed), private_pa })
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

/// The kind of VM exit that must end each attack. Being stopped for another reason is a failure too.
fn stopped_by(attack: Attack) -> Option<&'static str> {
    Some(match attack {
        Attack::None => return None,
        Attack::ReadHypervisor | Attack::WritePeer | Attack::WriteInboundLink | Attack::ExecuteLink => "ept_violation",
        Attack::SendInitIpi | Attack::WriteMtrr => "wrmsr",
        Attack::PortReset => "port_io",
        Attack::EnterVmx => "vmx_instruction",
        Attack::FlushSharedCache => "wbinvd",
        Attack::DisableCaching | Attack::LeaveLongMode => "control_register",
        Attack::ForgeWindow | Attack::AbandonWindow => "vmcall",
        Attack::TripleFault => "triple_fault",
        Attack::Hang => "nmi_or_exception",
    })
}

/// Whether a core's partition ended well, having taken exactly `hot_exits` exits inside a measured window.
fn finished(core: usize, hot_exits: u64) -> bool {
    let s = &STATUS[core];
    let get = |v: &AtomicU64| v.load(Ordering::Relaxed);
    s.state() == State::Done && get(&s.code) == 0 && get(&s.hot_windows) > 0 && get(&s.hot_exits) == hot_exits
}

fn report(plan: &Plan, scenario: &Scenario) -> Result<(), &'static str> {
    let mut healthy = true;
    for p in 0..plan.partitions() {
        let s = &STATUS[p + 1];
        let get = |v: &AtomicU64| v.load(Ordering::Relaxed);
        println!(
            "PARTITION p{p} state={:?} code={} exits={} cpuid_exits={} pending={} hot_windows={} hot_exits={}",
            s.state(),
            get(&s.code),
            get(&s.exits),
            get(&s.cpuid_exits),
            get(&s.pending),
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
        healthy &= match p {
            2 => s.state() == State::Killed && Some(vcpu::reason_name(get(&s.reason))) == stopped_by(scenario.attack),
            _ => finished(p + 1, 0),
        };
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
