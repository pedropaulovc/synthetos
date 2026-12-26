//! What the bootloader and ACPI tell us: usable RAM, the command line and the list of cores.
//!
//! Firmware tables are often wrong. Every read is checked, and a table that does not parse is an error
//! to report, never a panic.
use crate::serial::{REGISTERS, Uart};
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

const COMMAND_LINE: u32 = 1;
const MEMORY_MAP: u32 = 6;
const ACPI_1_RSDP: u32 = 14;
const ACPI_2_RSDP: u32 = 15;

/// What the multiboot2 loader left in memory.
pub struct BootInformation(&'static [u8]);

impl BootInformation {
    /// # Safety
    /// `magic` and `info` must be the values the bootloader passed in EAX and EBX.
    pub unsafe fn new(magic: u32, info: u64) -> Result<Self, &'static str> {
        if magic != MB2_MAGIC {
            return Err("not started by a multiboot2 loader");
        }
        // SAFETY: the loader guarantees total_size bytes at `info`.
        Ok(Self(unsafe { bytes(info, u64::from(u32_at(bytes(info, 8)?, 0)?))? }))
    }

    /// `(kind, contents)` of each tag. Ends after the first malformed one.
    fn tags(&self) -> impl Iterator<Item = Result<(u32, &'static [u8]), &'static str>> {
        let mut rest = self.0.get(8..).unwrap_or(&[]);
        core::iter::from_fn(move || {
            const END: u32 = 0;
            let kind = u32_at(rest, 0).ok().filter(|&kind| kind != END)?;
            let size = u32_at(rest, 4).unwrap_or(0) as usize;
            let body = rest.get(8..size).ok_or(TRUNCATED);
            rest = if body.is_ok() { rest.get(size.next_multiple_of(8)..).unwrap_or(&[]) } else { &[] };
            Some(body.map(|body| (kind, body)))
        })
    }

    /// Servers place some tables above 4 GiB. Unreadable ones are skipped.
    fn acpi_table(&self, signature: &[u8; 4]) -> Option<&'static [u8]> {
        let rsdp = |wanted| self.tags().flatten().find(|(kind, _)| *kind == wanted).map(|(_, body)| body);
        let rsdp = rsdp(ACPI_2_RSDP).or_else(|| rsdp(ACPI_1_RSDP))?;
        let xsdt = if *rsdp.get(15)? >= 2 { u64_at(rsdp, 24).ok()? } else { 0 };
        let rsdt = u64::from(u32_at(rsdp, 16).ok()?);
        find_table(xsdt, 8, signature).or_else(|| find_table(rsdt, 4, signature))
    }

    /// The console the firmware uses, from the ACPI serial port console redirection table.
    pub fn console(&self) -> Option<Uart> {
        const SYSTEM_MEMORY: u8 = 0;
        const SYSTEM_IO: u8 = 1;
        /// Full 16550, 16450, and "16550 with the parameters given in the address".
        const COMPATIBLE: [u8; 3] = [0x00, 0x01, 0x12];
        const PAGE: u64 = 2 << 20;
        let table = self.acpi_table(b"SPCR")?;
        let [interface, space, width, access] = [36, 40, 41, 43].map(|i| table.get(i).copied());
        // Access size 0 is "undefined" and 1 is bytes. Anything wider means the registers are spread out.
        if !COMPATIBLE.contains(&interface?) || access? > 1 {
            return None;
        }
        let registers = u64::from(REGISTERS);
        match (space?, width?, u64_at(table, 44).ok()?) {
            (_, _, 0) => None,
            (SYSTEM_MEMORY, 8, address) if address < MAPPED && address % PAGE <= PAGE - registers => Some(Uart::Memory(address)),
            (SYSTEM_IO, _, port) if port <= 0x1_0000 - registers => Some(Uart::Port(port as u16)),
            _ => None,
        }
    }
}

impl Firmware {
    pub fn read(boot: &BootInformation) -> Result<Self, &'static str> {
        let mut fw = Self { ram: [Extent::EMPTY; 32], ram_count: 0, apic_ids: [0; 512], apic_count: 0, command_line: [0; 256], command_line_len: 0 };
        for tag in boot.tags() {
            let (kind, body) = tag?;
            match kind {
                COMMAND_LINE => fw.copy_command_line(body),
                MEMORY_MAP => fw.read_memory_map(body)?,
                _ => {}
            }
        }
        // Only the MADT matters here.
        let madt = boot.acpi_table(b"APIC").ok_or("no readable MADT")?;
        fw.read_madt(madt.get(44..).ok_or(TRUNCATED)?)?;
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
