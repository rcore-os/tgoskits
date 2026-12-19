#!/usr/bin/env bash
# Prepare a private BusyBox disk, then boot StarryOS using the project runner.
set -euo pipefail
if [[ $# != 3 ]]; then
    echo "usage: $0 QEMU_BUNDLE FREERTOS_TAR_GZ BUSYBOX_IMG_TAR_XZ" >&2
    exit 2
fi
bundle=$(realpath "$1")
archive=$(realpath "$2")
rootfs=$(realpath "$3")
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

(
    cd "$work"
    echo "e148d3a442ac7652c998e0a932c4cc2a3c6abff66a3a0a96a7678c0cd092d41c  $archive" | sha256sum -c -
    tar -xzf "$archive"
    src=FreeRTOS-Kernel-11.2.0
    rounds=${QUEUE_ROUNDS:-10000000}
    [[ $rounds == 1000000 || $rounds == 10000000 ]] || exit 2
    echo "queue round trips per boot: $rounds"
    gcc -DQUEUE_ROUNDS="$rounds" -m32 -march=i486 -mno-sse -msoft-float -mpreferred-stack-boundary=2 \
        -ffreestanding -nostdlib -fno-pie -no-pie -Os -fno-stack-protector \
        -ffunction-sections -fdata-sections -Wl,--gc-sections,--build-id=none \
        -Wl,-T,"$here/port/rom.ld" -I"$here/port" -I"$src/include" \
        "$here"/port/{start.S,kernel.c} "$src"/{tasks,queue,list}.c -o guest.elf
    objcopy -O binary guest.elf guest.bin
    test "$(stat -c %s guest.bin)" = 65536
    sha256sum guest.bin "$bundle/qemu-system-x86_64"
    x86_64-linux-musl-gcc -static -O2 -Wall -Wextra -Werror "$here/../c/src/main.c" -o kvm-vmx
    for tool in boot measure; do
        x86_64-linux-musl-gcc -static -O2 -Wall -Wextra -Werror "$here/$tool.c" -o "$tool"
    done
    "$bundle/lib/ld-linux-x86-64.so.2" --library-path "$bundle/lib" \
        "$bundle/qemu-system-x86_64" --version
    tar -xOf "$rootfs" --wildcards '*.img' > disk.img
    mkdir lib
    cp -L "$bundle"/{qemu-system-x86_64,accel-tcg-x86_64.so,kvmvapic.bin} .
    cp -L "$bundle"/lib/* lib/
    {
        echo 'mkdir /q'
        echo 'mkdir /q/lib'
        for file in kvm-vmx boot measure guest.bin qemu-system-x86_64 accel-tcg-x86_64.so kvmvapic.bin lib/*; do
            [[ ${file##*/} =~ ^[a-zA-Z0-9._+-]+$ && -s $file ]]
            echo "write $file /q/$file"
            echo "set_inode_field /q/$file mode 0100755"
        done
    } > inject.txt
    debugfs -w -f inject.txt disk.img > /dev/null
    # debugfs does not always return an error status for a failed write.
    while read -r action file dest; do
        if [[ $action == write ]]; then
            debugfs -R "dump $dest copy" disk.img 2>/dev/null
            cmp "$file" copy
            unlink copy
        fi
    done < inject.txt
)

cargo xtask starry test qemu \
    --build-config "$here/../build-x86_64-unknown-none.toml" \
    --qemu-config "$here/run.toml" --rootfs "$work/disk.img"
