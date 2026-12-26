//! The WAITPKG instructions, and a probe that shows whether they really sleep where they are run.
//!
//! The same probe runs under Linux and inside a partition, so one can serve as the control for the other.
use core::arch::asm;
use core::sync::atomic::AtomicU64;

pub fn tsc() -> u64 {
    // SAFETY: LFENCE orders RDTSC after earlier loads; neither has side effects.
    unsafe {
        asm!("lfence", options(nostack, preserves_flags));
        core::arch::x86_64::_rdtsc()
    }
}

/// UMWAIT and TPAUSE raise #UD without this.
pub fn supported() -> bool {
    core::arch::x86_64::__cpuid(0).eax >= 7 && core::arch::x86_64::__cpuid_count(7, 0).ecx & (1 << 5) != 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Depth {
    /// C0.2: deeper, slower to leave.
    Deep = 0,
    /// C0.1.
    Light = 1,
}

/// Starts watching the cache line at `line` for stores.
///
/// # Safety
/// The CPU must be [`supported`] and `line` must be mapped, or the instruction faults.
pub unsafe fn monitor(line: *const u8) {
    // SAFETY: only arms the monitor.
    unsafe { asm!("umonitor {}", in(reg) line, options(nostack, preserves_flags)) };
}

macro_rules! timed_wait {
    ($name:ident, $instruction:literal, $what:literal) => {
        #[doc = $what]
        /// Returns true if the operating system's limit ended the wait.
        ///
        /// # Safety
        /// The CPU must be [`supported`], or the instruction faults.
        pub unsafe fn $name(deadline: u64, depth: Depth) -> bool {
            let limited: u8;
            // SAFETY: only pauses this core.
            unsafe {
                asm!($instruction, "setc {}", out(reg_byte) limited, in("ecx") depth as u32,
                     in("eax") deadline as u32, in("edx") (deadline >> 32) as u32, options(nostack));
            }
            limited != 0
        }
    };
}
timed_wait!(sleep_until_store, "umwait ecx", "Sleeps until the monitored line changes or the TSC reaches `deadline`.");
timed_wait!(sleep, "tpause ecx", "Sleeps until the TSC reaches `deadline`. Ignores the monitor.");

/// One way of waiting, tried many times with nothing to wake it.
#[derive(Debug)]
pub struct Probe {
    pub name: &'static str,
    pub shortest: u64,
    pub mean: u64,
    pub limited: u32,
}

/// How long each wait lasts when it is asked for `PROBE_CYCLES` and nobody writes to the line. If TPAUSE sleeps but
/// UMWAIT does not, the monitor is firing by itself; if neither does, something keeps waking the core.
/// `shared` is a line in memory another core may write, but must leave alone during the probe.
///
/// # Safety
/// The CPU must be [`supported`] and `shared` must be mapped.
pub unsafe fn probe(shared: *const u8) -> [Probe; 6] {
    #[repr(align(128))]
    struct Line(AtomicU64);
    static PRIVATE: Line = Line(AtomicU64::new(0));
    let private = (&raw const PRIVATE.0).cast();
    [
        ("tpause_c02", None, Depth::Deep),
        ("tpause_c01", None, Depth::Light),
        ("umwait_private_c02", Some(private), Depth::Deep),
        ("umwait_private_c01", Some(private), Depth::Light),
        ("umwait_shared_c02", Some(shared), Depth::Deep),
        ("umwait_shared_c01", Some(shared), Depth::Light),
    ]
    // SAFETY: passed on to the caller.
    .map(|(name, line, depth)| unsafe { measure(name, line, depth) })
}

pub const PROBE_CYCLES: u64 = 50_000;

/// # Safety
/// As for [`probe`], with `line` in place of `shared`.
unsafe fn measure(name: &'static str, line: Option<*const u8>, depth: Depth) -> Probe {
    const TRIES: u64 = 200;
    let (mut shortest, mut total, mut limited) = (u64::MAX, 0, 0);
    for _ in 0..TRIES {
        if let Some(line) = line {
            // SAFETY: passed on to the caller.
            unsafe { monitor(line) };
        }
        let start = tsc();
        let deadline = start + PROBE_CYCLES;
        // SAFETY: passed on to the caller.
        limited += u32::from(unsafe { if line.is_some() { sleep_until_store(deadline, depth) } else { sleep(deadline, depth) } });
        let slept = tsc() - start;
        shortest = shortest.min(slept);
        total += slept;
    }
    Probe { name, shortest, mean: total / TRIES, limited }
}
