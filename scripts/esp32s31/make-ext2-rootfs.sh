#!/usr/bin/env bash
# Build the read-only ext2 root filesystem mounted from the ESP-Hosted flash
# window.
#
# Usage: make-ext2-rootfs.sh <userland-dir> [output] [size]
#   userland-dir contains busybox and libc.so from extract-userland.sh.
#   size defaults to 0x200000 and must fit inside the 8 MiB rootfs partition.
set -euo pipefail

if [ -z "${FAKEROOTKEY:-}" ] && command -v fakeroot >/dev/null 2>&1; then
    exec fakeroot -- "$0" "$@"
fi

USERLAND="${1:?usage: make-ext2-rootfs.sh <userland-dir> [output] [size]}"
OUT="${2:-out/rootfs.ext2}"
SIZE="${3:-0x200000}"
EXTRA="${4:-}"

if [ -x "$USERLAND/busybox" ] && [ -f "$USERLAND/libc.so" ]; then
    BUSYBOX="$USERLAND/busybox"
    LIBC="$USERLAND/libc.so"
elif [ -x "$USERLAND/bin/busybox" ] && [ -f "$USERLAND/lib/libc.so" ]; then
    BUSYBOX="$USERLAND/bin/busybox"
    LIBC="$USERLAND/lib/libc.so"
else
    echo "missing busybox/libc.so under $USERLAND" >&2
    exit 1
fi
size=$((SIZE))
if (( size > 0x800000 )); then
    echo "error: rootfs size $SIZE exceeds the 8 MiB partition" >&2
    exit 1
fi

ROOT="$(mktemp -d)"
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/{bin,lib,etc,root,tmp,dev,proc,sys,run,mnt}
install -m 755 "$BUSYBOX" "$ROOT/bin/busybox"
install -m 755 "$LIBC" "$ROOT/lib/libc.so"
ln -sf libc.so "$ROOT/lib/ld-musl-riscv32-sf.so.1"

for applet in \
    sh ash ls cat cp mv rm mkdir rmdir ln chmod chown touch stat \
    dd df du free ps kill killall sleep date uname uptime dmesg \
    mount umount mknod sync reboot poweroff halt clear stty tty \
    echo printf test '[' true false env pwd id whoami grep sed awk \
    cut head tail wc sort uniq find xargs tar gzip gunzip hexdump od \
    vi top ifconfig ip route netstat nc wget mdev chroot su login; do
    ln -sf busybox "$ROOT/bin/$applet"
done

cat > "$ROOT/etc/passwd" <<'PASSWD'
root:x:0:0:root:/root:/bin/sh
PASSWD
cat > "$ROOT/etc/group" <<'GROUP'
root:x:0:
GROUP
cat > "$ROOT/etc/hostname" <<'HOST'
starry-s31
HOST
cat > "$ROOT/etc/profile" <<'PROFILE'
export HOME=/root
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
PROFILE
cat > "$ROOT/init" <<'INIT'
#!/bin/sh
export HOME=/root
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
export PS1='~ # '
echo STARRY_RV32_BOARD_INIT_PASSED
exec /bin/sh
INIT
chmod 755 "$ROOT/init"
if [ -n "$EXTRA" ]; then
    cp -a "$EXTRA/." "$ROOT/"
fi
chmod 755 "$ROOT" "$ROOT/bin" "$ROOT/lib" "$ROOT/etc" "$ROOT/root" "$ROOT/tmp" "$ROOT/mnt"

if [ -z "${FAKEROOTKEY:-}" ]; then
    echo "warning: fakeroot missing; image files stay owned by $(id -u):$(id -g)" >&2
else
    chown -R 0:0 "$ROOT"
fi

mkdir -p "$(dirname "$OUT")"
rm -f "$OUT"
truncate -s "$size" "$OUT"
mke2fs -q -F -t ext2 -b 1024 -I 128 -N 256 -O ^resize_inode \
    -d "$ROOT" "$OUT" $((size / 1024))
e2fsck -fn "$OUT" >/dev/null
echo "rootfs: $OUT ($size bytes)"
ls -l "$OUT"
