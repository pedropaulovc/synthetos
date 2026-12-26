#!/bin/bash
# Cloud user data for a throwaway Ubuntu host: installs the toolchain and starts metal-agent.sh, now and at
# every boot. BRANCH and HOURS are filled in by whoever launches it.
exec > /dev/console 2>&1
set -euxo pipefail
# In case anything below fails. Once running, the agent keeps its own deadline across reboots.
hours=HOURS
[[ "$hours" =~ ^[1-9][0-9]*$ ]] || { echo "HOURS must be a whole number"; poweroff; exit 1; }
shutdown -P "+$((hours * 60))"
export HOME=/root DEBIAN_FRONTEND=noninteractive
apt-get update -q
apt-get install -y -q git build-essential
curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal --target x86_64-unknown-none
git clone -q --branch BRANCH https://github.com/pedropaulovc/synthetos.git /opt/synthetos
cat > /etc/systemd/system/synthetos.service <<UNIT
[Unit]
Description=SynthetOS bare-metal runs
Wants=network-online.target
After=network-online.target

[Service]
# From the checkout, so that a new commit brings its own agent at the next boot.
ExecStart=/bin/bash /opt/synthetos/scripts/metal-agent.sh BRANCH $hours
Restart=on-failure
RestartSec=10

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now synthetos.service
