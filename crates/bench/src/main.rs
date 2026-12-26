//! Times the inter-partition ring between two pinned Linux threads.
//!
//! This isolates the cost of the protocol and the cache-line transfers from everything the hypervisor
//! does. It is not a measurement of the hypervisor.
//!
//! `floor` is the least any shared-memory protocol can cost on these two cores: a single cache line each
//! way and nothing else. Compare the ring against it, not against zero.
//!
//! Usage: synthetos-bench CPU_A CPU_B [round_trips]
//!        synthetos-bench CPU         reports how long UMWAIT and TPAUSE really sleep there
use std::sync::atomic::{AtomicU64, Ordering};
use synthetos_ring::wait::{probe, supported, tsc};
use synthetos_ring::{Endpoint, LinkPage, RecvError, SLOT_WORDS, SendError};

const STREAM: u64 = 4_000_000;

fn pin(cpu: usize) {
    assert!(cpu < libc::CPU_SETSIZE as usize, "no such cpu: {cpu}");
    // SAFETY: plain syscall on a zeroed, correctly sized set.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        assert_eq!(libc::sched_setaffinity(0, size_of_val(&set), &set), 0, "cannot pin to cpu {cpu}");
    }
}

fn page() -> Box<LinkPage> {
    // SAFETY: LinkPage is made only of atomics, for which all-zero bytes are valid.
    unsafe { Box::<LinkPage>::new_zeroed().assume_init() }
}

fn recv(ep: &mut Endpoint) -> u64 {
    loop {
        match ep.try_recv(|p| p.words().fold(0, u64::wrapping_add)) {
            Ok(sum) => return sum,
            Err(RecvError::Empty) => std::hint::spin_loop(),
            Err(e) => panic!("{e:?}"),
        }
    }
}

fn send(ep: &mut Endpoint, payload: &[u64]) {
    loop {
        match ep.try_send(payload) {
            Ok(()) => return,
            Err(SendError::Full) => std::hint::spin_loop(),
            Err(e) => panic!("{e:?}"),
        }
    }
}

#[repr(align(128))]
struct Line(AtomicU64);

fn floor(cpu_a: usize, cpu_b: usize, trips: usize) -> Vec<u64> {
    let (ping, pong) = (Line(AtomicU64::new(0)), Line(AtomicU64::new(0)));
    let wait_for = |line: &Line, value| {
        while line.0.load(Ordering::Acquire) != value {
            std::hint::spin_loop();
        }
    };
    std::thread::scope(|s| {
        s.spawn(|| {
            pin(cpu_b);
            for i in 1..=trips as u64 {
                wait_for(&ping, i);
                pong.0.store(i, Ordering::Release);
            }
        });
        let measured = s.spawn(|| {
            pin(cpu_a);
            let round_trip = |i| {
                let start = tsc();
                ping.0.store(i, Ordering::Release);
                wait_for(&pong, i);
                tsc() - start
            };
            (1..=trips as u64).map(round_trip).collect()
        });
        measured.join().unwrap()
    })
}

fn report(name: &str, samples: &mut [u64], rate: f64) {
    samples.sort_unstable();
    let q = |p: f64| samples[((samples.len() - 1) as f64 * p) as usize] as f64 / rate;
    println!("{name}_rtt_ns min={:.0} p50={:.0} p99={:.0} p99.9={:.0} max={:.0}", q(0.0), q(0.5), q(0.99), q(0.999), q(1.0));
}

/// CLOCK_MONOTONIC_RAW, because `Instant` follows NTP corrections. Shortly after boot those bent it by 9%.
fn raw_ns() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: plain syscall writing to a valid timespec.
    assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut t) }, 0);
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

fn cycles_per_ns() -> f64 {
    let (wall, start) = (raw_ns(), tsc());
    loop {
        let (elapsed, cycles) = (raw_ns() - wall, tsc() - start);
        if elapsed >= 200_000_000 {
            return cycles as f64 / elapsed as f64;
        }
    }
}

fn main() {
    let args: Vec<usize> = std::env::args().skip(1).map(|a| a.parse().expect("numeric argument")).collect();
    if let [cpu] = args[..] {
        pin(cpu);
        assert!(supported(), "this CPU has no UMWAIT");
        let shared = page();
        // SAFETY: just checked, and `shared` is a live allocation.
        for p in unsafe { probe((&raw const *shared).cast()) } {
            println!("PROBE {} shortest={} mean={} limited={}", p.name, p.shortest, p.mean, p.limited);
        }
        return;
    }
    let (cpu_a, cpu_b) = (args[0], args[1]);
    let trips = args.get(2).copied().unwrap_or(2_000_000);
    assert!(trips > 0, "round_trips must be at least 1");
    let rate = cycles_per_ns();
    let (a, b) = (page(), page());

    let (mut rtt, streams) = std::thread::scope(|s| {
        s.spawn(|| {
            pin(cpu_b);
            let mut ep = Endpoint::new(&b, &a);
            for _ in 0..trips {
                let word = recv(&mut ep);
                send(&mut ep, &[word]);
            }
            for _ in 0..2 {
                for _ in 0..STREAM {
                    recv(&mut ep);
                }
                send(&mut ep, &[0]);
            }
        });
        s.spawn(|| {
            pin(cpu_a);
            let mut ep = Endpoint::new(&a, &b);
            let mut rtt = Vec::with_capacity(trips);
            for i in 0..trips as u64 {
                let start = tsc();
                send(&mut ep, &[i]);
                recv(&mut ep);
                rtt.push(tsc() - start);
            }
            let streams = [1, SLOT_WORDS].map(|words| {
                let payload = vec![7; words];
                let start = tsc();
                for _ in 0..STREAM {
                    send(&mut ep, &payload);
                }
                recv(&mut ep);
                (words * 8, (tsc() - start) as f64 / rate / STREAM as f64)
            });
            (rtt, streams)
        })
        .join()
        .unwrap()
    });

    println!("tsc_ghz={rate:.3} cpus={cpu_a},{cpu_b} round_trips={trips}");
    report("floor", &mut floor(cpu_a, cpu_b, trips), rate);
    report("ring", &mut rtt, rate);
    for (bytes, ns) in streams {
        println!("stream bytes={bytes} ns_per_message={ns:.1} gbytes_per_s={:.1}", bytes as f64 / ns);
    }
}
