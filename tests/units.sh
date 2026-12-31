#!/usr/bin/env bash
set -euo pipefail
root=$(mktemp -d "${TMPDIR:-/tmp}/plugbak-units.XXXXXXXX")
trap 'rm -rf -- "$root"' EXIT
mkdir -p "$root"/{usr/local/bin,usr/lib/systemd,etc/systemd/system}
cp -a /usr/lib/systemd/system "$root/usr/lib/systemd/"
install -m 0755 "${CARGO_TARGET_DIR:-target}/debug/plugbak" "$root/usr/local/bin/plugbak"
install -m 0644 systemd/plugbak@.{service,timer} "$root/etc/systemd/system/"
systemd-analyze --root="$root" --man=no --recursive-errors=no verify plugbak@.service plugbak@.timer

# Exercise enablement without starting anything in the host manager.
unit=plugbak@offline-test.timer
systemctl --root="$root" --quiet enable "$unit"
systemctl --root="$root" --quiet is-enabled "$unit"
systemctl --root="$root" --quiet disable "$unit"
[[ $(systemctl --root="$root" is-enabled "$unit" || :) == disabled ]]
