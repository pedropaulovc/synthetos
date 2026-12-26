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

#[derive(Default)]
pub struct WaitStats {
    pub naps: u64,
    pub woken_by_store: u64,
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
        if idle == Idle::UserWait {
            // SAFETY: the doorbell is mapped, write-back memory.
            unsafe { asm!("umonitor {}", in(reg) link.doorbell(), options(nostack)) };
            // Re-check after arming: a store that landed before UMONITOR would not wake us.
            match link.try_recv(&mut consume) {
                Err(RecvError::Empty) => {}
                other => return other,
            }
            stats.naps += 1;
            stats.woken_by_store += u64::from(!nap(tsc() + NAP_CYCLES));
        }
    }
}

/// Sleeps in C0.2 until the monitored line changes or `deadline`. Returns true on timeout.
fn nap(deadline: u64) -> bool {
    let timed_out: u8;
    // SAFETY: UMWAIT only pauses this core. Its carry flag reports only the IA32_UMWAIT_CONTROL cap,
    // which the hypervisor disables, so expiry is judged from the clock instead.
    unsafe {
        asm!("umwait ecx", "setc {}", out(reg_byte) timed_out, in("ecx") 0, in("eax") deadline as u32, in("edx") (deadline >> 32) as u32, options(nostack));
    }
    timed_out != 0 || tsc() >= deadline
}
