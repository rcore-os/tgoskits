#!/bin/sh
set -eu
cd /usr/libexec/nested-qemu
id=$(cat boot-id)
dir=$(mktemp -d)
log=$dir/serial
trap 'rm -f "$log" "$dir/status"; rmdir "$dir"' EXIT
echo NESTED_QEMU_START
./lib/ld-linux-x86-64.so.2 --library-path ./lib ./qemu-system-riscv64 --version
{
    status=0
    # Advance virtual timers with guest instructions even under two layers of TCG.
    timeout -k 5 300 ./lib/ld-linux-x86-64.so.2 --library-path ./lib ./qemu-system-riscv64 \
        -machine virt -accel tcg,thread=single,tb-size=32 -icount shift=3,sleep=off \
        -cpu rv64 -smp 1 -m 256M \
        -nodefaults -display none -monitor none -serial stdio -nic none -no-reboot \
        -bios ./opensbi.bin -kernel ./inner.bin -initrd ./init.cpio \
        -append "console=ttyS0 rdinit=/init -- $id" 2>&1 || status=$?
    echo "$status" > "$dir/status"
} | tee "$log"
status=$(cat "$dir/status")
echo "NESTED_QEMU_EXIT $status"
test "$status" = 0
tr -d '\r' < "$log" | awk -v id="$id" '
    /^NESTED_INIT_OK/ {
        if ($0 != "NESTED_INIT_OK arch=riscv64 pid=1 child=42 boot=" id) bad=1
        count++
    }
    /NESTED_INIT_FAILED|panicked at|terminating on signal/ { bad=1 }
    END { exit (bad || count != 1) }'
echo "NESTED_RETURNED boot=$id"
