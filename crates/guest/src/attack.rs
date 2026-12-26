//! Deliberate escapes. Each function should end with the hypervisor stopping this partition; if it
//! returns, the attack succeeded.
use crate::hypercall;
use core::arch::{asm, global_asm};
use synthetos_abi::{Attack, BootInfo, HYPERCALL_DONE, HYPERCALL_HOT_BEGIN, HYPERCALL_HOT_END, LINK_IN_VA, PAGE_TABLES, PRIVATE_VA};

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

// Drops to compatibility mode, turns paging off, then forces a VM exit to see whether the hypervisor can
// still resume. Runs from an address where virtual equals physical, or it would lose its own code.
global_asm!(
    "leave_long_mode:",
    "lea rax, [rip + 3f]",
    "mov [rip + 4f + 2], rax",
    "lgdt [rip + 4f]",
    "push 8",
    "lea rax, [rip + 2f]",
    "push rax",
    "retfq",
    ".code32",
    "2: mov eax, cr0",
    "and eax, 0x7fffffff",
    "mov cr0, eax",
    "xor eax, eax",
    "cpuid",
    "mov ebx, 666",
    "mov eax, 3",
    "vmcall",
    "5: jmp 5b",
    ".code64",
    ".balign 8",
    "3: .quad 0, 0x00CF9B000000FFFF",
    "4: .word 15",
    ".quad 0",
);

unsafe extern "C" {
    fn leave_long_mode();
}

/// Maps private memory at virtual = physical and returns where `function` appears there.
fn identity_alias(function: u64, private_pa: u64) -> u64 {
    const TABLES: u64 = PRIVATE_VA + PAGE_TABLES;
    const PRESENT_WRITE: u64 = 3;
    let tables_pa = private_pa + PAGE_TABLES;
    for frame in (0..8).map(|i| private_pa + i * 0x20_0000) {
        let slot = (TABLES + 0x1000 + (frame >> 30) * 8) as *mut u64;
        // SAFETY: edits this partition's own page tables. A slot that is already in use keeps its page
        // directory; otherwise the unused page at +0x4000 becomes one.
        unsafe {
            if slot.read_volatile() == 0 {
                slot.write_volatile((tables_pa + 0x4000) | PRESENT_WRITE);
            }
            let directory = TABLES + (slot.read_volatile() & !0xfff) - tables_pa;
            ((directory + (frame >> 21) % 512 * 8) as *mut u64).write_volatile(frame | 0x80 | PRESENT_WRITE);
        }
    }
    function - PRIVATE_VA + private_pa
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
            Attack::LeaveLongMode => {
                let alias = identity_alias(leave_long_mode as *const () as u64, info.private_pa);
                asm!("jmp {}", in(reg) alias, options(noreturn));
            }
            // Claims a measured window that was never opened, to fake a zero-exit result.
            Attack::ForgeWindow => hypercall(HYPERCALL_HOT_END, 0),
            // Closes an empty window, takes an exit in a second one, then claims success without closing it.
            Attack::AbandonWindow => {
                hypercall(HYPERCALL_HOT_BEGIN, 0);
                hypercall(HYPERCALL_HOT_END, 0);
                hypercall(HYPERCALL_HOT_BEGIN, 0);
                crate::wait::has_user_wait();
                hypercall(HYPERCALL_DONE, 0);
            }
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
