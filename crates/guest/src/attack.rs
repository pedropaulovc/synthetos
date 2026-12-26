//! Deliberate escapes. Each function should end with the hypervisor stopping this partition; if it
//! returns, the attack succeeded.
use crate::hypercall;
use core::arch::asm;
use synthetos_abi::{Attack, BootInfo, HYPERCALL_DONE, LINK_IN_VA, PAGE_TABLES, PRIVATE_VA};

/// Points a spare virtual address at any physical frame. Nothing stops a guest doing this, which is
/// the point: its own page tables are not a security boundary.
fn aim_at(physical: u64) -> *mut u64 {
    const WINDOW: u64 = PRIVATE_VA + 0x3FE0_0000;
    const FRAME: u64 = 2 * 1024 * 1024;
    let entry = (PRIVATE_VA + PAGE_TABLES + 0x2000 + 511 * 8) as *mut u64;
    // SAFETY: edits this partition's own page directory, then flushes the stale entry.
    unsafe {
        entry.write_volatile(physical & !(FRAME - 1) | 0x83);
        asm!("invlpg [{}]", in(reg) WINDOW);
    }
    (WINDOW + physical % FRAME) as *mut u64
}

pub fn run(info: &BootInfo) -> ! {
    // SAFETY: every arm is meant to be stopped by the hypervisor; nothing after it relies on state.
    unsafe {
        match info.attack {
            Attack::None => {}
            Attack::ReadHypervisor => {
                aim_at(info.target_pa).read_volatile();
            }
            Attack::WritePeer => aim_at(info.target_pa).write_volatile(0xdead),
            Attack::WriteInboundLink => {
                (LINK_IN_VA as *const u64).read_volatile(); // allowed
                (LINK_IN_VA as *mut u64).write_volatile(0xdead); // not allowed
            }
            Attack::ExecuteLink => asm!("call {}", in(reg) LINK_IN_VA),
            Attack::SendInitIpi => wrmsr(0x830, info.target_apic_id << 32 | 0x4500),
            Attack::PortReset => asm!("out dx, al", in("dx") 0xCF9u16, in("al") 6u8),
            Attack::WriteMtrr => wrmsr(0x2FF, 0),
            Attack::EnterVmx => asm!("vmxon [{}]", in(reg) &0u64),
            Attack::FlushSharedCache => asm!("wbinvd"),
            Attack::DisableCaching => asm!("mov {t}, cr0", "bts {t}, 30", "mov cr0, {t}", t = out(reg) _),
            Attack::TripleFault => asm!("ud2"),
            Attack::Hang => loop {
                asm!("cli", "pause");
            },
        }
    }
    hypercall(HYPERCALL_DONE, 666);
    loop {
        core::hint::spin_loop();
    }
}

unsafe fn wrmsr(msr: u32, value: u64) {
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32) };
}
