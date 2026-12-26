//! Contract between the hypervisor and the unikernels it launches.
#![no_std]

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// Guest-virtual layout, built by the hypervisor. Guest-physical equals host-physical.
pub const PRIVATE_VA: u64 = 0x4000_0000;
pub const LINK_OUT_VA: u64 = 0x8000_0000;
pub const LINK_IN_VA: u64 = 0x8020_0000;

/// Offsets inside a partition's private memory. The image is linked at `PRIVATE_VA + IMAGE`.
pub const PAGE_TABLES: u64 = 0x0;
pub const BOOT_INFO: u64 = 0x8000;
pub const CONSOLE: u64 = 0x1_0000;
pub const STACK_TOP: u64 = 0x10_0000;
pub const IMAGE: u64 = 0x10_0000;

pub const HYPERCALL_HOT_BEGIN: u64 = 1;
pub const HYPERCALL_HOT_END: u64 = 2;
pub const HYPERCALL_DONE: u64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Role {
    Initiator,
    Responder,
    Attacker,
}

/// What a hostile partition tries. The hypervisor must stop each one without disturbing the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Attack {
    None,
    ReadHypervisor,
    WritePeer,
    WriteInboundLink,
    ExecuteLink,
    SendInitIpi,
    PortReset,
    WriteMtrr,
    EnterVmx,
    FlushSharedCache,
    DisableCaching,
    TripleFault,
    Hang,
}

impl Attack {
    pub const ALL: [(&'static str, Self); 13] = [
        ("none", Self::None),
        ("read_hypervisor", Self::ReadHypervisor),
        ("write_peer", Self::WritePeer),
        ("write_inbound_link", Self::WriteInboundLink),
        ("execute_link", Self::ExecuteLink),
        ("send_init_ipi", Self::SendInitIpi),
        ("port_reset", Self::PortReset),
        ("write_mtrr", Self::WriteMtrr),
        ("enter_vmx", Self::EnterVmx),
        ("flush_shared_cache", Self::FlushSharedCache),
        ("disable_caching", Self::DisableCaching),
        ("triple_fault", Self::TripleFault),
        ("hang", Self::Hang),
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(n, _)| *n == name).map(|(_, a)| *a)
    }
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct BootInfo {
    pub role: Role,
    pub attack: Attack,
    /// Physical base of private memory, needed to program DMA (and to aim attacks).
    pub private_pa: u64,
    /// A physical address in someone else's memory, for the attacker only.
    pub target_pa: u64,
    pub target_apic_id: u64,
    pub round_trips: u64,
    pub stream_messages: u64,
    /// CPUID instructions to run inside the measured window. A control: the run must then fail.
    pub canary_exits: u64,
}

pub const CONSOLE_BYTES: usize = 32 * 1024;

/// Guest-written log, polled by the housekeeping core so that printing never causes a VM exit.
#[repr(C, align(64))]
pub struct Console {
    head: AtomicU64,
    bytes: [AtomicU8; CONSOLE_BYTES],
}

impl Console {
    /// Single writer: the owning partition.
    pub fn push(&self, text: &[u8]) {
        let head = self.head.load(Ordering::Relaxed);
        for (i, byte) in text.iter().enumerate() {
            self.bytes[(head as usize + i) % CONSOLE_BYTES].store(*byte, Ordering::Relaxed);
        }
        self.head.store(head + text.len() as u64, Ordering::Release);
    }

    /// Reads bytes past `cursor`. The writer is untrusted, so at most one buffer's worth is returned
    /// per call and unprintable bytes are replaced.
    pub fn drain(&self, cursor: &mut u64, mut emit: impl FnMut(u8)) {
        let head = self.head.load(Ordering::Acquire);
        let pending = head.wrapping_sub(*cursor).min(CONSOLE_BYTES as u64);
        for i in 0..pending {
            let byte = self.bytes[(cursor.wrapping_add(i) % CONSOLE_BYTES as u64) as usize].load(Ordering::Relaxed);
            let printable = byte == b'\n' || (0x20..0x7f).contains(&byte);
            emit(if printable { byte } else { b'?' });
        }
        *cursor = head;
    }
}
