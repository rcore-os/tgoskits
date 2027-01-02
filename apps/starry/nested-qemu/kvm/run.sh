#!/usr/bin/env bash
# Prepare a private BusyBox disk, then boot StarryOS using the project runner.
set -euo pipefail
if [[ $# != 4 ]]; then
    echo "usage: $0 DRIVER_C QEMU_BUNDLE FREERTOS_TAR_GZ BUSYBOX_IMG_TAR_XZ" >&2
    exit 2
fi
# Select one ROM per invocation. Keep the original queue count selector compatible.
if [[ -v FREERTOS_CASE && -v QUEUE_ROUNDS ]]; then
    echo "set either FREERTOS_CASE or QUEUE_ROUNDS, not both" >&2
    exit 2
fi
if [[ ! -v FREERTOS_CASE ]]; then
    case ${QUEUE_ROUNDS:-1000000} in
        1000000)  FREERTOS_CASE=B3 ;;
        10000000) FREERTOS_CASE=B4 ;;
        *) echo "QUEUE_ROUNDS must be 1000000 or 10000000" >&2; exit 2 ;;
    esac
fi
case $FREERTOS_CASE in
    A1|B1) rounds=1 ;;
    A2|B2) rounds=10000 ;;
    A3|B3) rounds=1000000 ;;
    A4|B4) rounds=10000000 ;;
    C1|C2) rounds=0 ;;
    *) echo "FREERTOS_CASE must be A1-A4, B1-B4, C1 or C2" >&2; exit 2 ;;
esac
integer=0
if [[ $FREERTOS_CASE == B* || $FREERTOS_CASE == C2 ]]; then
    integer=1
fi
echo "FreeRTOS case: $FREERTOS_CASE (queue=$rounds, integer=$integer)"

# Require the host's nested virtualization extension on the outer QEMU.
if grep -qw vmx /proc/cpuinfo; then
    nested=/sys/module/kvm_intel/parameters/nested
    if [[ -r $nested ]] && grep -Eq '^(N|0)$' "$nested"; then
        echo "Nested VMX is disabled in kvm_intel" >&2
        exit 1
    fi
    export NESTED_KVM_EXT=vmx
elif grep -qw svm /proc/cpuinfo; then
    grep -qw npt /proc/cpuinfo || {
        echo "Nested SVM requires host NPT (npt) support" >&2
        exit 1
    }
    grep -qw nrip_save /proc/cpuinfo || {
        echo "Nested SVM requires host NRIPS (nrip_save) support" >&2
        exit 1
    }
    nested=/sys/module/kvm_amd/parameters/nested
    if [[ -r $nested ]] && grep -Eq '^(N|0)$' "$nested"; then
        echo "Nested SVM is disabled in kvm_amd" >&2
        exit 1
    fi
    export NESTED_KVM_EXT=svm,+npt,+nrip-save
else
    echo "Nested KVM requires Intel VMX or AMD SVM on the host" >&2
    exit 1
fi
driver=$(realpath "$1")
shift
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
    gcc -DQUEUE_ROUNDS="$rounds" -DRUN_INTEGER="$integer" \
        -m32 -march=i486 -mno-sse -msoft-float -mpreferred-stack-boundary=2 \
        -ffreestanding -nostdlib -fno-pie -no-pie -Os -fno-stack-protector \
        -ffunction-sections -fdata-sections -Wl,--gc-sections,--build-id=none \
        -Wl,-T,"$here/port/rom.ld" -I"$here/port" -I"$src/include" \
        "$here"/port/{start.S,kernel.c} "$src"/{tasks,queue,list}.c -o guest.elf
    objcopy -O binary guest.elf guest.bin
    test "$(stat -c %s guest.bin)" = 65536
    sha256sum guest.bin "$bundle/qemu-system-x86_64"
    cc=(x86_64-linux-musl-gcc -static -O2 -Wall -Wextra -Werror)
    "${cc[@]}" "$here/boot.c" -o boot
    "${cc[@]}" -I"$here" "$here/qemu.c" "$driver" -o run-qemu
    "$bundle/lib/ld-linux-x86-64.so.2" --library-path "$bundle/lib" \
        "$bundle/qemu-system-x86_64" --version
    tar -xOf "$rootfs" --wildcards '*.img' > disk.img
    mkdir lib
    cp -L "$bundle"/{qemu-system-x86_64,accel-tcg-x86_64.so,kvmvapic.bin} .
    cp -L "$bundle"/lib/* lib/
    {
        echo 'mkdir /q'
        echo 'mkdir /q/lib'
        for file in boot run-qemu guest.bin qemu-system-x86_64 accel-tcg-x86_64.so kvmvapic.bin lib/*; do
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

cd "$here/../../../.."
cargo xtask starry test qemu \
    --build-config "$here/build-x86_64-unknown-none.toml" \
    --qemu-config "$here/run.toml" --rootfs "$work/disk.img"
