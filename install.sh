#!/usr/bin/env bash
# Run manually from a reviewed checkout. Enrollment and activation are separate.
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
umask 077
cd -- "$(dirname -- "$0")"
if (( EUID != 0 )) || (( $# != 1 )); then
    echo 'Usage as root: bash install.sh config.local.toml' >&2
    exit 2
fi
lib=/usr/local/libexec/backup-dispatch
units=/etc/systemd/system
config=/etc/backup-dispatch.toml
dropin=backup-dispatch@kopia.service.d/repository.conf
for path in "$lib" "$config" "$units/$dropin" "$units/backup-dispatch@.service" "$units/backup-dispatch@.timer"; do
    if [[ -e $path || -L $path ]]; then
        echo "Refusing to overwrite $path" >&2
        exit 1
    fi
done
for cmd in python3 kopia btrfs rsync findmnt smartctl lsblk mount umount sync; do
    command -v "$cmd" >/dev/null
done
[[ -r /etc/kopia/backup.env && -r /root/.config/kopia/repository.config ]]
python3 -IB - "$1" <<'PY'
from pathlib import Path
import pwd, sys, tomllib, uuid
c = tomllib.loads(Path(sys.argv[1]).read_text())
if not pwd.getpwnam(c['user']).pw_uid or not Path(c['source']).is_absolute():
    sys.exit('Expected an unprivileged user and absolute source path')
if not isinstance(c['exclude_wechat'], bool) or not isinstance(c['folders'], list) or not c['folders']:
    sys.exit('Check folders and exclude_wechat')
for name in c['folders']:
    if not name or name in ('.', '..') or '/' in name or not (Path(c['source']) / name).is_dir():
        sys.exit('Check source directories')
if uuid.UUID(c['archive_uuid']) == uuid.UUID(c['kopia_uuid']):
    sys.exit('Expected distinct filesystem UUIDs')
PY
for path in /mnt/backup /mnt/archive; do
    if [[ ! -d $path ]]; then mkdir -m 0755 "$path"; fi
done
install -d -m 0755 "$lib"
install -m 0644 dispatch.py archive.py maintenance.py "$lib/"
install -m 0600 "$1" "$config"
install -m 0644 systemd/backup-dispatch@.{service,timer} "$units/"
install -D -m 0644 "systemd/$dropin" "$units/$dropin"
if command -v restorecon >/dev/null; then
    restorecon -R "$lib" "$config" "$units/backup-dispatch@.service" "$units/backup-dispatch@.timer" "$units/$dropin"
fi
systemctl daemon-reload
echo 'Installed. Timers unchanged. Follow the enrollment steps in README.md.'
