//! Zero-copy SPSC link between two mutually distrusting partitions.
//!
//! A link is a pair of 2 MiB pages, one per direction. Each side has write access to exactly one
//! page (its *outbound* page) and read-only access to the other. That rules out the textbook SPSC
//! layout where producer and consumer share one page: a read-only consumer has nowhere to publish
//! its tail, so the producer could never learn that a slot is free. Here each outbound page also
//! carries its owner's consumer cursor for the opposite direction.
//!
//! Everything read from the inbound page is hostile input. Cursors and descriptors are loaded once
//! into private memory and range-checked before use. Payload words are relaxed atomics, so a peer
//! that rewrites a slot after publishing it can corrupt data but cannot cause a data race.
#![cfg_attr(not(test), no_std)]

pub mod wait;

use core::sync::atomic::{AtomicU64, Ordering};

pub const SLOTS: usize = 1024;
pub const SLOT_WORDS: usize = 128;
pub const LINK_PAGE_BYTES: usize = 2 * 1024 * 1024;

const SLOT_BYTES: u64 = (SLOT_WORDS * 8) as u64;

/// 128 rather than 64: the adjacent-line prefetcher pulls cache lines in pairs.
#[repr(C, align(128))]
pub struct Cursor(AtomicU64);

#[repr(C, align(4096))]
pub struct LinkPage {
    head: Cursor,
    tail: Cursor,
    descriptors: [AtomicU64; SLOTS],
    arena: [[AtomicU64; SLOT_WORDS]; SLOTS],
}

const _: () = assert!(size_of::<LinkPage>() <= LINK_PAGE_BYTES);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    Full,
    TooLong,
    PeerCorrupt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecvError {
    Empty,
    PeerCorrupt,
}

/// A bounds-checked view of a payload the peer can still modify. Each word may be read once and
/// must be treated as untrusted; there is deliberately no way to borrow it as a slice.
pub struct Payload<'a>(&'a [AtomicU64]);

impl Payload<'_> {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `None` past the end: the peer chooses the length, and it may be zero.
    pub fn word(&self, index: usize) -> Option<u64> {
        self.0.get(index).map(|w| w.load(Ordering::Relaxed))
    }

    pub fn words(&self) -> impl Iterator<Item = u64> {
        self.0.iter().map(|w| w.load(Ordering::Relaxed))
    }
}

pub struct Endpoint<'a> {
    outbound: &'a LinkPage,
    inbound: &'a LinkPage,
    head: u64,
    tail: u64,
    peer_tail: u64,
    peer_head: u64,
}

impl<'a> Endpoint<'a> {
    /// Both pages must be zeroed before either endpoint is created.
    pub fn new(outbound: &'a LinkPage, inbound: &'a LinkPage) -> Self {
        Self { outbound, inbound, head: 0, tail: 0, peer_tail: 0, peer_head: 0 }
    }

    /// The cache line the peer writes when it publishes a message; the target for UMONITOR.
    pub fn doorbell(&self) -> *const u8 {
        (&raw const self.inbound.head).cast()
    }

    pub fn try_send(&mut self, payload: &[u64]) -> Result<(), SendError> {
        if payload.len() > SLOT_WORDS {
            return Err(SendError::TooLong);
        }
        if self.head - self.peer_tail == SLOTS as u64 {
            self.refresh_credits()?;
        }
        let slot = self.head as usize % SLOTS;
        for (cell, word) in self.outbound.arena[slot].iter().zip(payload) {
            cell.store(*word, Ordering::Relaxed);
        }
        self.outbound.descriptors[slot].store(encode(slot, payload.len()), Ordering::Relaxed);
        self.head += 1;
        self.outbound.head.0.store(self.head, Ordering::Release);
        Ok(())
    }

    pub fn try_recv<R>(&mut self, consume: impl FnOnce(Payload<'_>) -> R) -> Result<R, RecvError> {
        if self.tail == self.peer_head {
            self.refresh_arrivals()?;
        }
        let ring_slot = self.tail as usize % SLOTS;
        let descriptor = self.inbound.descriptors[ring_slot].load(Ordering::Relaxed);
        let (slot, words) = decode(descriptor).ok_or(RecvError::PeerCorrupt)?;
        let result = consume(Payload(&self.inbound.arena[slot][..words]));
        self.tail += 1;
        self.outbound.tail.0.store(self.tail, Ordering::Release);
        Ok(result)
    }

    fn refresh_credits(&mut self) -> Result<(), SendError> {
        let observed = self.inbound.tail.0.load(Ordering::Acquire);
        self.peer_tail = checked_advance(self.peer_tail, observed, self.head).ok_or(SendError::PeerCorrupt)?;
        if self.head - self.peer_tail == SLOTS as u64 {
            return Err(SendError::Full);
        }
        Ok(())
    }

    fn refresh_arrivals(&mut self) -> Result<(), RecvError> {
        let observed = self.inbound.head.0.load(Ordering::Acquire);
        let limit = self.tail.saturating_add(SLOTS as u64);
        self.peer_head = checked_advance(self.peer_head, observed, limit).ok_or(RecvError::PeerCorrupt)?;
        if self.peer_head == self.tail {
            return Err(RecvError::Empty);
        }
        Ok(())
    }
}

/// Accepts a cursor published by the peer only if it moved forward and stayed within `limit`.
fn checked_advance(previous: u64, observed: u64, limit: u64) -> Option<u64> {
    (previous <= observed && observed <= limit).then_some(observed)
}

fn encode(slot: usize, words: usize) -> u64 {
    (slot as u64 * SLOT_BYTES) | ((words as u64) << 32)
}

/// Returns `(slot, words)` only for descriptors that lie wholly inside the arena.
fn decode(descriptor: u64) -> Option<(usize, usize)> {
    let offset = descriptor & 0xffff_ffff;
    let words = (descriptor >> 32) as usize;
    if !offset.is_multiple_of(SLOT_BYTES) || offset / SLOT_BYTES >= SLOTS as u64 || words > SLOT_WORDS {
        return None;
    }
    Some(((offset / SLOT_BYTES) as usize, words))
}

/// Proofs over every possible 64-bit input, run with `make prove`.
#[cfg(kani)]
mod proofs {
    use super::*;

    /// Whatever a peer writes into a descriptor, the slice taken from it lies inside the arena.
    #[kani::proof]
    fn any_descriptor_decodes_in_bounds() {
        if let Some((slot, words)) = decode(kani::any()) {
            assert!(slot < SLOTS && words <= SLOT_WORDS);
        }
    }

    #[kani::proof]
    fn encoding_round_trips() {
        let (slot, words): (usize, usize) = (kani::any(), kani::any());
        kani::assume(slot < SLOTS && words <= SLOT_WORDS);
        assert_eq!(decode(encode(slot, words)), Some((slot, words)));
    }

    /// Whatever a peer writes into its cursors, the invariants the send and receive paths subtract
    /// under still hold, so no occupancy calculation can wrap.
    #[kani::proof]
    fn any_cursor_preserves_the_occupancy_invariant() {
        let (head, peer_tail, tail, peer_head): (u64, u64, u64, u64) = (kani::any(), kani::any(), kani::any(), kani::any());
        let full = SLOTS as u64;
        kani::assume(peer_tail <= head && head - peer_tail <= full);
        kani::assume(tail <= peer_head && peer_head - tail <= full);
        if let Some(next) = checked_advance(peer_tail, kani::any(), head) {
            assert!(next <= head && head - next <= full);
        }
        if let Some(next) = checked_advance(peer_head, kani::any(), tail.saturating_add(full)) {
            assert!(tail <= next && next - tail <= full);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> Box<LinkPage> {
        // SAFETY: LinkPage is made only of atomics, for which all-zero bytes are valid.
        unsafe { Box::<LinkPage>::new_zeroed().assume_init() }
    }

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn full_ring_recovers_once_the_consumer_returns_credit() {
        let (a, b) = (page(), page());
        let mut tx = Endpoint::new(&a, &b);
        let mut rx = Endpoint::new(&b, &a);
        for i in 0..SLOTS as u64 {
            tx.try_send(&[i]).unwrap();
        }
        assert_eq!(tx.try_send(&[0]), Err(SendError::Full));
        assert_eq!(rx.try_recv(|p| p.word(0)), Ok(Some(0)));
        assert_eq!(tx.try_send(&[99]), Ok(()));
    }

    #[test]
    fn empty_payload_reads_as_none() {
        let (a, b) = (page(), page());
        let mut tx = Endpoint::new(&a, &b);
        let mut rx = Endpoint::new(&b, &a);
        tx.try_send(&[]).unwrap();
        assert_eq!(rx.try_recv(|p| p.word(0)), Ok(None));
    }

    #[test]
    fn oversized_payload_is_rejected() {
        let (a, b) = (page(), page());
        let mut tx = Endpoint::new(&a, &b);
        assert_eq!(tx.try_send(&[0; SLOT_WORDS + 1]), Err(SendError::TooLong));
    }

    #[test]
    fn duplex_threads_preserve_order_and_content() {
        let (a, b) = (page(), page());
        const N: u64 = 200_000;
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut ep = Endpoint::new(&a, &b);
                let (mut sent, mut got) = (0, 0);
                while sent < N || got < N {
                    if sent < N && ep.try_send(&[sent, !sent, sent * 3]).is_ok() {
                        sent += 1;
                    }
                    if let Ok(v) = ep.try_recv(|p| p.word(0)) {
                        assert_eq!(v, Some(got ^ 0xabcd));
                        got += 1;
                    }
                }
            });
            s.spawn(|| {
                let mut ep = Endpoint::new(&b, &a);
                for expected in 0..N {
                    let words = loop {
                        match ep.try_recv(|p| [p.word(0), p.word(1), p.word(2)]) {
                            Ok(w) => break w,
                            Err(RecvError::Empty) => std::hint::spin_loop(),
                            Err(e) => panic!("{e:?}"),
                        }
                    };
                    assert_eq!(words, [expected, !expected, expected * 3].map(Some));
                    while ep.try_send(&[expected ^ 0xabcd]).is_err() {
                        std::hint::spin_loop();
                    }
                }
            });
        });
    }

    /// A malicious peer scribbles over every field it controls. The victim may see garbage payloads
    /// or `PeerCorrupt`, but must never index out of bounds (which would panic here).
    #[test]
    fn hostile_peer_cannot_escape_the_arena() {
        let (mine, theirs) = (page(), page());
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..200 {
            let mut victim = Endpoint::new(&mine, &theirs);
            for _ in 0..2_000 {
                let r = xorshift(&mut seed);
                match r % 5 {
                    0 => theirs.head.0.store(xorshift(&mut seed), Ordering::Relaxed),
                    1 => theirs.head.0.store(victim.tail + r % 2048, Ordering::Relaxed),
                    2 => theirs.tail.0.store(xorshift(&mut seed) >> (r % 64), Ordering::Relaxed),
                    3 => theirs.descriptors[(r >> 8) as usize % SLOTS].store(xorshift(&mut seed) >> (r % 32), Ordering::Relaxed),
                    _ => theirs.descriptors[victim.tail as usize % SLOTS].store(encode((r >> 8) as usize % 2048, (r >> 40) as usize % 256), Ordering::Relaxed),
                }
                let _ = victim.try_recv(|p| (p.word(0), p.words().fold(0u64, u64::wrapping_add)));
                let _ = victim.try_send(&[r; 4]);
            }
        }
    }

    #[test]
    fn descriptor_decoding_is_exact_at_the_boundaries() {
        assert_eq!(decode(encode(SLOTS - 1, SLOT_WORDS)), Some((SLOTS - 1, SLOT_WORDS)));
        assert_eq!(decode(encode(SLOTS, 1)), None);
        assert_eq!(decode(encode(0, SLOT_WORDS + 1)), None);
        assert_eq!(decode(encode(0, 1) + 8), None);
    }
}
