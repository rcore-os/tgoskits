#!/usr/bin/env bash
set -euo pipefail
app=$(cd "$(dirname "$0")/.." && pwd)
work=${NESTED_ASSETS:?}
export STARRY_APP_DIR=$app STARRY_OVERLAY_DIR=$work/overlay
bash "$app/prebuild.sh"
payload=$STARRY_OVERLAY_DIR/usr/libexec/nested-qemu
if [[ $1 == linux ]]; then
    sh "$payload/start.sh" compare
    exit
fi

# Only take BusyBox and its loader from the stock Alpine image.
root=$STARRY_OVERLAY_DIR
mkdir -p "$root"/{bin,sbin,lib,dev,proc,sys,tmp,var/tmp}
for path in /bin/busybox /lib/ld-musl-x86_64.so.1; do
    debugfs -R "cat $path" "$2" > "$root$path"
    test -s "$root$path"
    chmod 755 "$root$path"
done
ln -s busybox "$root/bin/sh"
cat > "$root/sbin/init" <<'INIT'
#!/bin/sh
export PATH=/bin
/bin/busybox --install -s /bin
sh /usr/libexec/nested-qemu/start.sh compare || echo NESTED_PAIR_FAILED
poweroff -f
INIT
chmod 755 "$root/sbin/init"
mkfs.ext4 -q -d "$root" -F "$work/disk.img" 384M
id=$(cat "$work/boot-id")
cat > "$work/pair.toml" <<CONFIG
args = [
    "-machine", "q35,accel=kvm", "-cpu", "host,+vmx,-la57,enforce",
    "-nographic", "-m", "2G", "-smp", "1",
    "-device", "nvme,serial=starry,drive=nvm,max_ioqpairs=64,msix_qsize=65",
    "-drive", "id=nvm,if=none,format=raw,file=\${workspace}/target/axbuild/rootfs/rootfs-x86_64-alpine.img",
]
uefi = true
to_bin = true
timeout = 700
success_regex = ['(?m)^NESTED_PAIR_PASSED boot=$id\r?\n']
fail_regex = ['(?m)^NESTED_PAIR_FAILED\r?\n', '(?i)panicked at', '(?i)segmentation fault']
CONFIG
cargo xtask starry test qemu --build-config "$app/kvm/build-x86_64-unknown-none.toml" \
    --qemu-config "$work/pair.toml" --rootfs "$work/disk.img"
