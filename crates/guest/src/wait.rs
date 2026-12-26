//! Waiting for a peer without leaving the partition: spin briefly, then UMWAIT on its doorbell.
use core::arch::asm;
use synthetos_ring::{Endpoint, Payload, RecvError};

const SPINS: u32 = 2_000;
/// Only a liveness backstop. A store to the doorbell is what should end a nap.
const NAP_CYCLES: u64 = 50_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Idle {
    Spin,
    UserWait,
}

/// Why naps ended. On hardware a nap can end for reasons of the CPU's own, so a wakeup counts as the peer's
/// only if there is a message to show for it.
#[derive(Default)]
pub struct WaitStats {
    pub naps: u64,
    pub by_store: u64,
    pub spurious: u64,
    pub expired: u64,
    pub slept_cycles: u64,
}

pub fn tsc() -> u64 {
    // SAFETY: LFENCE orders RDTSC after earlier loads; neither has side effects.
    unsafe {
        asm!("lfence", options(nostack, preserves_flags));
        core::arch::x86_64::_rdtsc()
    }
}

pub fn has_user_wait() -> bool {
    core::arch::x86_64::__cpuid_count(7, 0).ecx & (1 << 5) != 0
}

/// Receives one message, waiting as long as it takes.
pub fn recv<R>(link: &mut Endpoint, idle: Idle, stats: &mut WaitStats, mut consume: impl FnMut(Payload<'_>) -> R) -> Result<R, RecvError> {
    loop {
        for _ in 0..SPINS {
            match link.try_recv(&mut consume) {
                Err(RecvError::Empty) => core::hint::spin_loop(),
                other => return other,
            }
        }
        if idle == Idle::Spin {
            continue;
        }
        loop {
            // SAFETY: the doorbell is mapped, write-back memory.
            unsafe { asm!("umonitor {}", in(reg) link.doorbell(), options(nostack)) };
            // Re-check after arming: a store that landed before UMONITOR would not wake us.
            match link.try_recv(&mut consume) {
                Err(RecvError::Empty) => {}
                other => return other,
            }
            let asleep = tsc();
            nap(asleep + NAP_CYCLES);
            let slept = tsc() - asleep;
            stats.naps += 1;
            stats.slept_cycles += slept;
            match link.try_recv(&mut consume) {
                Err(RecvError::Empty) if slept >= NAP_CYCLES => stats.expired += 1,
                Err(RecvError::Empty) => stats.spurious += 1,
                other => {
                    stats.by_store += 1;
                    return other;
                }
            }
        }
    }
}

/// Sleeps in C0.2 until the monitored line changes, `deadline` passes, or the CPU decides to wake.
fn nap(deadline: u64) {
    // SAFETY: UMWAIT only pauses this core.
    unsafe { asm!("umwait ecx", in("ecx") 0, in("eax") deadline as u32, in("edx") (deadline >> 32) as u32, options(nostack)) };
}

/// APERF and MPERF: cycles at the real and at the nominal clock. Zero if the CPU has no such counters.
pub fn clocks() -> [u64; 2] {
    if core::arch::x86_64::__cpuid(6).ecx & 1 == 0 {
        return [0; 2];
    }
    [0xE8, 0xE7].map(|msr| {
        let (lo, hi): (u32, u32);
        // SAFETY: CPUID reports the counters, and the hypervisor lets partitions read them.
        unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack)) };
        u64::from(hi) << 32 | u64::from(lo)
    })
}
