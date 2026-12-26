# Technical Report: Toward a Hill-Climbable, Bare-Metal Unikernel Architecture

## 1. Executive Summary & Problem Statement

General-purpose Unix kernels (e.g., Linux, FreeBSD) are built around human-designed abstractions—virtual file systems, red-black tree schedulers, slab allocators, and layered locking hierarchies—that conflate **OS semantics** (isolation, memory safety, persistence) with **implementation mechanisms**. Because these mechanisms are entangled in pointer-heavy object graphs, automated optimizers cannot meaningfully reshape them without violating safety invariants or encountering a discontinuous fitness landscape.

Meanwhile, recent systems research has split into two silos:
1. **Unikernels and Kernel-Bypass Systems** (e.g., Unikernel Linux, Junction, HermitCore) eliminate privilege-transition overhead by linking OS libraries into the application's address space, but still rely on static, human-authored internal subsystems.
2. **AI- and Evolution-Driven OS Optimizers** (e.g., `sched_ext`, `cache_ext`, AutoOS, Polymorph) use verified eBPF bytecode and evolutionary search to synthesize custom OS policies, but remain constrained by legacy Linux data structures and kernel-entry overheads.

This report outlines a clean-slate synthesis: a **hill-climbable unikernel architecture** running on a **static partitioning hypervisor**, where every application compiles against a flat, hardware-aligned Library OS whose data layouts, concurrency primitives, and policies are automatically evolved against bare-metal hardware counters.

---

## 2. System Architecture

```mermaid
flowchart TB
    subgraph UA["Unikernel A"]
        A1["Application"]
        A2["Flat SoA / ECS State"]
        A3["Evolved Policy IR"]
    end

    subgraph UB["Unikernel B"]
        B1["Application"]
        B2["Flat SoA / ECS State"]
        B3["Evolved Policy IR"]
    end

    UA <-->|"Zero-Copy Shared Memory (SPSC Ring + Data Arena)"| UB
    UA -.->|"UMWAIT / Hardware Wakeup"| UB

    subgraph HYP["Static Partitioning Hypervisor (Boot-Time Only)"]
        H1["Boot-time allocation & isolation • Zero runtime interposition • No VM exits"]
    end

    UA --> HYP
    UB --> HYP

    subgraph HW["Bare-Metal Hardware"]
        C["Dedicated Physical Cores (1:1 Pinning)"]
        M["2MB / 1GB Identity-Mapped Hugepages"]
        IO["Direct I/O Passthrough (IOMMU / SR-IOV)"]
    end

    HYP -->|"Direct Hardware Mapping"| HW
```

### 2.1 Flat Relational State (ECS over Object Graphs)
All kernel state—threads, address spaces, I/O queues, and buffer descriptors—is collapsed into **dense, 64-byte cache-line-aligned Structure-of-Arrays (SoA) tables** (an Entity-Component-System for hardware resources).
* **Integer Capabilities:** Entities are referenced by integer indices rather than raw pointers, eliminating pointer-chasing and enabling hardware prefetchers to saturate DRAM bandwidth.
* **Unified Buffer Pool:** Storage blocks, network packets, and anonymous memory share a single flat buffer pool, removing the VFS and redundant page-cache copies.
* **Optimizable Surface:** Because state lives in flat arrays, an automated search algorithm can directly mutate column groupings, cache-line padding, radix fan-outs, and NUMA sharding without breaking structural invariants.

### 2.2 Static Partitioning Hypervisor (Zero Runtime Interposition)
To avoid the two primary traps of conventional virtualization—**2D nested page-table walks (EPT/NPT)** and **VM exits**—the underlying layer is not a virtualizer, but a minimal, formally verified **static partitioning hypervisor** (modeled after Exokernel and Jailhouse):
* **Dedicated Physical Cores:** Physical cores are assigned 1:1 to unikernels with no hypervisor preemption.
* **Identity-Mapped Hugepages:** Memory is statically carved into contiguous 2MB or 1GB regions, collapsing TLB walk overhead to near zero.
* **Direct I/O Passthrough:** NVMe submission queues and SR-IOV NIC rings are mapped directly into each unikernel's address space via the IOMMU. At runtime, the hypervisor disappears completely.

### 2.3 Zero-Copy, Exit-Free Inter-Unikernel IPC
Isolated unikernels communicate at bare-metal latency (sub-100ns) without trapping into the hypervisor:
* **Unidirectional Shared Memory:** At boot, the hypervisor maps a contiguous 2MB hugepage into both peers—Read/Write for the producer, Read-Only for the consumer.
* **Lockless SPSC Ring + Data Arena:** Payloads are written directly into pre-allocated arena slots; only 8-byte integer offsets are published to a cache-line-padded Single-Producer, Single-Consumer (SPSC) ring using `acquire`/`release` memory barriers.
* **Hardware Wakeups:** Receivers use cache-line monitoring instructions (`UMWAIT`/`TPAUSE` on x86, `WFE` on ARM) or hardware-routed user interrupts (`UINTR`) to wake up the instant a producer writes to the `head` cache line—incurring zero VM exits and zero IPIs.
* **TOCTOU Defense:** Control metadata is copied into private, unshared memory before validation, and all descriptors use bounds-checked integer offsets rather than pointers.

### 2.4 Hardware-Aligned Cost Model & Closed-Loop Optimization

```mermaid
flowchart LR
    S1["1. Mutate Genome & Policy IR<br/>(MAP-Elites / CMA-ES)"] --> S2["2. Static Verification Gate<br/>(Memory Safety & Loop Bounds)"]
    S2 --> S3["3. Synthesize & Boot Unikernel<br/>(Bare-Metal Static Partition)"]
    S3 --> S4["4. Bare-Metal Trace Replay & PMCs<br/>(Cycles, L3, TLB, MESI)"]
    S4 --> S5["5. Hardware Cost Model J(theta)"]
    S5 -->|"Next Generation (theta -> theta')"| S1
    S5 -->|"Promote Non-Dominated Solutions"| ARCH["Pareto Archive of Specialized Unikernels<br/>• Low-Latency RPC<br/>• High-Throughput Storage<br/>• Memory-Intensive SPECint<br/>• Compute-Bound"]
```

The optimizer evaluates candidate unikernel configurations $\theta$ directly against silicon physics using hardware Performance Monitoring Counters (PMCs) during deterministic workload replay:

$$J(\theta) = w_1 \cdot \text{Cycles}_{\text{total}} + w_2 \cdot \text{L3\_Misses} + w_3 \cdot \text{TLB\_Walks} + w_4 \cdot \text{MESI\_Bounces} + w_5 \cdot \text{Latency}_{p99.9}$$

To ensure correctness by construction, all mutable policies (scheduling, eviction, polling thresholds, concurrency strategies) are expressed in a **restricted, bounded Policy IR** (similar to verified eBPF) checked by an SMT-backed static verifier for memory safety and guaranteed termination before compilation.

### 2.5 Workload Specialization Example: SPECrate 2017 Integer
On a 64-core dual-socket server running a mixed SPECint workload (`505.mcf_r`, `502.gcc_r`, `557.xz_r`), the hill-climbing loop naturally converges on a specialized configuration $\theta^*$ that a general-purpose kernel avoids:
* **Immediate 2MB/1GB hugepage allocation** on first fault to eliminate `505.mcf_r` dTLB page-walk stalls.
* **Tickless, zero-migration 1:1 core pinning** to eliminate APIC timer noise and cross-NUMA migrations.
* **L3 cache coloring / hardware QoS partitioning** to prevent `557.xz_r` from evicting `505.mcf_r`'s working set.
* **Pre-zeroed per-core page rings** fed by a dedicated housekeeping core to absorb `502.gcc_r`'s rapid `mmap`/`brk` churn.

---

# Research Proposal: Project *SynthetOS*

## 1. Research Objective & Core Hypothesis
**Hypothesis:** *By replacing human-designed OS subsystems with a flat, verified SoA state machine and coupling it to a closed-loop evolutionary optimizer driven by hardware PMCs, a clean-slate unikernel can systematically outperform both general-purpose Linux and eBPF-extended Linux (`sched_ext`/`cache_ext`) on tail latency, throughput, and microarchitectural efficiency across diverse workloads.*

## 2. Key Research Questions
1. **Search-Space Representation:** What is the minimal Policy IR and SoA table schema that is expressive enough to discover novel scheduling, memory, and synchronization strategies while remaining 100% statically verifiable?
2. **Generalization vs. Overfitting:** As observed in recent evolutionary OS work like Polymorph, policies evolved on offline traces can overfit. Can MAP-Elites evolve *online-adaptive* policies that dynamically adjust to phase changes in real time?
3. **Multi-Tenant Density:** Static partitioning trades elasticity for bare-metal predictability. How can hardware-assisted core reallocation (inspired by Junction's NIC-assisted scheduling) be integrated into the partitioning hypervisor without reintroducing VM-exit overhead?

## 3. Methodology & 18-Month Execution Roadmap

| Phase | Timeline | Core Deliverables | Validation Metric |
|---|---|---|---|
| **Phase 1: Verified Partitioning Substrate** | Months 1–5 | Build a minimal Rust-based static partitioning hypervisor (x86-64) supporting 1:1 core pinning, 2MB/1GB identity-mapped hugepages, SR-IOV passthrough, and boot-time SPSC shared memory with `UMWAIT`. | Zero VM exits on hot path; sub-100ns inter-unikernel ping-pong latency. |
| **Phase 2: Flat ECS Library OS & Policy IR** | Months 6–10 | Implement the flat SoA kernel state tables, unified async ring interface, POSIX `libc` shim, and the bounded Policy IR with an SMT/static verification gate. | 100% memory safety and termination proof for all generated IR candidates; boots unmodified SPECint and Redis/LevelDB binaries. |
| **Phase 3: Closed-Loop Evolutionary Engine** | Months 11–14 | Build the automated compile-boot-replay harness using CMA-ES (continuous thresholds) and MAP-Elites / LLM-guided mutation (discrete Policy IR & lock choices) driven by bare-metal PMCs. | Convergence within < 500 evaluations per workload; automated population of a Pareto archive. |
| **Phase 4: Evaluation & Paper** | Months 15–18 | Comprehensive benchmarking against Linux 6.x (EEVDF + MGLRU), Linux + `sched_ext`/`cache_ext`, Unikernel Linux (UKL), and Junction. | Roofline proximity (% of theoretical DRAM bandwidth / IPC) and $p_{99.9}$ tail-latency reduction. |

## 4. Evaluation Benchmarks & Baselines
To prove the architecture generalizes beyond compute-bound workloads, evaluation will span three distinct hardware stress profiles:
* **Compute & TLB-Bound:** SPECrate 2017 Integer (`505.mcf_r`, `502.gcc_r`, `557.xz_r`).
* **I/O & Tail-Latency-Bound:** Microservice RPC chains and in-memory key-value stores (Redis / Memcached) communicating over the zero-copy SPSC IPC bridge.
* **Storage & Cache-Bound:** LevelDB / RocksDB on NVMe with real-world cluster traces (e.g., Twitter cache traces used in `cache_ext`).

## 5. Primary Risks & Mitigations
* **Compilation & Boot Latency in the Inner Loop:** If synthesizing and booting a candidate unikernel takes 10 seconds, evolutionary search stalls. *Mitigation:* Use a pre-compiled static unikernel base with hot-swappable JIT-compiled Policy IR and dynamic SoA table layouts, targeting < 50ms per evaluation turnaround.
* **PMC Measurement Noise:** Hardware counters can fluctuate across runs due to thermal throttling or background SMI interrupts. *Mitigation:* Pin CPU frequencies, disable turbo boost and hyperthreading during evolution, and use median-of-three deterministic trace replays.
* **Legacy Compatibility:** Full POSIX support is a massive engineering sink. *Mitigation:* Scope the initial `libc` shim to the ~60 core syscalls required by SPECint, Redis, and LevelDB (following the pragmatic subset approach validated by Junction).
