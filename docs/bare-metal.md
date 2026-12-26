# Running on bare metal

Works on an AWS `c7i.metal-24xl` (Xeon Platinum 8488C, Sapphire Rapids), first on 2026-12-26. Logs are in
[data/](data); what they mean is in [design-notes.md](design-notes.md), from note 16. No other machine has been tried.

## Machine

Requirements:

- Intel with VT-x. WAITPKG (Sapphire Rapids, or 12th-generation Core) is needed to exercise UMWAIT; without it
  partitions spin.
- Four physical cores: one for housekeeping and three partitions. Three are enough without the attack scenarios.
- A 16550-compatible serial port, at the address the firmware's SPCR table gives or at COM1. There is no other
  output yet.
- Legacy BIOS. Under UEFI the image starts and reads the core list in QEMU, which lacks the x2APIC needed to go
  further, so the rest is untested there.

| Option | Price, checked 2026-12-25 | Notes |
|---|---|---|
| AWS `c7i.metal-24xl`, spot | $0.46/h in eu-north-1 on 2026-12-26 | Same CPU generation as the emulated model, legacy BIOS, free serial console. Needs a 96-vCPU spot quota |
| AWS `c7i.metal-24xl`, on demand | $4.28/h | Same, without interruptions |
| Hetzner EX131 (Xeon 6731P) | €0.90/h + €279 setup, ex. VAT | Cheaper than on-demand AWS after about 90 h, never cheaper than spot; Granite Rapids; check console access first |

## Run

By hand, on any Debian or Ubuntu host with a serial console:

```sh
make image
sudo scripts/boot-once.sh target/x86_64-unknown-none/release/synthetos-hv "suite=all round_trips=1000000 stream=1000000"
sudo reboot
```

The host boots SynthetOS once, runs every scenario, prints its report on the serial console and resets into Linux.
The report itself takes seconds, but on the AWS server each round trip takes about 15 minutes, nearly all of it
firmware start-up. Put as much as possible into one boot.

| Option | Effect |
|---|---|
| `suite=all` | Every scenario in one boot |
| `suite=drift` | The same measurement over and over, six rounds per phase |
| `attack=NAME` | One scenario |
| `round_trips=N`, `stream=N`, `deadline=CYCLES` | Size of the measured run |
| `umonitor=on` | Let partitions sleep until a message arrives (design note 2) |
| `uncore=pin`, `uncore=show` | Fix, or just print, the mesh clock (note 17). Sapphire and Emerald Rapids servers only |
| `turbo=on` | Run partition cores above the nominal clock (note 18) |

`suite=drift` starts with none of the last three and switches on those named one phase at a time.

Unattended, on a cloud host: launch it with `scripts/metal-user-data.sh`. It accepts no inbound connections.
`scripts/metal-agent.sh` follows a branch, runs each new commit and prints to the console, which AWS returns through
`GetConsoleOutput`. It powers the host off at a deadline, so set shutdown behaviour to *terminate*. The deadline only
works while Linux is running: if the hypervisor hangs, terminate the instance yourself.

## What to look for

1. `RESULT ok` with `hot_exits=0` for p0 and p1.
2. `rtt_cycles`, divided by the TSC frequency, against `synthetos-bench` on the same two cores under Linux.
3. `FATAL VMLAUNCH failed, VM-instruction error 7` or `8`: a control or host-state field the emulator
   tolerated. The run then reports `RESULT failed` and resets. `entry_failure`: guest state.
4. `SUITE 17/17`. To rerun one scenario alone: `boot-once.sh ./synthetos-hv attack=send_init_ipi`.
