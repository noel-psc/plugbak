#!/usr/bin/env bash
# Build as an ordinary user. This script only installs the resulting binary and units.
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
if (( EUID != 0 || $# != 2 )); then
    echo 'Usage as root: bash install.sh target/release/plugbak plugbak.local.toml' >&2
    exit 2
fi
bin=$1
config=$2
units=/etc/systemd/system
here=$(dirname -- "$0")
for path in /usr/local/bin/plugbak /etc/plugbak.toml "$units/plugbak@.service" "$units/plugbak@.timer"; do
    if [[ -e $path || -L $path ]]; then
        echo "Refusing to overwrite $path" >&2
        exit 1
    fi
done
[[ -x $bin && -f $bin && -r $config && -f $config ]]
"$bin" --config "$config" check-config >/dev/null
for cmd in findmnt mount umount rsync smartctl btrfs lsblk setpriv; do
    command -v "$cmd" >/dev/null
done
install -m 0755 "$bin" /usr/local/bin/plugbak
install -m 0644 "$config" /etc/plugbak.toml
if [[ ! -d /etc/plugbak ]]; then mkdir -m 0700 /etc/plugbak; fi
install -m 0644 "$here"/systemd/plugbak@.{service,timer} "$units/"
if command -v restorecon >/dev/null; then
    restorecon /usr/local/bin/plugbak /etc/plugbak.toml /etc/plugbak "$units/plugbak@.service" "$units/plugbak@.timer"
fi
systemctl daemon-reload
echo 'Installed. No disks enrolled or timers enabled.'
