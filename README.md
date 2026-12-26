# SynthetOS

A static partitioning hypervisor for x86-64, and the unikernels that will run on it. The goal is a
system whose data layouts and policies are searched for automatically on bare metal instead of being
written by hand. [docs/proposal.md](docs/proposal.md) has the full plan;
[docs/design-notes.md](docs/design-notes.md) lists where the build departs from it and why.

## Status: milestone 0 (emulated)

- Boots under Bochs' Sapphire Rapids model. **Not yet run on real hardware.**
- Gives each partition its own physical core and 2 MiB identity-mapped memory.
- Two partitions exchange messages over shared memory with zero VM exits in the measured window.
- A third, hostile partition tries fifteen ways out. Each one is stopped, and the other two finish
  their work undisturbed.

Not there yet: IOMMU, device passthrough, multi-core partitions, cache partitioning, and everything
from Phase 2 on.

## Use

```sh
scripts/get-bochs.sh      # once, about 90 s; also needs grub-pc-bin, xorriso, mtools
make test                 # unit tests, then 20 boots in the emulator (about 1 min)
make prove                # Kani proofs (about 4 min)
cargo run --release -p synthetos-bench -- 0 1    # ring latency between CPUs 0 and 1
```

[docs/bare-metal.md](docs/bare-metal.md) covers the first run on a rented machine.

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
