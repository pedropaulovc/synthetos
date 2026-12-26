//! The static partitioning plan: which physical 2 MiB frame belongs to whom.
//!
//! `Plan` is the policy. `EptTables` lowers one partition's view of it into the structure the CPU
//! walks. `audit` then re-derives the policy from the finished tables and compares, so a bug in the
//! builder is caught before the first VMLAUNCH rather than trusted.
#![cfg_attr(not(test), no_std)]

pub const FRAME: u64 = 2 * 1024 * 1024;
pub const MAX_PARTITIONS: usize = 8;
pub const MAX_LINKS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub base: u64,
    pub bytes: u64,
}

impl Extent {
    pub const EMPTY: Self = Self { base: 0, bytes: 0 };

    pub fn end(&self) -> u64 {
        self.base + self.bytes
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.base < other.end() && other.base < self.end()
    }

    pub fn contains(&self, other: &Self) -> bool {
        self.base <= other.base && other.end() <= self.end()
    }

    fn frames(&self) -> impl Iterator<Item = u64> + use<> {
        let base = self.base;
        (0..self.bytes / FRAME).map(move |i| base + i * FRAME)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Access {
    /// Private memory: read, write, execute.
    Private = 0b111,
    /// The outbound half of a link: read, write.
    LinkOut = 0b011,
    /// The inbound half of a link: read only.
    LinkIn = 0b001,
}

impl Access {
    fn writable(self) -> bool {
        self as u64 & 0b010 != 0
    }
}

/// Two frames shared by `a` and `b`; each side writes only its own.
#[derive(Debug, Clone, Copy)]
pub struct Link {
    pub a: usize,
    pub b: usize,
    pub written_by_a: u64,
    pub written_by_b: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    Misaligned,
    OutsideRam,
    OverlapsHypervisor,
    OverlapsPartition,
    TooManyPartitions,
    TooManyLinks,
    BadLinkPeer,
    OutOfTables,
    /// `audit` was not given exactly one set of tables per partition.
    MissingTables,
    /// The finished EPT does not match the plan at this guest-physical address.
    AuditMismatch(u64),
}

#[derive(Debug, Clone, Copy)]
pub struct Plan {
    hypervisor: Extent,
    memory: [Extent; MAX_PARTITIONS],
    partitions: usize,
    links: [Link; MAX_LINKS],
    link_count: usize,
}

impl Plan {
    pub fn new(hypervisor: Extent) -> Self {
        let none = Link { a: 0, b: 0, written_by_a: 0, written_by_b: 0 };
        Self { hypervisor, memory: [Extent::EMPTY; MAX_PARTITIONS], partitions: 0, links: [none; MAX_LINKS], link_count: 0 }
    }

    pub fn partitions(&self) -> usize {
        self.partitions
    }

    pub fn memory(&self, partition: usize) -> Extent {
        self.memory[..self.partitions][partition]
    }

    pub fn links(&self) -> &[Link] {
        &self.links[..self.link_count]
    }

    pub fn add_partition(&mut self, memory: Extent, ram: &[Extent]) -> Result<usize, PlanError> {
        if self.partitions == MAX_PARTITIONS {
            return Err(PlanError::TooManyPartitions);
        }
        self.claim(memory, ram)?;
        self.memory[self.partitions] = memory;
        self.partitions += 1;
        Ok(self.partitions - 1)
    }

    pub fn add_link(&mut self, link: Link, ram: &[Extent]) -> Result<(), PlanError> {
        if self.link_count == MAX_LINKS {
            return Err(PlanError::TooManyLinks);
        }
        if link.a == link.b || link.a >= self.partitions || link.b >= self.partitions {
            return Err(PlanError::BadLinkPeer);
        }
        if link.written_by_a == link.written_by_b {
            return Err(PlanError::OverlapsPartition);
        }
        self.claim(Extent { base: link.written_by_a, bytes: FRAME }, ram)?;
        self.claim(Extent { base: link.written_by_b, bytes: FRAME }, ram)?;
        self.links[self.link_count] = link;
        self.link_count += 1;
        Ok(())
    }

    /// The access `partition` has to the frame at `frame`, or `None` if it must fault.
    pub fn access(&self, partition: usize, frame: u64) -> Option<Access> {
        let unit = Extent { base: frame, bytes: FRAME };
        if self.memory[..self.partitions][partition].contains(&unit) {
            return Some(Access::Private);
        }
        self.links().iter().find_map(|link| {
            let (out, inbound) = match partition {
                p if p == link.a => (link.written_by_a, link.written_by_b),
                p if p == link.b => (link.written_by_b, link.written_by_a),
                _ => return None,
            };
            match frame {
                f if f == out => Some(Access::LinkOut),
                f if f == inbound => Some(Access::LinkIn),
                _ => None,
            }
        })
    }

    fn claim(&self, extent: Extent, ram: &[Extent]) -> Result<(), PlanError> {
        if extent.bytes == 0 || !extent.base.is_multiple_of(FRAME) || !extent.bytes.is_multiple_of(FRAME) {
            return Err(PlanError::Misaligned);
        }
        if extent.base.checked_add(extent.bytes).is_none() || !ram.iter().any(|r| r.contains(&extent)) {
            return Err(PlanError::OutsideRam);
        }
        if extent.overlaps(&self.hypervisor) {
            return Err(PlanError::OverlapsHypervisor);
        }
        let link_frames = self.links().iter().flat_map(|l| [l.written_by_a, l.written_by_b]);
        let taken = self.memory[..self.partitions].iter().copied();
        let mut taken = taken.chain(link_frames.map(|base| Extent { base, bytes: FRAME }));
        if taken.any(|t| t.overlaps(&extent)) {
            return Err(PlanError::OverlapsPartition);
        }
        Ok(())
    }
}

const TABLES: usize = 8;
const ENTRIES: usize = 512;
const LARGE: u64 = 1 << 7;
/// Write-back, with IPAT set so that a guest's own page tables cannot make the memory uncacheable.
const WRITE_BACK: u64 = (6 << 3) | (1 << 6);
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
/// Interior entries grant everything; the 2 MiB leaf decides.
const INTERIOR: u64 = 0b111;

#[repr(C, align(4096))]
pub struct Table([u64; ENTRIES]);

/// One partition's EPT: PML4, PDPT and as many page directories as its frames span. Tables refer to
/// each other by address, so this must not move once built and must be identity-mapped.
#[repr(C, align(4096))]
pub struct EptTables {
    tables: [Table; TABLES],
    used: usize,
}

impl EptTables {
    pub const fn new() -> Self {
        Self { tables: [const { Table([0; ENTRIES]) }; TABLES], used: 1 }
    }

    /// Forgets every mapping, so the tables can be rebuilt in place for another plan.
    pub fn clear(&mut self) {
        self.tables.iter_mut().for_each(|table| table.0.fill(0));
        self.used = 1;
    }

    /// Write-back paging structures, 4-level walk.
    pub fn eptp(&self) -> u64 {
        self.address(0) | 6 | (3 << 3)
    }

    pub fn build(&mut self, plan: &Plan, partition: usize) -> Result<(), PlanError> {
        for frame in plan.memory(partition).frames() {
            self.map(frame, Access::Private)?;
        }
        for link in plan.links().iter().flat_map(|l| [l.written_by_a, l.written_by_b]) {
            if let Some(access) = plan.access(partition, link) {
                self.map(link, access)?;
            }
        }
        Ok(())
    }

    fn address(&self, table: usize) -> u64 {
        (&raw const self.tables[table]) as u64
    }

    fn map(&mut self, frame: u64, access: Access) -> Result<(), PlanError> {
        let pdpt = self.descend(0, index(frame, 39))?;
        let pd = self.descend(pdpt, index(frame, 30))?;
        self.tables[pd].0[index(frame, 21)] = frame | LARGE | WRITE_BACK | access as u64;
        Ok(())
    }

    fn descend(&mut self, table: usize, slot: usize) -> Result<usize, PlanError> {
        let entry = self.tables[table].0[slot];
        if entry != 0 {
            return self.lookup(entry & ADDRESS).ok_or(PlanError::OutOfTables);
        }
        if self.used == TABLES {
            return Err(PlanError::OutOfTables);
        }
        let next = self.used;
        self.used += 1;
        self.tables[table].0[slot] = self.address(next) | INTERIOR;
        Ok(next)
    }

    fn lookup(&self, address: u64) -> Option<usize> {
        (0..self.used).find(|&t| self.address(t) == address)
    }

    /// Follows an interior entry, but only if it is bit for bit what the builder writes.
    fn interior(&self, entry: u64) -> Option<usize> {
        self.lookup(entry & ADDRESS).filter(|&t| entry == self.address(t) | INTERIOR)
    }

    /// Visits every present leaf as `(guest_physical, raw_entry)`.
    fn leaves(&self, mut visit: impl FnMut(u64, u64) -> Result<(), PlanError>) -> Result<(), PlanError> {
        for (i4, e4) in present(&self.tables[0]) {
            let pdpt = self.interior(e4).ok_or(PlanError::AuditMismatch((i4 as u64) << 39))?;
            for (i3, e3) in present(&self.tables[pdpt]) {
                let base = ((i4 as u64) << 39) | ((i3 as u64) << 30);
                let pd = self.interior(e3).ok_or(PlanError::AuditMismatch(base))?;
                for (i2, leaf) in present(&self.tables[pd]) {
                    visit(base | ((i2 as u64) << 21), leaf)?;
                }
            }
        }
        Ok(())
    }
}

impl Default for EptTables {
    fn default() -> Self {
        Self::new()
    }
}

fn index(address: u64, shift: u32) -> usize {
    (address >> shift) as usize % ENTRIES
}

fn present(table: &Table) -> impl Iterator<Item = (usize, u64)> {
    table.0.iter().copied().enumerate().filter(|(_, e)| *e != 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditReport {
    pub leaves: usize,
}

/// Re-derives the policy from finished tables. Checks, for every leaf of every partition: it is an
/// identity-mapped write-back 2 MiB page; its permission is exactly what the plan grants; it is not
/// hypervisor memory; and no other partition can write a frame this one can write. Finally checks
/// that nothing the plan grants is missing.
pub fn audit(plan: &Plan, tables: &[&EptTables]) -> Result<AuditReport, PlanError> {
    if tables.len() != plan.partitions() {
        return Err(PlanError::MissingTables);
    }
    let mut leaves = 0;
    for (p, ept) in tables.iter().enumerate() {
        let mut mine = 0;
        ept.leaves(|gpa, leaf| {
            let access = plan.access(p, gpa).ok_or(PlanError::AuditMismatch(gpa))?;
            let expected = gpa | LARGE | WRITE_BACK | access as u64;
            let hypervisor = Extent { base: gpa, bytes: FRAME }.overlaps(&plan.hypervisor);
            let rival = (0..plan.partitions()).any(|q| q != p && access.writable() && plan.access(q, gpa).is_some_and(Access::writable));
            if leaf != expected || hypervisor || rival {
                return Err(PlanError::AuditMismatch(gpa));
            }
            mine += 1;
            Ok(())
        })?;
        let my_links = plan.links().iter().filter(|l| l.a == p || l.b == p).count();
        let granted = (plan.memory(p).bytes / FRAME) as usize + 2 * my_links;
        if mine != granted {
            return Err(PlanError::AuditMismatch(plan.memory(p).base));
        }
        leaves += mine;
    }
    Ok(AuditReport { leaves })
}

/// Proofs run with `make prove`. Bases and sizes are arbitrary 64-bit values; the shape (three
/// partitions, two links) is the largest the prototype builds.
#[cfg(kani)]
mod proofs {
    use super::*;

    fn any_extent() -> Extent {
        Extent { base: kani::any(), bytes: kani::any() }
    }

    fn any_plan() -> Plan {
        let hypervisor = any_extent();
        let ram = [any_extent()];
        kani::assume(hypervisor.base.checked_add(hypervisor.bytes).is_some());
        kani::assume(ram[0].base.checked_add(ram[0].bytes).is_some());
        let mut plan = Plan::new(hypervisor);
        for _ in 0..3 {
            let _ = plan.add_partition(any_extent(), &ram);
        }
        for _ in 0..2 {
            let link = Link { a: kani::any(), b: kani::any(), written_by_a: kani::any(), written_by_b: kani::any() };
            let _ = plan.add_link(link, &ram);
        }
        plan
    }

    /// For every plan the planner accepts and every frame in the address space: at most one partition
    /// can write it, and nobody can reach the hypervisor through it.
    #[kani::proof]
    #[kani::unwind(9)]
    fn accepted_plans_isolate_every_frame() {
        let plan = any_plan();
        let frame: u64 = kani::any();
        kani::assume(frame.is_multiple_of(FRAME) && frame.checked_add(FRAME).is_some());
        let (p, q): (usize, usize) = (kani::any(), kani::any());
        kani::assume(p < plan.partitions() && q < plan.partitions() && p != q);
        let (mine, theirs) = (plan.access(p, frame), plan.access(q, frame));
        assert!(!(mine.is_some_and(Access::writable) && theirs.is_some_and(Access::writable)));
        assert!(!(mine == Some(Access::Private) && theirs.is_some()));
        assert!(mine.is_none() || !Extent { base: frame, bytes: FRAME }.overlaps(&plan.hypervisor));
    }

    /// Guards the proof above against being true only because nothing is ever accepted.
    #[kani::proof]
    #[kani::unwind(9)]
    fn some_plan_uses_everything() {
        let plan = any_plan();
        kani::cover!(plan.partitions() == 3 && plan.links().len() == 2, "three partitions and two links are reachable");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;
    const HV: Extent = Extent { base: 0, bytes: 32 * MB };
    const RAM: [Extent; 1] = [Extent { base: MB, bytes: 4095 * MB }];

    fn two_linked() -> Plan {
        let mut plan = Plan::new(HV);
        plan.add_partition(Extent { base: 64 * MB, bytes: 32 * MB }, &RAM).unwrap();
        plan.add_partition(Extent { base: 96 * MB, bytes: 32 * MB }, &RAM).unwrap();
        plan.add_link(Link { a: 0, b: 1, written_by_a: 128 * MB, written_by_b: 130 * MB }, &RAM).unwrap();
        plan
    }

    fn tables(plan: &Plan, p: usize) -> Box<EptTables> {
        let mut t = Box::new(EptTables::new());
        t.build(plan, p).unwrap();
        t
    }

    #[test]
    fn audit_accepts_what_the_builder_produces() {
        let plan = two_linked();
        let (a, b) = (tables(&plan, 0), tables(&plan, 1));
        assert_eq!(audit(&plan, &[&a, &b]), Ok(AuditReport { leaves: 36 }));
    }

    #[test]
    fn cleared_tables_hold_nothing_of_the_previous_plan() {
        let first = two_linked();
        let mut a = tables(&first, 0);
        let mut second = Plan::new(HV);
        second.add_partition(Extent { base: 512 * MB, bytes: 4 * MB }, &RAM).unwrap();
        a.clear();
        a.build(&second, 0).unwrap();
        assert_eq!(audit(&second, &[&a]), Ok(AuditReport { leaves: 2 }));
    }

    #[test]
    fn audit_catches_every_single_bit_flip_in_a_leaf() {
        let plan = two_linked();
        let b = tables(&plan, 1);
        for bit in 0..64 {
            let mut a = tables(&plan, 0);
            a.tables[2].0[32] ^= 1 << bit;
            assert!(audit(&plan, &[&a, &b]).is_err(), "bit {bit} went unnoticed");
        }
    }

    #[test]
    fn audit_catches_every_single_bit_flip_in_an_interior_entry() {
        let plan = two_linked();
        let b = tables(&plan, 1);
        for (table, bit) in (0..2).flat_map(|t| (0..64).map(move |bit| (t, bit))) {
            let mut a = tables(&plan, 0);
            a.tables[table].0[0] ^= 1 << bit;
            assert!(audit(&plan, &[&a, &b]).is_err(), "table {table} bit {bit} went unnoticed");
        }
    }

    #[test]
    fn audit_requires_tables_for_every_partition() {
        let plan = two_linked();
        let (a, b) = (tables(&plan, 0), tables(&plan, 1));
        assert_eq!(audit(&plan, &[]), Err(PlanError::MissingTables));
        assert_eq!(audit(&plan, &[&a]), Err(PlanError::MissingTables));
        assert_eq!(audit(&plan, &[&a, &b, &b]), Err(PlanError::MissingTables));
    }

    #[test]
    fn audit_catches_an_extra_and_a_missing_mapping() {
        let plan = two_linked();
        let b = tables(&plan, 1);
        let mut extra = tables(&plan, 0);
        extra.map(96 * MB, Access::LinkIn).unwrap();
        assert_eq!(audit(&plan, &[&extra, &b]), Err(PlanError::AuditMismatch(96 * MB)));
        let mut missing = tables(&plan, 0);
        missing.tables[2].0[33] = 0;
        assert!(audit(&plan, &[&missing, &b]).is_err());
    }

    #[test]
    fn overlapping_or_foreign_memory_is_refused() {
        let mut plan = two_linked();
        let at = |base, bytes| Extent { base, bytes };
        assert_eq!(plan.add_partition(at(0, 2 * MB), &[at(0, 64 * MB)]), Err(PlanError::OverlapsHypervisor));
        assert_eq!(plan.add_partition(at(94 * MB, 4 * MB), &RAM), Err(PlanError::OverlapsPartition));
        assert_eq!(plan.add_partition(at(130 * MB, 2 * MB), &RAM), Err(PlanError::OverlapsPartition));
        assert_eq!(plan.add_partition(at(8192 * MB, 2 * MB), &RAM), Err(PlanError::OutsideRam));
        assert_eq!(plan.add_partition(at(133 * MB, 2 * MB), &RAM), Err(PlanError::Misaligned));
        assert_eq!(plan.add_link(Link { a: 0, b: 7, written_by_a: 200 * MB, written_by_b: 202 * MB }, &RAM), Err(PlanError::BadLinkPeer));
    }

    /// Random plans: whatever the planner accepts must audit clean, and at frame granularity no
    /// frame is ever writable by two partitions.
    #[test]
    fn random_plans_never_share_a_writable_frame() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut accepted = 0;
        for _ in 0..3_000 {
            let mut plan = Plan::new(HV);
            for _ in 0..6 {
                let _ = plan.add_partition(Extent { base: next(128) * FRAME, bytes: next(12) * FRAME }, &RAM);
                let link = Link { a: next(6) as usize, b: next(6) as usize, written_by_a: next(128) * FRAME, written_by_b: next(128) * FRAME };
                let _ = plan.add_link(link, &RAM);
            }
            let built: Vec<_> = (0..plan.partitions()).map(|p| tables(&plan, p)).collect();
            let refs: Vec<_> = built.iter().map(|b| &**b).collect();
            audit(&plan, &refs).unwrap();
            for frame in (0..160).map(|i| i * FRAME) {
                let writers = (0..plan.partitions()).filter(|&p| plan.access(p, frame).is_some_and(Access::writable)).count();
                assert!(writers <= 1);
                assert!(writers == 0 || !HV.overlaps(&Extent { base: frame, bytes: FRAME }));
            }
            accepted += plan.links().len();
        }
        assert!(accepted > 1_000, "generator produced too few links to mean anything");
    }
}
