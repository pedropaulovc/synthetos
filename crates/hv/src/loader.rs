//! Places a unikernel image, its page tables and its boot info into a partition's private memory.
use core::ptr::{copy_nonoverlapping, write_bytes};
use synthetos_abi::{BOOT_INFO, BootInfo, LINK_IN_VA, LINK_OUT_VA, PAGE_TABLES, PRIVATE_VA};
use synthetos_plan::{Extent, FRAME};

fn field<const N: usize>(image: &[u8], at: usize) -> [u8; N] {
    image[at..at + N].try_into().unwrap()
}

/// Copies an ELF64 image linked at `PRIVATE_VA + IMAGE`. Returns its entry point.
pub fn load(image: &[u8], memory: Extent) -> Result<u64, &'static str> {
    if &image[..4] != b"\x7fELF" {
        return Err("guest image is not ELF");
    }
    // SAFETY: the plan gave this partition exclusive use of `memory`, and it is not running yet.
    unsafe { write_bytes(memory.base as *mut u8, 0, memory.bytes as usize) };
    let table = u64::from_le_bytes(field(image, 32)) as usize;
    let entry_size = u16::from_le_bytes(field(image, 54)) as usize;
    let count = u16::from_le_bytes(field(image, 56)) as usize;
    for header in (0..count).map(|i| table + i * entry_size) {
        if u32::from_le_bytes(field(image, header)) != 1 {
            continue;
        }
        let [offset, va, _, file_bytes, memory_bytes] = [8, 16, 24, 32, 40].map(|o| u64::from_le_bytes(field(image, header + o)));
        let start = va.checked_sub(PRIVATE_VA).ok_or("guest segment below its private memory")?;
        if start + memory_bytes > memory.bytes || file_bytes > memory_bytes {
            return Err("guest segment does not fit its partition");
        }
        let source = &image[offset as usize..(offset + file_bytes) as usize];
        // SAFETY: bounds checked just above.
        unsafe { copy_nonoverlapping(source.as_ptr(), (memory.base + start) as *mut u8, source.len()) };
    }
    Ok(u64::from_le_bytes(field(image, 24)))
}

/// Guest page tables grant read/write/execute everywhere. They are a convenience, not a boundary:
/// the guest owns them and may rewrite them. Only the EPT confines it.
pub fn map(memory: Extent, (outbound, inbound): (u64, u64)) {
    const PRESENT_WRITE: u64 = 3;
    const LARGE: u64 = 1 << 7;
    let base = memory.base + PAGE_TABLES;
    let put = |table: u64, index: u64, value: u64| {
        // SAFETY: the four tables lie in the first 16 KiB of private memory, zeroed by `load`.
        unsafe { ((base + table * 0x1000 + index * 8) as *mut u64).write_volatile(value) };
    };
    put(0, 0, (base + 0x1000) | PRESENT_WRITE);
    put(1, PRIVATE_VA >> 30, (base + 0x2000) | PRESENT_WRITE);
    put(1, LINK_OUT_VA >> 30, (base + 0x3000) | PRESENT_WRITE);
    for i in 0..memory.bytes / FRAME {
        put(2, i, (memory.base + i * FRAME) | PRESENT_WRITE | LARGE);
    }
    put(3, (LINK_OUT_VA >> 21) % 512, outbound | PRESENT_WRITE | LARGE);
    put(3, (LINK_IN_VA >> 21) % 512, inbound | PRESENT_WRITE | LARGE);
}

pub fn write_boot_info(memory: Extent, info: BootInfo) {
    // SAFETY: inside private memory, zeroed by `load`, guest not running yet.
    unsafe { ((memory.base + BOOT_INFO) as *mut BootInfo).write_volatile(info) };
}
