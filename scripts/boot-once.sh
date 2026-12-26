#!/usr/bin/env bash
# Installs the hypervisor next to an existing Linux and boots it exactly once. When the run ends the
# hypervisor resets the machine and GRUB returns to Linux.
#
# For a legacy-BIOS Debian or Ubuntu host with a serial console (for example an AWS *.metal instance).
# Usage: sudo scripts/boot-once.sh HYPERVISOR_ELF ["key=value ..."]
set -euo pipefail
elf="$1"
cmdline="${2:-}"
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
[ ! -d /sys/firmware/efi ] || { echo "UEFI host: the multiboot2 entry has only been tested under legacy BIOS" >&2; exit 1; }
grep -qw vmx /proc/cpuinfo || { echo "this CPU or VM does not expose VT-x" >&2; exit 1; }
grep -qw waitpkg /proc/cpuinfo || echo "warning: no UMWAIT; partitions will spin instead" >&2
grub-file --is-x86-multiboot2 "$elf"

install -m 0644 "$elf" /boot/synthetos-hv
# GRUB sees paths relative to the file system that holds /boot, which may be a partition of its own.
image="$(grub-mkrelpath /boot/synthetos-hv)"
cat > /etc/grub.d/45_synthetos <<GRUB
#!/bin/sh
cat <<'ENTRY'
menuentry 'synthetos' --id synthetos {
    insmod serial
    serial --unit=0 --speed=115200
    terminal_output console serial
    echo "GRUB: looking for $image"
    search --no-floppy --file --set=root $image
    if multiboot2 $image $cmdline; then
        echo "GRUB: loaded, starting the hypervisor"
        boot
    fi
    echo "GRUB: could not start $image, restarting"
    sleep 5
    reboot
}
ENTRY
GRUB
chmod +x /etc/grub.d/45_synthetos
update-grub
grub-reboot synthetos
echo "Armed for one boot. Attach the serial console, then run: reboot"
