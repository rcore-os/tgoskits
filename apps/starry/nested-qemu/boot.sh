#!/bin/sh
set -eu
cd /usr/libexec/nested-qemu
id=$(cat boot-id)
dir=$(mktemp -d)
log=$dir/serial
trap 'rm -f "$log" "$dir/status"; rmdir "$dir"' EXIT
echo NESTED_QEMU_START
./lib/ld-linux-x86-64.so.2 --library-path ./lib ./qemu-system-riscv64 --version
handoff=0
if test -f ./args.sh; then
    handoff=1
    . ./args.sh
else
    # Advance virtual timers with guest instructions even under two layers of TCG.
    set -- -machine virt -accel tcg,thread=single,tb-size=32 -icount shift=3,sleep=off \
        -cpu rv64 -smp 1 -m 256M \
        -nodefaults -display none -monitor none -serial stdio -nic none -no-reboot \
        -bios ./opensbi.bin -kernel ./inner.bin -initrd ./init.cpio \
        -append "console=ttyS0 rdinit=/init -- $id"
fi
{
    status=0
    timeout -k 5 300 ./lib/ld-linux-x86-64.so.2 --library-path ./lib ./qemu-system-riscv64 \
        "$@" 2>&1 || status=$?
    echo "$status" > "$dir/status"
} | tee "$log"
status=$(cat "$dir/status")
echo "NESTED_QEMU_EXIT $status"
test "$status" = 0
tr -d '\r' < "$log" | awk -v id="$id" -v handoff="$handoff" '
    /^NESTED_HANDOFF_LOADED / {
        if (!handoff || phase || $0 != "NESTED_HANDOFF_LOADED boot=" id) bad=1
        phase=1
    }
    /^RISC-V64 kexec entry\.$/ { if (phase != 1) bad=1; phase=2 }
    /^log_level = info$/ && handoff { if (phase != 2) bad=1; phase=3 }
    /^NESTED_INIT_OK / {
        if (phase != 3*handoff || $0 != "NESTED_INIT_OK arch=riscv64 pid=1 child=42 boot=" id) bad=1
        phase=4
    }
    /NESTED_(INIT|HANDOFF)_FAILED|panicked at|terminating on signal/ { bad=1 }
    END { exit (bad || phase != 4) }'
echo "NESTED_RETURNED boot=$id"
