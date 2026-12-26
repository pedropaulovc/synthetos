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

## Claims to restate

**5. "Zero VM exits" holds for the hot path only.** CPUID, INVD, XSETBV and the VMX instructions always
exit on Intel. A partition here takes one CPUID exit at start-up. What is tested is zero exits between two
markers, with a control run that causes exits on purpose and must fail.

**6. Nested page walks shrink; they do not go away.** EPT is what isolates the partitions, so it cannot be
dropped. With *g* guest and *h* host levels a TLB miss costs up to (g+1)(h+1)−1 memory references: 24 with
4 KiB pages at both levels, 15 with 2 MiB, 8 with 1 GiB.

**7. Sub-100 ns ping-pong is below the hardware floor on the one server CPU measured so far.** Two
threads on a cloud Ice Lake VM (2.6 GHz TSC, two vCPUs), three runs of 2 million round trips:

| | best | median | p99 |
|---|---|---|---|
| One bare cache line each way | 122–138 ns | 208–220 ns | 260–267 ns |
| This ring | 252–273 ns | 458–468 ns | 646–685 ns |

No protocol can beat the first row on those cores. Caveats: this is a VM, so tail values include
hypervisor noise, and Sapphire Rapids will differ. Proposed Phase 1 metric: **median ring round trip within
1.25× of the cache-line floor on the same cores.** The ring is at about 2.1× because a message touches
three lines (payload, descriptor, cursor). Putting small payloads in the descriptor line is the obvious
first layout for the optimizer to discover.

**8. "Formally verified" currently means two components.** Kani proves, for all 64-bit inputs, that an
accepted plan never lets two partitions write the same frame or reach the hypervisor (up to three
partitions and two links), and that no descriptor or cursor written by a hostile peer escapes the arena.
Deleting one overlap check makes the first proof fail. The EPT builder is checked by an audit at every
boot, not proved. The VMCS setup, assembly and exit handler are only tested.

## Before Phase 3

**9. Two systems now overlap the thesis and belong in the baselines.**
[zapOS](https://arxiv.org/abs/2612.26896) (December 2026) lets an agent replace kernel policies at run time
on Linux and on Asterinas. [Wayfinder](https://arxiv.org/abs/2603.23425) (EuroSys '26) searches Unikraft and
Linux configurations. Neither changes data layouts, which is the part of the proposal still unclaimed.

**10. SPECrate may have little to win.** Wayfinder got 1.24× on Nginx but 1.02× on the compute-bound NAS
benchmarks. If the same holds here, SPECrate cannot carry the headline result.

**11. The cost function needs guards.** In zapOS's search, one policy scored 31× by switching off a memory
limit. `J(θ)` as written would promote that. Correctness checks have to be part of the evaluation.

**12. 50 ms per evaluation is too short for p99.9.** At 100,000 requests per second, 50 ms contains five
samples beyond p99.9. Use short runs to reject candidates and long runs to rank the survivors.

**13. Budget for more system calls.** The proposal cites Junction for a subset of about 60. The Junction paper
reports 126.
