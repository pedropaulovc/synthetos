//! Waiting for a peer without leaving the partition: spin briefly, then UMWAIT on its doorbell.
use core::arch::asm;
use synthetos_ring::wait::{Depth, monitor, sleep_until_store, tsc};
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
            // SAFETY: `Idle::UserWait` is chosen only where the CPU supports it, and the doorbell is mapped.
            unsafe { monitor(link.doorbell()) };
            // Re-check after arming: a store that landed before UMONITOR would not wake us.
            match link.try_recv(&mut consume) {
                Err(RecvError::Empty) => {}
                other => return other,
            }
            let asleep = tsc();
            // SAFETY: as above.
            let limited = unsafe { sleep_until_store(asleep + NAP_CYCLES, Depth::Deep) };
            let slept = tsc() - asleep;
            let received = link.try_recv(&mut consume);
            let arrived = !matches!(received, Err(RecvError::Empty));
            stats.naps += 1;
            stats.slept_cycles += slept;
            // A nap that ran out of time missed its wakeup, even if the message is there by now.
            let ending = match (limited || slept >= NAP_CYCLES, arrived) {
                (true, _) => &mut stats.expired,
                (false, true) => &mut stats.by_store,
                (false, false) => &mut stats.spurious,
            };
            *ending += 1;
            if arrived {
                return received;
            }
        }
    }
}

/// APERF and MPERF: cycles at the real and at the nominal clock. Zero if the CPU has no such counters.
pub fn clocks() -> [u64; 2] {
    if core::arch::x86_64::__cpuid(0).eax < 6 || core::arch::x86_64::__cpuid(6).ecx & 1 == 0 {
        return [0; 2];
    }
    [0xE8, 0xE7].map(|msr| {
        let (lo, hi): (u32, u32);
        // SAFETY: CPUID reports the counters, and the hypervisor lets partitions read them.
        unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack)) };
        u64::from(hi) << 32 | u64::from(lo)
    })
}
