# SynthetOS

A static partitioning hypervisor for x86-64, and the unikernels that will run on it. The goal is a
system whose data layouts and policies are searched for automatically on bare metal instead of being
written by hand. [docs/proposal.md](docs/proposal.md) has the full plan;
[docs/design-notes.md](docs/design-notes.md) lists where the build departs from it and why.

## Status: Phase 1 prototype, running on bare metal

- Boots on an AWS `c7i.metal-24xl` (Sapphire Rapids) and in the Bochs emulator.
- Gives each partition its own physical core and 2 MiB identity-mapped memory.
- Two partitions exchange messages over shared memory with zero VM exits in the measured window.
- A third, hostile partition tries fifteen ways out. Each one is stopped, and the other two finish
  their work.

| Round trip between two cores, same server | Median | p99.9 |
|---|---|---|
| SynthetOS, partitions sleep when idle, tuned | 627 ns | 853–907 ns |
| Same ring between two Linux threads, untuned | 632–713 ns | 989–1256 ns |
| One bare cache line each way on Linux: the floor | 179–295 ns | 255–324 ns |

The proposal's target of under 100 ns is below that floor. [Design notes](docs/design-notes.md) 9 and 16 to 18 have the
conditions and the caveats.

Not there yet: IOMMU, device passthrough, multi-core partitions, cache partitioning, and everything
from Phase 2 on.

## Use

```sh
scripts/get-bochs.sh      # once, about 90 s; also needs grub-pc-bin, xorriso, mtools
make test                 # unit tests, then 22 boots in the emulator (about 2 min)
make prove                # Kani proofs (about 4 min)
cargo run --release -p synthetos-bench -- 0 1    # ring latency between CPUs 0 and 1
```

[docs/bare-metal.md](docs/bare-metal.md) covers running it on a rented machine.

## Layout

| Crate | Purpose |
|---|---|
| `plan` | Decides who owns each 2 MiB frame, builds the EPT, then audits it against the plan |
| `ring` | Shared-memory link between two partitions that do not trust each other |
| `hv` | The hypervisor |
| `guest` | Test unikernel: ping-pong, streaming, UMWAIT, and the attacks |
| `abi` | What the hypervisor and its guests agree on |
| `bench` | Ring latency on Linux, next to the hardware floor |

## License

[MIT](LICENSE)
