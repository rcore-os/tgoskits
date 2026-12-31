#!/bin/sh
# Run once on Linux with the checked Ubuntu volume mounted at the given path.
set -eu
[ "$#" -eq 1 ] && [ "$(id -u)" = 0 ] || {
    echo 'Usage: sudo sh prepare-home.sh <mounted Ubuntu root>' >&2
    exit 1
}
cd "$1"
mountpoint -q . && [ "$(findmnt -nro FSTYPE --target .)" = ext4 ] || {
    echo 'Expected an ext4 mount point' >&2
    exit 1
}
umask 077
target=.starry-home-v1.img
if [ -e "$target" ] || [ -L "$target" ]; then
    echo 'Refusing to replace an existing home image' >&2
    exit 1
fi
work=$(mktemp -d .starry-provision.XXXXXXXX)
trap 'rm -f "$work/seed/.starry-home" "$work/image"; rmdir "$work/seed" "$work"' EXIT
mkdir "$work/seed"
printf 'SE3588 home v1\n' > "$work/seed/.starry-home"
dd if=/dev/zero of="$work/image" bs=1M count=64
mkfs.ext4 -q -b 4096 -L STARRY_HOME -O ^has_journal,^orphan_file,^metadata_csum_seed \
    -E nodiscard -d "$work/seed" "$work/image"
e2fsck -fn "$work/image"
ln -T "$work/image" "$target"
sync
