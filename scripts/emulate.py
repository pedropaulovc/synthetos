#!/usr/bin/env python3
"""Boots the hypervisor in Bochs once per scenario and checks how each partition ended.

Needs the Bochs tree built by scripts/get-bochs.sh; set BOCHS if it is not in the default place.
Usage: emulate.py HYPERVISOR_ELF [scenario ...]
"""
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# What must stop each attack. The value is matched against the hypervisor's KILLED line.
SCENARIOS = {
    "none": None,
    "hyperthreads": "nmi_or_exception",
    "read_hypervisor": "ept_violation",
    "write_peer": "ept_violation",
    "write_inbound_link": "ept_violation",
    "execute_link": "ept_violation",
    "send_init_ipi": "wrmsr",
    "port_reset": "port_io",
    "write_mtrr": "wrmsr",
    "enter_vmx": "vmx_instruction",
    "flush_shared_cache": "wbinvd",
    "disable_caching": "control_register",
    "leave_long_mode": "control_register",
    "forge_window": "vmcall",
    "abandon_window": "vmcall",
    "triple_fault": "triple_fault",
    "hang": "nmi_or_exception",
}
# Runs that must be reported as failed, promptly, with this line on the console. "canary" causes three exits
# inside the measured window; the others break the hypervisor itself on one core.
CONTROLS = {
    "canary": r"^PARTITION p0 state=Done code=0 .*hot_exits=3$",
    "bad_host_state": r"^FATAL VMLAUNCH failed, VM-instruction error 8$",
    "host_exception": r"^FATAL host exception 6 ",
}
CMDLINES = {
    "drift": "suite=drift umonitor=on round_trips=1000 stream=5000",
    "suite": "suite=all",
    "canary": "canary=3",
    "bad_host_state": "inject=bad_host_state",
    "host_exception": "inject=host_exception",
    "hyperthreads": "attack=hang deadline=600000000",
    "hang": "attack=hang deadline=600000000",
}
BOCHSRC = """
megs: 512
cpu: model=sapphire_rapids, count={topology}, ips=50000000, reset_on_triple_fault=0, ignore_bad_msrs=0
clock: sync=none
romimage: file={bochs}/bios/BIOS-bochs-latest
vgaromimage: file={bochs}/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin
ata0-master: type=cdrom, path={iso}, status=inserted
boot: cdrom
display_library: nogui
com1: enabled=1, mode=file, dev={serial}
log: {log}
panic: action=fatal
error: action=report
info: action=report
"""


def make_iso(elf: Path, cmdline: str, work: Path) -> Path:
    grub = work / "root/boot/grub"
    grub.mkdir(parents=True)
    (work / "root/boot/hv").write_bytes(elf.read_bytes())
    (grub / "grub.cfg").write_text(f"set timeout=0\nmenuentry s {{\n multiboot2 /boot/hv {cmdline}\n boot\n}}\n")
    iso = work / "boot.iso"
    subprocess.run(["grub-mkrescue", "-o", iso, work / "root"], check=True, capture_output=True)
    return iso


def boot(elf: Path, cmdline: str, topology: str, bochs: Path, timeout: float) -> tuple[str, str]:
    with tempfile.TemporaryDirectory(prefix="synthetos-") as directory:
        work = Path(directory)
        serial, log = work / "serial.txt", work / "bochs.log"
        config = work / "bochsrc"
        config.write_text(BOCHSRC.format(bochs=bochs, topology=topology, iso=make_iso(elf, cmdline, work), serial=serial, log=log))
        try:
            subprocess.run([bochs / "bochs", "-q", "-f", config], timeout=timeout, capture_output=True, stdin=subprocess.DEVNULL)
        except subprocess.TimeoutExpired:
            pass
        read = lambda p: p.read_text(errors="replace").replace("\r", "") if p.exists() else ""
        return read(serial), read(log)


def verdict(name: str, output: str) -> list[str]:
    # Guest text is always prefixed, so only patterns anchored to a line start can be trusted.
    find = lambda pattern: re.findall(pattern, output, re.MULTILINE)
    if name == "suite":
        # One boot that runs what the others run one at a time, judged by the hypervisor itself.
        wanted = [("none", "pass"), ("canary", "pass")] + [(n, "pass") for n in SCENARIOS if n not in ("none", "hyperthreads")]
        seen = find(r"^SCENARIO (\w+) (\w+)$")
        problems = [] if find(r"^RESULT ok$") else ["the suite did not report success"]
        return problems + ([] if seen == wanted else [f"wanted {wanted}, saw {seen}"])
    if name == "drift":
        return [] if find(r"^RESULT ok$") and len(find(r"^DRIFT round=(\d+) uncore=")) == 12 else ["the drift suite did not finish"]
    if name in CONTROLS:
        reported = find(r"^RESULT failed$") and find(CONTROLS[name])
        return [] if reported else ["a deliberate failure was not reported"]
    problems = [] if find(r"^RESULT ok$") else ["hypervisor did not report success"]
    hot = find(r"^PARTITION p([01]) .*hot_windows=(\d+) hot_exits=(\d+)$")
    if hot != [("0", "1", "0"), ("1", "1", "0")]:
        problems.append(f"working partitions were interposed on: {hot}")
    # The emulator only ends a nap for a store, so here every one must be the peer's.
    if not find(r"^\[p1\] idle=umwait naps=200 by_store=200 spurious=0 expired=0 "):
        problems.append("naps did not all end with a message")
    expected_reason = SCENARIOS[name]
    threads_per_core = 2 if name == "hyperthreads" else 1
    cores = [int(apic) // threads_per_core for apic in find(r"^PLACE p\d apic=(\d+) ")]
    if len(cores) != (3 if expected_reason else 2) or len({0, *cores}) != len(cores) + 1:
        problems.append(f"partitions are not on distinct physical cores: {cores}")
    killed = find(r"^KILLED p(\d) reason=(\w+) ")
    wanted = [("2", expected_reason)] if expected_reason else []
    if killed != wanted:
        problems.append(f"expected kills {wanted}, saw {killed}")
    return problems


def main() -> int:
    elf = Path(sys.argv[1])
    bochs = Path(os.environ.get("BOCHS", Path.home() / ".cache/synthetos/bochs/bochs"))
    names = sys.argv[2:] or [*SCENARIOS, *CONTROLS, "suite", "drift"]
    results = Path("results")
    results.mkdir(exist_ok=True)
    failures = 0
    for name in names:
        cmdline = CMDLINES.get(name, f"attack={name}")
        # sockets:cores:threads. With two threads per core, partitions must still land on distinct cores.
        topology = "1:4:2" if name == "hyperthreads" else "4:1:1"
        started = time.monotonic()
        output, log = boot(elf, cmdline, topology, bochs, timeout=180 if name in ("suite", "drift") else 60)
        (results / f"{name}.log").write_text(output)
        problems = verdict(name, output)
        failures += bool(problems)
        print(f"{'FAIL' if problems else 'pass'}  {name:<20} {time.monotonic() - started:5.1f}s  {'; '.join(problems)}", flush=True)
        if problems:
            print("\n".join(output.splitlines()[-25:]))
            print("\n".join(l for l in log.splitlines() if "PANIC" in l or "ERROR" in l)[-1500:])
    print(f"{len(names) - failures}/{len(names)} scenarios passed")
    return failures != 0


if __name__ == "__main__":
    sys.exit(main())
