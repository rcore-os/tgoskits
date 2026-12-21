#!/bin/sh
set -eu
cd /usr/libexec/nested-qemu
id=$(cat boot-id)
inner_arch=$(cat inner-arch)
dir=$(mktemp -d)
log=$dir/serial
trap 'rm -rf -- "$dir"' EXIT

loader=./lib/ld-linux-x86-64.so.2
qemu=./qemu-system-$inner_arch
set -- -accel tcg,thread=single,tb-size=32 -smp 1 \
    -nodefaults -display none -monitor none -serial stdio -nic none -no-reboot
case "$inner_arch" in
    riscv64)
        # Advance virtual timers with guest instructions under two layers of TCG.
        set -- "$@" -machine virt -icount shift=3,sleep=off -cpu rv64 -m 256M \
            -bios ./opensbi.bin -kernel ./inner.bin -initrd ./init.cpio \
            -append "console=ttyS0 rdinit=/init -- $id"
        ;;
    x86_64)
        cp OVMF_VARS.fd "$dir/vars.fd"
        cp -R esp "$dir/esp"
        set -- "$@" -L ./qemu-data -machine q35 -cpu IvyBridge -m 512M \
            -drive if=pflash,format=raw,unit=0,readonly=on,file=./OVMF_CODE.fd \
            -drive "if=pflash,format=raw,unit=1,file=$dir/vars.fd" \
            -drive "format=raw,file=fat:rw:$dir/esp"
        ;;
    *) echo "unsupported inner architecture: $inner_arch" >&2; exit 2 ;;
esac

"$loader" --library-path ./lib "$qemu" --version
{
    status=0
    echo NESTED_QEMU_START
    set -x
    timeout -k 5 300 "$loader" --library-path ./lib "$qemu" "$@" 2>&1 || status=$?
    set +x
    echo "$status" > "$dir/status"
} | tee "$log"
status=$(cat "$dir/status")
echo "NESTED_QEMU_EXIT $status"
test "$status" = 0
# Only the inner QEMU output reaches this log. The x86_64 check expects the
# inner kernel's Info banner before the init test starts.
tr -d '\r' < "$log" | awk -v id="$id" -v arch="$inner_arch" '
    /^[[:space:]]*log_level = info[[:space:]]*$/ { info++ }
    /^NESTED_INIT_STARTED$/ {
        if (arch == "x86_64" && info != 1) bad=1
        started++
    }
    /^NESTED_INIT_OK/ {
        if ($0 != "NESTED_INIT_OK arch=" arch " pid=1 child=42 boot=" id ||
            (arch == "x86_64" && started != 1)) bad=1
        count++
    }
    /NESTED_INIT_FAILED|panicked at|terminating on signal/ { bad=1 }
    END {
        if (bad || count != 1 || (arch == "x86_64" && (info != 1 || started != 1))) {
            printf "NESTED_JUDGE arch=%s info=%d started=%d count=%d bad=%d\n",
                arch, info, started, count, bad > "/dev/stderr"
            exit 1
        }
    }'
echo "NESTED_RETURNED boot=$id"
