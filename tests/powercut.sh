#!/usr/bin/env bash
# Optional Linux/KVM test. The guest sees only a fresh raw file, never a host disk.
set -euo pipefail
kernel=${KERNEL:-/usr/lib/modules/$(uname -r)/vmlinuz}
binary=${CARGO_TARGET_DIR:-target}/debug/plugbak
[[ -r $kernel && -x $binary && -w /dev/kvm ]] || {
    echo 'Need KVM, a readable kernel with built-in virtio-blk and Btrfs, and cargo build --features fault-injection' >&2
    exit 2
}
work=$(mktemp -d "${TMPDIR:-/tmp}/plugbak-vm.XXXXXXXX")
vm=
stop_vm() {
    if [[ -n $vm ]]; then
        kill -KILL "$vm" 2>/dev/null || :
        wait "$vm" 2>/dev/null || :
        vm=
    fi
}
trap 'stop_vm; rm -rf -- "$work"' EXIT
root=$work/guest
mkdir -p "$root"/{bin,dev,etc,proc,sys,lab,tmp,usr/bin,volume}
chmod 1777 "$root/tmp"
cp "$binary" "$root/usr/bin/plugbak"
cp -L /bin/bash "$root/bin/bash"
for program in mount umount setpriv rsync cat mkdir chown sync ln id sed smartctl; do
    cp -L "$(type -P "$program")" "$root/usr/bin/$program"
done
ldd "$root/bin/bash" "$root"/usr/bin/* | awk '$2=="=>" && $3~/^\// {print $3} $1~/^\// && $1!~/:$/ {print $1}' | sort -u |
    while IFS= read -r lib; do install -D -m 0755 "$lib" "$root$lib"; done
printf 'root:x:0:0::/:/bin/bash\nowner:x:1000:1000::/lab:/bin/bash\n' > "$root/etc/passwd"
printf 'root:x:0:\nowner:x:1000:\n' > "$root/etc/group"
cat > "$root/etc/plugbak.toml" <<'TOML'
state_dir = "/lab/state"
archive_user = "owner"
[targets.disk]
type = "directory"
path = "/lab/target"
id = "guest-test"
[jobs.media]
target = "disk"
engine = "archive"
source = "/lab/source"
rules = [{path="docs", mode="archive"}, {path="cache", mode="snapshot", days=0}]
TOML
cat > "$root/etc/physical.toml" <<'TOML'
state_dir = "/tmp/physical-state"
archive_user = "owner"
[targets.test]
type = "btrfs"
path = "/volume"
id = "kvm-physical"
uuid = "19f1c410-00ea-423b-87a1-08df48bdf112"
[jobs.physical]
engine = "archive"
target = "test"
source = "/tmp/source"
rules = [{path="docs", mode="archive"}]
TOML
cat > "$root/init" <<'GUEST'
#!/bin/bash
set -eu
export PATH=/usr/bin:/bin LC_ALL=C
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
read -r cmd </proc/cmdline
[[ $cmd == *plugbak_test=* ]]
mode=${cmd##*plugbak_test=}
trap 'echo PLUGBAK_VM_FAILED; exit 1' ERR
if [[ $mode == renamed ]]; then
    mkdir -p /dev/disk/by-uuid /tmp/source/docs
    ln -s /dev/vda /dev/disk/by-uuid/19f1c410-00ea-423b-87a1-08df48bdf112
    # Virtio has no SMART health result. No marker may be written, including
    # when the supervisor temporarily mounts this disk in a private namespace.
    reject_enrollment() {
        local failure
        if failure=$(plugbak --config /etc/physical.toml enroll test 2>&1); then
            echo PLUGBAK_VM_FAILED; exit 1
        fi
        echo "$failure"
        [[ $failure == *SMART* && ! -e /volume/.plugbak-id && ! -e /volume/PlugBak ]]
    }
    if plugbak --config /etc/physical.toml analyze physical >/tmp/report 2>&1; then echo PLUGBAK_VM_FAILED; exit 1; fi
    [[ $(cat /tmp/report) == *'already be mounted'* ]]
    reject_enrollment
    mount -t btrfs /dev/vda /volume
    [[ ! -e /volume/.plugbak-id && ! -e /volume/PlugBak ]]
    before=$(sed -n '\| /volume |p' /proc/self/mountinfo)
    reject_enrollment
    [[ -n $before && $before == "$(sed -n '\| /volume |p' /proc/self/mountinfo)" ]]
    umount /volume
fi
mount -t btrfs /dev/vda /lab
cd /lab
run() { setpriv --reuid=1000 --regid=1000 --clear-groups -- plugbak "$@"; }
if [[ $mode != recover ]]; then
    mkdir -p target source/docs source/cache state
    echo original >source/docs/note
    echo stale >source/cache/item
    chown -R 1000:1000 source target state
    run enroll disk
    run run media
    first=(target/PlugBak/snapshots/media/*)
    echo "${first[0]##*/}" >first-id
    echo revised >source/docs/note
    echo fresh >source/cache/item
    sync
    case "$mode" in
        preserved|retired)
            run run media
            token=$(run clean media --json | sed -E 's/.*"token":"([0-9a-f]+)".*/\1/')
            PLUGBAK_FAULT="pause:$mode" run clean media --confirm "$token" ;;
        *) PLUGBAK_FAULT="pause:$mode" run run media ;;
    esac
    echo PLUGBAK_VM_FAILED
    exit 1
fi
run run media
run verify media
before=$(run history media --json)
report=$(run analyze media --json)
[[ $report == *'"capacity_bytes":536870912'* && $report == *'"metadata":{'* && $report == *'"archive":{'* ]]
run tick media
[[ $before == "$(run history media --json)" ]]
[[ ! -e target/PlugBak/retention/media/pending.json && ! -e target/PlugBak/retention/media/purging.json ]]
run restore media "$(cat first-id)" docs/note /lab/source/restored
[[ $(cat source/restored) == original ]]
points=(target/PlugBak/snapshots/media/*)
[[ $(cat "${points[-1]}/data/docs/note") == revised ]]
# Exercise the actual supervisor -> unprivileged worker progress pipe. The
# temporary supervisor index is private to this disposable boot.
sed -e 's|/lab/state|/tmp/supervised|' -e 's/jobs.media/jobs.supervised/' /etc/plugbak.toml >/tmp/jobs.toml
supervised=$(plugbak --config /tmp/jobs.toml run supervised --json)
[[ $supervised == *'"attempt":"complete"'* && $supervised == *'"active":false'* ]]
[[ ! -e /tmp/supervised/supervised.guest-test.live ]]
# Borrow a real mount inside the private VM. A nested mount must block cleanup.
mkdir /lab/foreign
mount --bind /lab/foreign target/PlugBak/snapshots
if run clean media; then echo PLUGBAK_VM_FAILED; exit 1; fi
umount target/PlugBak/snapshots
cd /
umount /lab
echo PLUGBAK_VM_RECOVERED
GUEST
chmod 755 "$root/init"
(cd "$root"; find . -print0 | cpio --null --quiet --create -H newc --owner=0:0) > "$work/initrd"
boot() {
    local phase=$1 expected=$2 line clock=10:00:00
    if [[ $phase == recover ]]; then clock=10:05:00; fi
    coproc GUEST { exec qemu-system-x86_64 -nodefaults -no-user-config -display none -no-reboot \
        -enable-kvm -cpu host -m 512M -nic none -serial stdio -rtc "base=2026-01-12T$clock" \
        -kernel "$kernel" -initrd "$work/initrd" -append "console=ttyS0 quiet panic=1 plugbak_test=$phase" \
        -drive "if=virtio,format=raw,file=$work/disk"; }
    vm=$GUEST_PID
    while IFS= read -r -t 30 line <&"${GUEST[0]}"; do
        if [[ $line == *"$expected"* ]]; then
            stop_vm
            return 0
        fi
        echo "$line" >&2
        [[ $line != *PLUGBAK_VM_FAILED* ]] || break
    done
    echo "Unexpected guest exit during $phase" >&2
    return 1
}
if (($#==0)); then set -- transfer sealed renamed published preserved retired; fi
for stage in "$@"; do
    [[ $stage =~ ^(transfer|sealed|renamed|published|preserved|retired)$ ]]
    truncate -s 512M "$work/disk"
    mkfs.btrfs -q -U 19f1c410-00ea-423b-87a1-08df48bdf112 "$work/disk"
    boot "$stage" "PLUGBAK_VM_PAUSED:$stage"
    boot recover PLUGBAK_VM_RECOVERED
    echo "Recovered after power cut: $stage"
    rm -- "$work/disk"
done
