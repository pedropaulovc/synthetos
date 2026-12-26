#!/usr/bin/env bash
# Builds the emulator with VT-x, multicore and UMWAIT support. Takes about 90 s on two cores.
set -euo pipefail
dest="${1:-$HOME/.cache/synthetos/bochs}"
[ -d "$dest" ] || git clone --depth 1 https://github.com/bochs-emu/Bochs.git "$dest"
cd "$dest/bochs"
./configure --enable-smp --enable-cpu-level=6 --enable-x86-64 --enable-vmx=2 --enable-avx --enable-evex \
  --enable-monitor-mwait --enable-long-phy-address --enable-all-optimizations --disable-docbook --disable-plugins --with-nogui \
  > configure.log
make -j"$(nproc)" > make.log 2>&1
echo "export BOCHS=$dest/bochs"
