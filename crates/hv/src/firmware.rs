//! What the bootloader and ACPI tell us: usable RAM, the command line and the list of cores.
//!
//! Firmware tables are often wrong. Every read is checked, and a table that does not parse is an error
//! to report, never a panic.
use synthetos_plan::Extent;

pub const MAX_CORES: usize = 16;
const MB2_MAGIC: u32 = 0x36d7_6289;
/// Everything read here must lie inside the identity mapping built by the entry stub.
const MAPPED: u64 = 1 << 32;
const TRUNCATED: &str = "truncated firmware table";

pub struct Firmware {
    pub ram: [Extent; 32],
    pub ram_count: usize,
    pub apic_ids: [u32; 512],
    pub apic_count: usize,
    command_line: [u8; 256],
    command_line_len: usize,
}

/// # Safety
/// The range must be initialised and never written again.
unsafe fn bytes(address: u64, len: u64) -> Result<&'static [u8], &'static str> {
    if address == 0 || address.checked_add(len).is_none_or(|end| end > MAPPED) {
        return Err("firmware table outside the 4 GiB boot mapping");
    }
    // SAFETY: mapped, as just checked; the rest is the caller's promise.
    Ok(unsafe { core::slice::from_raw_parts(address as *const u8, len as usize) })
}

fn u32_at(data: &[u8], offset: usize) -> Result<u32, &'static str> {
    let field = data.get(offset..).and_then(|rest| rest.first_chunk()).ok_or(TRUNCATED)?;
    Ok(u32::from_le_bytes(*field))
}

fn u64_at(data: &[u8], offset: usize) -> Result<u64, &'static str> {
    let field = data.get(offset..).and_then(|rest| rest.first_chunk()).ok_or(TRUNCATED)?;
    Ok(u64::from_le_bytes(*field))
}

/// A whole ACPI table, header included.
fn acpi_table(address: u64) -> Result<&'static [u8], &'static str> {
    const HEADER: u64 = 36;
    // SAFETY: ACPI tables are static; the length field sits at offset 4 of the fixed-size header.
    unsafe {
        let len = u64::from(u32_at(bytes(address, HEADER)?, 4)?);
        if len < HEADER {
            return Err(TRUNCATED);
        }
        bytes(address, len)
    }
}

/// Searches an XSDT (8-byte pointers) or RSDT (4-byte pointers).
fn find_table(root: u64, width: usize, signature: &[u8; 4]) -> Option<&'static [u8]> {
    let pointers = acpi_table(root).ok()?[36..].chunks_exact(width);
    let address = |pointer: &[u8]| pointer.iter().rev().fold(0, |value, byte| value << 8 | u64::from(*byte));
    pointers.filter_map(|pointer| acpi_table(address(pointer)).ok()).find(|table| table.starts_with(signature))
}

impl Firmware {
    /// # Safety
    /// `magic` and `info` must be the values the bootloader passed in EAX and EBX.
    pub unsafe fn read(magic: u32, info: u64) -> Result<Self, &'static str> {
        if magic != MB2_MAGIC {
            return Err("not started by a multiboot2 loader");
        }
        let mut fw = Self { ram: [Extent::EMPTY; 32], ram_count: 0, apic_ids: [0; 512], apic_count: 0, command_line: [0; 256], command_line_len: 0 };
        // SAFETY: the loader guarantees total_size bytes at `info`.
        let info = unsafe { bytes(info, u64::from(u32_at(bytes(info, 8)?, 0)?))? };
        let mut rsdp = None;
        let mut at = 8;
        while at + 8 <= info.len() {
            let (kind, size) = (u32_at(info, at)?, u32_at(info, at + 4)? as usize);
            let body = info.get(at + 8..at + size).ok_or(TRUNCATED)?;
            match kind {
                0 => break,
                1 => fw.copy_command_line(body),
                6 => fw.read_memory_map(body)?,
                14 => rsdp = rsdp.or(Some(body)),
                15 => rsdp = Some(body),
                _ => {}
            }
            at += size.next_multiple_of(8);
        }
        fw.read_cores(rsdp.ok_or("no ACPI RSDP")?)?;
        Ok(fw)
    }

    /// Copied, because the loader's buffer may sit in memory that a partition is about to receive.
    fn copy_command_line(&mut self, body: &[u8]) {
        let text = body.split(|b| *b == 0).next().unwrap_or(&[]);
        self.command_line_len = text.len().min(self.command_line.len());
        self.command_line[..self.command_line_len].copy_from_slice(&text[..self.command_line_len]);
    }

    pub fn command_line(&self) -> &str {
        core::str::from_utf8(&self.command_line[..self.command_line_len]).unwrap_or("")
    }

    fn read_memory_map(&mut self, body: &[u8]) -> Result<(), &'static str> {
        const ENTRY: usize = 24;
        const AVAILABLE: u32 = 1;
        let entry_size = u32_at(body, 0)? as usize;
        if entry_size < ENTRY {
            return Err(TRUNCATED);
        }
        for entry in body.get(8..).ok_or(TRUNCATED)?.chunks_exact(entry_size) {
            let extent = Extent { base: u64_at(entry, 0)?, bytes: u64_at(entry, 8)? };
            let usable = u32_at(entry, 16)? == AVAILABLE && extent.base.checked_add(extent.bytes).is_some();
            if usable && self.ram_count < self.ram.len() {
                self.ram[self.ram_count] = extent;
                self.ram_count += 1;
            }
        }
        Ok(())
    }

    fn read_cores(&mut self, rsdp: &[u8]) -> Result<(), &'static str> {
        let revision = *rsdp.get(15).ok_or(TRUNCATED)?;
        let xsdt = if revision >= 2 { u64_at(rsdp, 24)? } else { 0 };
        let rsdt = u64::from(u32_at(rsdp, 16)?);
        // Servers place some tables above 4 GiB. Only the MADT matters here, so unreadable ones are skipped.
        let madt = find_table(xsdt, 8, b"APIC").or_else(|| find_table(rsdt, 4, b"APIC")).ok_or("no readable MADT")?;
        self.read_madt(madt.get(44..).ok_or(TRUNCATED)?)
    }

    fn read_madt(&mut self, mut entries: &[u8]) -> Result<(), &'static str> {
        const ENABLED: u32 = 1;
        while let [kind, size, ..] = *entries {
            let size = usize::from(size);
            if size < 2 || size > entries.len() {
                return Err("malformed MADT");
            }
            let (entry, rest) = entries.split_at(size);
            let core = match kind {
                0 => Some((u32::from(*entry.get(3).ok_or(TRUNCATED)?), u32_at(entry, 4)?)),
                9 => Some((u32_at(entry, 4)?, u32_at(entry, 8)?)),
                _ => None,
            };
            if let Some((id, flags)) = core
                && flags & ENABLED != 0
                && self.apic_count < self.apic_ids.len()
            {
                self.apic_ids[self.apic_count] = id;
                self.apic_count += 1;
            }
            entries = rest;
        }
        Ok(())
    }

    pub fn ram(&self) -> &[Extent] {
        &self.ram[..self.ram_count]
    }

    pub fn option(&self, key: &str) -> Option<&str> {
        self.command_line().split_ascii_whitespace().find_map(|word| word.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
    }

    pub fn number(&self, key: &str, default: u64) -> u64 {
        self.option(key).and_then(|v| v.parse().ok()).unwrap_or(default)
    }
}
