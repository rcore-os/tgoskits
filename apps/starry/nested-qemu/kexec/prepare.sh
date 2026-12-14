#!/usr/bin/env bash
# Prepare a private NVMe image, with the proof available only to the new kernel.
set -euo pipefail
: "${NESTED_NEXT_ELF:?set the Info-level StarryOS kexec ELF}"
: "${NESTED_KEXEC_TREE:?set the checkout containing the matching RISC-V kexec profile}"
assets=${NESTED_ASSETS:?}
app=$(cd "$(dirname "$0")" && pwd)
disk=$assets/disk
mkdir -p "$disk"/{boot,dev,proc,sys,tmp,var,run,etc,sbin,usr,root} "$assets/proof/boot"
riscv64-linux-musl-gcc -std=gnu11 -static -O2 -Wall -Wextra -Werror "$app/switch.c" -o "$disk/switch"
cp "$assets/initrd/init" "$disk/init"
# Leave the original ELF untouched. Keep its loadable segments and kexec note.
riscv64-linux-musl-objcopy --strip-debug "$NESTED_NEXT_ELF" "$disk/next.elf"
ln -s /boot/config "$disk/boot-id"
cp "$assets/boot-id" "$assets/proof/boot/config"
cargo xtask image pack-initramfs "$assets/proof" "$disk/proof.cpio"
sha256sum "$disk/next.elf" "$disk/proof.cpio"
# Reserve space for ext4 metadata and its journal, with room for larger ELFs.
size=$(du -sm --apparent-size "$disk" | cut -f1)
truncate -s "$((size + size / 8 + 64))M" "$assets/guest.img"
mkfs.ext4 -q -F -b 4096 -i 65536 -m 0 -d "$disk" "$assets/guest.img"
