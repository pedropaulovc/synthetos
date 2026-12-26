# Design notes: departures from the proposal

Numbered so that code reviews and later notes can refer to them. Dated 2026-12-26.

## Changed because the design would not have worked

**1. The ring needs a page in each direction.** The proposal maps one page read-write for the producer
and read-only for the consumer (§2.3). A read-only consumer cannot publish its tail, so the producer
never learns that a slot is free and must either stop after one lap or overwrite unread data. Each
partition now owns one outbound page that also carries its consumer cursor for the other direction.
The emulator test makes the ring fill, so this path is exercised.

**2. UMWAIT has to be switched on by the hypervisor.** Inside VMX non-root mode, UMONITOR, UMWAIT and
TPAUSE raise #UD unless secondary control bit 26 is set. Checked: with the bit off, both partitions triple-fault
at their first sleep. `IA32_UMWAIT_CONTROL` is also cleared in case firmware left a cap on sleep length.

**3. Inter-processor interrupts must be intercepted.** With the x2APIC exposed directly, any partition
could write the ICR and send INIT to another partition's core. The ICR stays trapped. The consequence
for Phase 2: a multi-core partition cannot send IPIs between its own cores without an exit, and should
use UMWAIT wakeups instead.

**4. Partitions must not share a physical core.** "1:1 pinning" over APIC IDs can land two partitions on
sibling hyperthreads. Placement now uses one thread per physical core.

**5. Guests stay in 64-bit mode, and their memory stays write-back.** With unrestricted guest enabled, a
partition could turn paging off and carry on in 32-bit mode, still confined but in a state nobody planned for.
Unrestricted guest is now off and those control bits are locked. EPT entries also ignore the guest's PAT, so its
page tables cannot make shared memory uncacheable.

**6. The console is wherever the firmware says.** AWS metal servers have no UART at the classic COM1 port. Theirs is
a PCI device in memory, named by the ACPI SPCR table. The first two hardware runs printed their whole report to a
port that does not exist. The hypervisor now reads SPCR and uses COM1 only as a fallback.

## Claims to restate

**7. "Zero VM exits" holds for the hot path only.** CPUID, INVD, XSETBV and the VMX instructions always
exit on Intel. A partition here takes one CPUID exit at start-up. What is tested is zero exits between two
markers, with a control run that causes exits on purpose and must fail.

**8. Nested page walks shrink; they do not go away.** EPT is what isolates the partitions, so it cannot be
dropped. With *g* guest and *h* host levels a TLB miss costs up to (g+1)(h+1)−1 memory references: 24 with
4 KiB pages at both levels, 15 with 2 MiB, 8 with 1 GiB.

**9. Sub-100 ns ping-pong is below the hardware floor on both server CPUs measured so far.** Two threads on
a two-vCPU cloud VM, 2 million round trips per run. The VM moved to a newer host between the two sessions:

| Median round trip | Ice Lake (3 runs) | Emerald Rapids (5 runs) |
|---|---|---|
| One bare cache line each way | 208–220 ns | 352–497 ns |
| This ring | 458–468 ns | 1030–1161 ns |

No protocol can beat the first row on those cores. The best single exchange seen was 122 ns. These are VMs, so
the numbers include hypervisor noise and an unknown core placement; the same code differing by 2× between hosts
is itself a reason to measure on bare metal. Proposed Phase 1 metric: **median ring round trip within 1.25× of
the cache-line floor on the same cores.** The ring is at 2.1× to 3.0× because a message touches three lines
(payload, descriptor, cursor). Putting small payloads in the descriptor line is the obvious first layout for the
optimizer to discover.

**10. "Formally verified" currently means two components.** Kani proves, for all 64-bit inputs, that an
accepted plan never lets two partitions write the same frame or reach the hypervisor (up to three
partitions and two links), and that no descriptor or cursor written by a hostile peer escapes the arena.
Deleting one overlap check makes the first proof fail. The EPT builder is checked by an audit at every
boot, not proved. The VMCS setup, assembly and exit handler are only tested.

## Before Phase 3

**11. Two systems now overlap the thesis and belong in the baselines.**
[zapOS](https://arxiv.org/abs/2612.26896) (December 2026) lets an agent replace kernel policies at run time
on Linux and on Asterinas. [Wayfinder](https://arxiv.org/abs/2603.23425) (EuroSys '26) searches Unikraft and
Linux configurations. Neither changes data layouts, which is the part of the proposal still unclaimed.

**12. SPECrate may have little to win.** Wayfinder got 1.24× on Nginx but 1.02× on the compute-bound NAS
benchmarks. If the same holds here, SPECrate cannot carry the headline result.

**13. The cost function needs guards.** In zapOS's search, one policy scored 31× by switching off a memory
limit. `J(θ)` as written would promote that. Correctness checks have to be part of the evaluation.

**14. 50 ms per evaluation is too short for p99.9.** At 100,000 requests per second, 50 ms contains five
samples beyond p99.9. Use short runs to reject candidates and long runs to rank the survivors.

**15. Budget for more system calls.** The proposal cites Junction for a subset of about 60. The Junction paper
reports 126.
