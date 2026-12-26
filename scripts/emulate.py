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

# What must stop each attack. "canary" is a control: it causes three exits inside the measured window, so
# the run must be reported as failed. The value is matched against the hypervisor's KILLED line.
SCENARIOS = {
    "none": None,
    "canary": None,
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
    "triple_fault": "triple_fault",
    "hang": "nmi_or_exception",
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
    expected_reason = SCENARIOS[name]
    if name == "canary":
        caught = "RESULT failed" in output and "p0 state=Done code=0" in output and re.search(r"PARTITION p0 .*hot_exits=3\b", output)
        return [] if caught else ["the exit counter missed deliberate exits"]
    problems = [] if "RESULT ok" in output else ["hypervisor did not report success"]
    hot = re.findall(r"PARTITION p([01]) .*hot_windows=(\d+) hot_exits=(\d+)", output)
    if [(w, e) for _, w, e in hot] != [("1", "0")] * 2:
        problems.append(f"working partitions were interposed on: {hot}")
    cores = re.findall(r"PLACE p\d apic=\d+ physical_core=(\d+)", output)
    if len(set(cores)) != len(cores) or "0" in cores:
        problems.append(f"partitions share a physical core: {cores}")
    killed = re.findall(r"KILLED p(\d) reason=(\w+)", output)
    wanted = [("2", expected_reason)] if expected_reason else []
    if killed != wanted:
        problems.append(f"expected kills {wanted}, saw {killed}")
    return problems


def main() -> int:
    elf = Path(sys.argv[1])
    bochs = Path(os.environ.get("BOCHS", Path.home() / ".cache/synthetos/bochs/bochs"))
    names = sys.argv[2:] or list(SCENARIOS)
    results = Path("results")
    results.mkdir(exist_ok=True)
    failures = 0
    for name in names:
        # Hanging is only detectable by deadline, so give that scenario a short one.
        cmdline = {"hang": "attack=hang deadline=600000000", "canary": "canary=3", "hyperthreads": "attack=hang deadline=600000000"}.get(name, f"attack={name}")
        # sockets:cores:threads. With two threads per core, partitions must still land on distinct cores.
        topology = "1:4:2" if name == "hyperthreads" else "4:1:1"
        started = time.monotonic()
        output, log = boot(elf, cmdline, topology, bochs, timeout=300)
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
