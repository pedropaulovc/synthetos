//! What the bootloader and ACPI tell us: usable RAM, the command line and the list of cores.
use synthetos_plan::Extent;

pub const MAX_CORES: usize = 16;
const MB2_MAGIC: u32 = 0x36d7_6289;

pub struct Firmware {
    pub ram: [Extent; 32],
    pub ram_count: usize,
    pub apic_ids: [u32; 512],
    pub apic_count: usize,
    command_line: [u8; 256],
    command_line_len: usize,
}

/// # Safety
/// `address..address + len` must be mapped, initialised and never written again.
unsafe fn bytes(address: u64, len: usize) -> &'static [u8] {
    unsafe { core::slice::from_raw_parts(address as *const u8, len) }
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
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
        let info = unsafe { bytes(info, u32_at(bytes(info, 8), 0) as usize) };
        let mut rsdp = None;
        let mut at = 8;
        while at + 8 <= info.len() {
            let (kind, size) = (u32_at(info, at), u32_at(info, at + 4) as usize);
            let body = &info[at + 8..at + size];
            match kind {
                0 => break,
                1 => fw.copy_command_line(body),
                6 => fw.read_memory_map(body),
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

    fn read_memory_map(&mut self, body: &[u8]) {
        let entry_size = u32_at(body, 0) as usize;
        for entry in body[8..].chunks_exact(entry_size) {
            let available = u32_at(entry, 16) == 1;
            if available && self.ram_count < self.ram.len() {
                self.ram[self.ram_count] = Extent { base: u64_at(entry, 0), bytes: u64_at(entry, 8) };
                self.ram_count += 1;
            }
        }
    }

    fn read_cores(&mut self, rsdp: &[u8]) -> Result<(), &'static str> {
        let extended = rsdp[15] >= 2 && rsdp.len() >= 36;
        let (root, width) = if extended { (u64_at(rsdp, 24), 8) } else { (u64::from(u32_at(rsdp, 16)), 4) };
        let root = acpi_table(root);
        for pointer in root[36..].chunks_exact(width) {
            let address = if width == 8 { u64_at(pointer, 0) } else { u64::from(u32_at(pointer, 0)) };
            let table = acpi_table(address);
            if &table[..4] == b"APIC" {
                self.read_madt(&table[44..]);
                return Ok(());
            }
        }
        Err("no MADT")
    }

    fn read_madt(&mut self, mut entries: &[u8]) {
        while entries.len() >= 2 {
            let (kind, size) = (entries[0], entries[1] as usize);
            let core = match kind {
                0 => Some((u32::from(entries[3]), u32_at(entries, 4))),
                9 => Some((u32_at(entries, 4), u32_at(entries, 8))),
                _ => None,
            };
            if let Some((id, flags)) = core
                && flags & 1 != 0
                && self.apic_count < self.apic_ids.len()
            {
                self.apic_ids[self.apic_count] = id;
                self.apic_count += 1;
            }
            if size < 2 || size > entries.len() {
                return;
            }
            entries = &entries[size..];
        }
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

fn acpi_table(address: u64) -> &'static [u8] {
    assert!(address < 0xffff_0000, "ACPI table above the 4 GiB boot mapping");
    // SAFETY: firmware tables are static and below 4 GiB (checked); the length field is at offset 4.
    unsafe { bytes(address, u32_at(bytes(address, 8), 4) as usize) }
}
