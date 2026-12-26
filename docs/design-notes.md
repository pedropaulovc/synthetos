# Design notes: departures from the proposal

Numbered so that code reviews and later notes can refer to them. Dated 2026-12-26.

## Changed because the design would not have worked

**1. The ring needs a page in each direction.** The proposal maps one page read-write for the producer
and read-only for the consumer (§2.3). A read-only consumer cannot publish its tail, so the producer
never learns that a slot is free and must either stop after one lap or overwrite unread data. Each
partition now owns one outbound page that also carries its consumer cursor for the other direction.
The emulator test makes the ring fill, so this path is exercised.

**2. UMWAIT has to be switched on twice.** Inside VMX non-root mode, UMONITOR, UMWAIT and TPAUSE raise #UD unless
secondary control bit 26 is set. Checked: with the bit off, both partitions triple-fault at their first sleep.
`IA32_UMWAIT_CONTROL` is also cleared in case firmware left a cap on sleep length.

That is not enough on current servers. On Sapphire Rapids, Emerald Rapids, Granite Rapids and Sierra Forest, UMONITOR
is ignored by default, because a program that arms many addresses can overflow the tracking hardware and slow every
core ([Intel 826393](https://www.intel.com/content/www/us/en/developer/articles/technical/software-security-guidance/technical-documentation/monitor-umonitor-performance-guidance.html)).
UMWAIT then returns at once and nothing reports an error. The switch is bit 6 of `IA32_MCU_OPT_CTRL`. Mean length of a
50,000-cycle wait on the AWS server, on one CPU under Linux: 142 cycles as found, 49,661 with the bit cleared, 138 with
it set again.

`umonitor=on` clears it for partition cores. It is off by default because it is a hole in the isolation: a hostile
partition could overflow the same hardware on purpose. **Untested: how much that slows its neighbours.** Phase 2 needs
either that measurement or a wakeup that does not depend on UMONITOR.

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

**9. Sub-100 ns ping-pong is below the hardware floor on every server CPU measured so far.** Two pinned Linux threads.
The first two columns are a two-vCPU cloud VM that moved between hosts, 2 million round trips per run. The third is the
bare-metal server, CPUs 1 and 2, 1 million per run:

| Median round trip | Ice Lake VM (3 runs) | Emerald Rapids VM (5 runs) | Sapphire Rapids, bare metal (8 runs) |
|---|---|---|---|
| One bare cache line each way | 208–220 ns | 352–497 ns | 179–295 ns |
| This ring | 458–468 ns | 1030–1161 ns | 632–713 ns |

No protocol can beat the first row on those cores. Proposed Phase 1 metric: **median ring round trip within 1.25× of
the cache-line floor on the same cores.** The ring is at 2.1× to 3.7× because a message touches three lines
(payload, descriptor, cursor). Putting small payloads in the descriptor line is the obvious first layout for the
optimizer to discover.

**10. "Formally verified" currently means two components.** Kani proves, for all 64-bit inputs, that an
accepted plan never lets two partitions write the same frame or reach the hypervisor (up to three
partitions and two links), and that no descriptor or cursor written by a hostile peer escapes the arena.
Deleting one overlap check makes the first proof fail. The EPT builder is checked by an audit at every
boot, not proved. The VMCS setup, assembly and exit handler are only tested.

## Measured on bare metal

One AWS `c7i.metal-24xl`, 2026-12-26. The TSC runs at 2.4 GHz, so 1,000 cycles are 417 ns. The histogram's buckets are
64 cycles wide at these latencies, so medians are exact to about 27 ns.

**16. The isolation holds on real hardware, and the ring now has a tighter tail than under Linux.** All 17 scenarios
pass, twice, with zero exits in the hot window and the canary caught. Round trips between two partitions, from one boot
that switched settings on one at a time ([log](data/2026-12-26-c7i.metal-24xl-drift-phases.log)):

| Rounds of 10,000 trips | p50 | p99 | p99.9 |
|---|---|---|---|
| As found (5, after a warm-up round) | 707 ns | 933 ns | 1013–1040 ns |
| + real sleep (6) | 680 rising to 813 ns | 853–1040 ns | 1013–1147 ns |
| + mesh clock pinned (6) | 653 ns | 853 ns | 1013–1040 ns |
| + turbo (6) | **627 ns** | 787–800 ns | 853–907 ns |
| Same ring, Linux threads on CPUs 1 and 2 (8 runs of 1,000,000) | 632–713 ns | 858–1054 ns | 989–1256 ns |

The median only matches Linux's best run, which is what the same protocol on the same silicon should do. The tail is
where the difference is. Over a million trips, the worst one took 7.9–8.1 µs in the first run after each boot and at
most 1.8 µs in the 15 later runs. None of them had real sleep or turbo; eight had the mesh clock pinned, which changed
nothing there because it was already at its maximum. Under Linux it took 39–285 µs.

Read the comparison with care. Linux was a stock Ubuntu with no core isolation, which flatters us, and with a frequency
driver running its cores fast, which flatters it. Neither side is a tuned baseline. That belongs in Phase 3.

**17. Sleeping partitions slow down the ones still working.** The first run of the suite got slower with every scenario,
from a median of 1,696 cycles to 2,624. The CPU lowers the clock of the mesh that connects the cores while little
traffic crosses it, and every cache line sent between cores pays. With partitions really asleep between messages it fell
from 2.5 to 1.8 GHz over six rounds while the median rose from 1,632 to 1,952 cycles. Pinning the clock in the next
round, with nothing else changed, brought the median to 1,568, where it stayed. That first run did not record the mesh
clock, so for it this is an inference; a slide to 1.6 GHz would fit its numbers.

So `uncore=pin` belongs with `umonitor=on` for anything latency-bound. It also shows that partitions still share
something that nobody assigned: one tenant's idleness changes another's latency. Power cost not measured.

A sleeping partition is not slow to wake. With the mesh pinned, a round trip that starts by waking the peer from C0.2 has
a median of 1,568–1,600 cycles, the same as one between two spinning partitions.

**18. Partition cores ran at the nominal clock until told otherwise.** Once Linux's frequency driver is gone, nobody asks
for turbo: the cores ran at 99–100% of the TSC rate. `turbo=on` took them to 133% (3.2 GHz) and cut p99.9 by about 15%.
The CPU's limit is 3.8 GHz; why it stopped at 3.2 GHz was not investigated. Turbo depends on the power and heat of the
whole chip, so it is another thing partitions share. It stays off by default.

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
