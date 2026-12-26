//! Test unikernel. The same image runs in every partition; `BootInfo::role` picks its behaviour.
//!
//! Work happens between HOT_BEGIN and HOT_END. The hypervisor counts VM exits in that window, and
//! the run fails unless the count is zero.
#![no_std]
#![no_main]

mod attack;
mod histogram;
mod wait;

use core::arch::{asm, global_asm};
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::ptr::addr_of_mut;
use histogram::Histogram;
use synthetos_abi::{BootInfo, CONSOLE, Console, HYPERCALL_DONE, HYPERCALL_HOT_BEGIN, HYPERCALL_HOT_END, LINK_IN_VA, LINK_OUT_VA, PRIVATE_VA, Role, WaitProbe};
use synthetos_ring::wait::{probe, supported as has_user_wait, tsc};
use synthetos_ring::{Endpoint, LinkPage, SLOT_WORDS, SendError};
use wait::{Idle, WaitStats, recv};

global_asm!(".global _start", "_start:", "jmp {}", sym start);

const SLEEPY_ROUNDS: u64 = 200;
/// Longer than the spin phase of `recv`, so the responder really does fall asleep.
const SLEEPY_GAP_CYCLES: u64 = 400_000;
/// How long the responder ignores the stream, so the initiator must fill the ring and wait for credit.
const STREAM_DELAY_CYCLES: u64 = 4_000_000;

const CORRUPT: &str = "peer corrupted the ring";

struct Log;

impl Write for Log {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // SAFETY: the console lives in this partition's zero-initialised private memory.
        unsafe { &*((PRIVATE_VA + CONSOLE) as *const Console) }.push(s.as_bytes());
        Ok(())
    }
}

macro_rules! log {
    ($($arg:tt)*) => { let _ = writeln!(Log, $($arg)*); };
}

fn hypercall(op: u64, argument: u64) {
    // SAFETY: the hypervisor preserves every register; RBX carries the argument.
    unsafe { asm!("xchg rbx, {a}", "vmcall", "xchg rbx, {a}", a = inout(reg) argument => _, in("rax") op) };
}

extern "C" fn start(info: &'static BootInfo) -> ! {
    let outcome = match info.role {
        Role::Initiator => initiate(info),
        Role::Responder => respond(info),
        Role::Attacker => {
            log!("attack {:?}", info.attack);
            attack::run(info)
        }
    };
    if let Err(what) = outcome {
        log!("FAIL {what}");
    }
    hypercall(HYPERCALL_DONE, u64::from(outcome.is_err()));
    loop {
        core::hint::spin_loop();
    }
}

fn link() -> Endpoint<'static> {
    // SAFETY: the hypervisor maps both link pages, zeroed, for the life of the partition.
    unsafe { Endpoint::new(&*(LINK_OUT_VA as *const LinkPage), &*(LINK_IN_VA as *const LinkPage)) }
}

/// Sends, waiting for credit if the ring is full. Returns how many times it had to wait.
fn send(link: &mut Endpoint, payload: &[u64]) -> Result<u64, &'static str> {
    let mut stalls = 0;
    loop {
        match link.try_send(payload) {
            Ok(()) => return Ok(stalls),
            Err(SendError::Full) => stalls += 1,
            Err(_) => return Err("send rejected"),
        }
        core::hint::spin_loop();
    }
}

fn pause_for(cycles: u64) {
    let until = tsc() + cycles;
    while tsc() < until {
        core::hint::spin_loop();
    }
}

/// Receives a message that must have at least one word, and returns that word.
fn recv_word(link: &mut Endpoint, idle: Idle, stats: &mut WaitStats) -> Result<u64, &'static str> {
    recv(link, idle, stats, |p| p.word(0)).map_err(|_| CORRUPT)?.ok_or("peer sent an empty message")
}

fn mix(state: u64, word: u64) -> u64 {
    (state ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29)
}

/// Payload length varies from 1 to a full slot.
fn stream_len(sequence: u64) -> usize {
    1 + (sequence.wrapping_mul(37) % SLOT_WORDS as u64) as usize
}

fn initiate(info: &BootInfo) -> Result<(), &'static str> {
    static mut RTT: Histogram = Histogram::new();
    static mut WAKE: Histogram = Histogram::new();
    // SAFETY: single-threaded partition; these are the only references.
    let (rtt, wake) = unsafe { (&mut *addr_of_mut!(RTT), &mut *addr_of_mut!(WAKE)) };
    let idle = if has_user_wait() { Idle::UserWait } else { Idle::Spin };
    let mut link = link();
    let mut stats = WaitStats::default();

    // Rendezvous before the measured window opens.
    send(&mut link, &[u64::MAX])?;
    recv(&mut link, Idle::Spin, &mut stats, |_| ()).map_err(|_| CORRUPT)?;

    let clocks = wait::clocks();
    hypercall(HYPERCALL_HOT_BEGIN, 0);
    for _ in 0..info.canary_exits {
        core::hint::black_box(core::arch::x86_64::__cpuid(0));
    }
    for i in 0..info.round_trips {
        let sent = tsc();
        send(&mut link, &[i])?;
        let echoed = recv_word(&mut link, Idle::Spin, &mut stats)?;
        rtt.record(tsc() - sent);
        if echoed != !i {
            return Err("wrong echo");
        }
    }

    let mut buffer = [0; SLOT_WORDS];
    let (mut digest, mut stalls, mut words) = (0, 0, 0);
    let stream_start = tsc();
    for i in 0..info.stream_messages {
        let payload = &mut buffer[..stream_len(i)];
        for (j, word) in payload.iter_mut().enumerate() {
            *word = mix(i, j as u64);
            digest = mix(digest, *word);
        }
        words += payload.len() as u64;
        stalls += send(&mut link, payload)?;
    }
    let peer_digest = recv_word(&mut link, Idle::Spin, &mut stats)?;
    let stream_cycles = tsc() - stream_start;

    for i in 0..SLEEPY_ROUNDS {
        pause_for(SLEEPY_GAP_CYCLES);
        let sent = tsc();
        send(&mut link, &[i])?;
        recv(&mut link, idle, &mut stats, |_| ()).map_err(|_| CORRUPT)?;
        wake.record(tsc() - sent);
    }
    hypercall(HYPERCALL_HOT_END, 0);

    let after = wait::clocks();
    let [actual, nominal] = core::array::from_fn(|i| after[i] - clocks[i]);
    log!("core_clock percent_of_tsc={}", (actual * 100).checked_div(nominal).unwrap_or(0));
    log!("rtt_cycles n={} min={} p50={} p99={} p999={} max={}", info.round_trips, rtt.min(), rtt.quantile(5000), rtt.quantile(9900), rtt.quantile(9990), rtt.max());
    log!("stream messages={} bytes={} cycles={stream_cycles} full_ring_stalls={stalls}", info.stream_messages, words * 8);
    log!("wake_cycles n={SLEEPY_ROUNDS} min={} p50={} p99={} max={}", wake.min(), wake.quantile(5000), wake.quantile(9900), wake.max());
    if peer_digest != digest {
        return Err("stream digest mismatch");
    }
    if stalls == 0 {
        return Err("ring never filled, so back-pressure was not tested");
    }
    log!("PASS initiator");
    Ok(())
}

fn respond(info: &BootInfo) -> Result<(), &'static str> {
    let idle = if has_user_wait() { Idle::UserWait } else { Idle::Spin };
    let mut link = link();
    let mut stats = WaitStats::default();

    recv(&mut link, Idle::Spin, &mut stats, |_| ()).map_err(|_| CORRUPT)?;
    if idle == Idle::UserWait && info.wait_probe == WaitProbe::Run {
        // SAFETY: the CPU supports it and the doorbell is mapped. The initiator is waiting for our reply, so nothing
        // writes to it now.
        for p in unsafe { probe(link.doorbell()) } {
            log!("PROBE {} shortest={} mean={} limited={}", p.name, p.shortest, p.mean, p.limited);
        }
    }
    hypercall(HYPERCALL_HOT_BEGIN, 0);
    send(&mut link, &[u64::MAX])?;
    for _ in 0..info.round_trips {
        let word = recv_word(&mut link, Idle::Spin, &mut stats)?;
        send(&mut link, &[!word])?;
    }

    pause_for(STREAM_DELAY_CYCLES);
    let mut digest = 0;
    for i in 0..info.stream_messages {
        let (len, next) = recv(&mut link, Idle::Spin, &mut stats, |p| (p.len(), p.words().fold(digest, mix))).map_err(|_| CORRUPT)?;
        if len != stream_len(i) {
            return Err("wrong stream length");
        }
        digest = next;
    }
    send(&mut link, &[digest])?;

    for _ in 0..SLEEPY_ROUNDS {
        let word = recv_word(&mut link, idle, &mut stats)?;
        send(&mut link, &[word])?;
    }
    hypercall(HYPERCALL_HOT_END, 0);

    let mode = if idle == Idle::UserWait { "umwait" } else { "spin" };
    log!("idle={mode} naps={} by_store={} spurious={} expired={} slept_cycles={}", stats.naps, stats.by_store, stats.spurious, stats.expired, stats.slept_cycles);
    if stats.expired > 0 {
        return Err("a nap slept through the peer's store");
    }
    if idle == Idle::UserWait && stats.naps < SLEEPY_ROUNDS / 2 {
        return Err("UMWAIT was barely exercised");
    }
    log!("PASS responder");
    Ok(())
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    log!("PANIC {info}");
    hypercall(HYPERCALL_DONE, 101);
    loop {
        core::hint::spin_loop();
    }
}
