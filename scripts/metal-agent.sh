#!/usr/bin/env bash
# Drives bare-metal runs on a rented Debian or Ubuntu host that accepts no inbound connections.
#
# It follows one branch. For every new commit it builds, measures the ring under Linux, then boots the
# hypervisor once per line of scripts/metal-runs.txt. Everything goes to the serial console, which the
# cloud provider can show. At the deadline it powers the machine off, whatever is going on.
#
# Runs as root at every boot, from a systemd unit. Usage: metal-agent.sh BRANCH HOURS
set -uo pipefail
branch="$1"
hours="$2"
source_dir=/opt/synthetos
state=/var/lib/synthetos
running_agent="$(sha256sum < "$0")"
export HOME=/root PATH="/root/.cargo/bin:$PATH"
mkdir -p "$state"

say() { echo "AGENT $(date -u +%H:%M:%S) $*" > /dev/console; }
# Prefixed, so results stand out from kernel messages.
show() { sed 's/^/AGENT | /' > /dev/console; }

# The provider keeps only the last 64 KB of console output, and a server's normal boot log is longer than that.
# Without this, coming back to Linux erases the hypervisor's report. Takes effect when boot-once.sh runs update-grub.
cat > /etc/default/grub.d/99-synthetos.cfg <<'GRUB'
GRUB_CMDLINE_LINUX_DEFAULT="$GRUB_CMDLINE_LINUX_DEFAULT quiet loglevel=3 systemd.show_status=false"
GRUB

if [ ! -s "$state/deadline" ]; then
  # Whole hours only. Anything else ends the run now rather than leaving a machine with no deadline.
  [[ "$hours" =~ ^[1-9][0-9]*$ ]] || { say "bad number of hours: $hours"; poweroff; exit 1; }
  echo $(($(date +%s) + hours * 3600)) > "$state/deadline"
fi
(
  while [ "$(date +%s)" -lt "$(cat "$state/deadline")" ]; do sleep 20; done
  say "deadline reached, powering off"
  poweroff 2>&1 | show &
  sleep 120
  say "still here two minutes later, forcing it"
  poweroff -f
) &
watchdog=$!

if [ -f "$state/running" ]; then
  read -r started run < "$state/running"
  say "back in Linux $(($(date +%s) - started)) s after leaving for run $run"
  touch "$state/done.$run"
  rm "$state/running"
fi

build() {
  { make -C "$source_dir" image && cargo build --release --manifest-path "$source_dir/Cargo.toml" -p synthetos-bench; } > "$state/build.log" 2>&1
}

# The hypervisor uses the first physical cores after the boot core, which Linux numbers the same way.
measure() {
  lscpu | grep -E 'Model name|Stepping|Socket|NUMA node\(s\)' | show
  # The control for the same probe inside a partition.
  "$source_dir/target/release/synthetos-bench" 2 2>&1 | show
  local far
  for far in 2 12 24 40; do
    [ "$far" -lt "$(nproc)" ] || continue
    "$source_dir/target/release/synthetos-bench" 1 "$far" 1000000 2>&1 | show
  done
}

leave_for() {
  local run="$1" cmdline="$2"
  "$source_dir/scripts/boot-once.sh" "$source_dir/target/x86_64-unknown-none/release/synthetos-hv" "$cmdline" > "$state/boot-once.log" 2>&1 || {
    say "could not arm run $run"
    show < "$state/boot-once.log"
    touch "$state/done.$run"
    return
  }
  say "leaving for run $run: $cmdline"
  echo "$(date +%s) $run" > "$state/running"
  sync
  systemctl reboot 2>&1 | show &
  sleep 120
  say "still here two minutes after asking for a restart, forcing it"
  reboot -f
  sleep infinity
}

say "up, following $branch until $(date -u -d "@$(cat "$state/deadline")" +%H:%M:%S)"
while true; do
  if ! { git -C "$source_dir" fetch -q origin "$branch" && git -C "$source_dir" checkout -q -f FETCH_HEAD; } 2> "$state/git.log"; then
    say "could not fetch $branch"
    show < "$state/git.log"
    sleep 30
    continue
  fi
  # A commit may fix this very script. Bash keeps running the old copy until told otherwise.
  commit="$(git -C "$source_dir" rev-parse --short HEAD)"
  next_agent="$source_dir/scripts/metal-agent.sh"
  if [ "$(sha256sum < "$next_agent")" != "$running_agent" ] && [ ! -f "$state/failed.$commit" ]; then
    # A script that does not parse would take the deadline down with it.
    if ! bash -n "$next_agent" 2> "$state/agent.log"; then
      say "the agent of $commit does not parse"
      show < "$state/agent.log"
      touch "$state/failed.$commit"
      continue
    fi
    say "switching to the agent of the new commit"
    kill "$watchdog"
    exec bash "$next_agent" "$branch" "$hours"
  fi
  # A broken commit is built and reported once, so that it cannot flood the console buffer.
  if [ -f "$state/failed.$commit" ]; then
    sleep 15
    continue
  fi
  if [ ! -f "$state/built.$commit" ]; then
    say "building $commit"
    if ! build; then
      say "build of $commit failed"
      tail -20 "$state/build.log" | show
      touch "$state/failed.$commit"
      continue
    fi
    say "measuring $commit under Linux"
    measure
    touch "$state/built.$commit"
  fi
  number=0
  while read -r cmdline || [ -n "$cmdline" ]; do
    [ -n "$cmdline" ] || continue
    number=$((number + 1))
    [ -f "$state/done.$commit.$number" ] || leave_for "$commit.$number" "$cmdline"
  done < "$source_dir/scripts/metal-runs.txt"
  [ -f "$state/idle.$commit" ] || { say "all runs of $commit finished, waiting for a new commit"; touch "$state/idle.$commit"; }
  sleep 15
done
