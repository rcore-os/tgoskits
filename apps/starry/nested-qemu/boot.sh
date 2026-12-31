#!/bin/sh
set -eu
cd "$(dirname "$0")"
id=$(cat boot-id)
inner_arch=$(cat inner-arch)
dir=$(mktemp -d)
log=$dir/serial
trap 'rm -rf -- "$dir"' EXIT

loader=./lib/ld-linux-x86-64.so.2
qemu=./qemu-system-$inner_arch
time_limit=300
mode=${1:-default}
cpu=IvyBridge
memory=512M
if [ "$mode" != default ]; then
    test "$inner_arch" = x86_64
    cpu=qemu64,svm=off,enforce
    memory=192M
fi
set -- -smp 1 \
    -nodefaults -display none -monitor none -serial stdio -nic none -no-reboot
case "$mode" in
    default|tcg) set -- "$@" -accel tcg,thread=single,tb-size=32 ;;
    kvm) set -- "$@" -accel kvm -trace "enable=kvm_create_vcpu,file=$dir/trace" ;;
    *) exit 2 ;;
esac
case "$inner_arch" in
    riscv64)
        # Advance virtual timers with guest instructions under two layers of TCG.
        set -- "$@" -machine virt -icount shift=3,sleep=off -cpu rv64 -m 256M \
            -bios ./opensbi.bin -kernel ./inner.bin -initrd ./init.cpio \
            -append "console=ttyS0 rdinit=/init -- $id"
        ;;
    x86_64|loongarch64)
        cp OVMF_VARS.fd "$dir/vars.fd"
        cp -R esp "$dir/esp"
        if [ "$inner_arch" = x86_64 ]; then
            set -- "$@" -L ./qemu-data -machine q35 -cpu "$cpu"
        else
            # Leave room for UEFI and the guest under double TCG.
            time_limit=780
            set -- "$@" -machine virt -cpu la464
        fi
        set -- "$@" -m "$memory" \
            -drive if=pflash,format=raw,unit=0,readonly=on,file=./OVMF_CODE.fd \
            -drive "if=pflash,format=raw,unit=1,file=$dir/vars.fd" \
            -drive "format=raw,file=fat:rw:$dir/esp"
        ;;
    aarch64)
        # Advance guest timers by instructions under double TCG.
        set -- "$@" -machine virt -icount shift=3,sleep=off -cpu cortex-a53 -m 512M \
            -kernel ./inner.bin -initrd ./init.cpio \
            -append "console=ttyAMA0 rdinit=/init -- $id"
        ;;
    *) echo "unsupported inner architecture: $inner_arch" >&2; exit 2 ;;
esac

"$loader" --library-path ./lib "$qemu" --version
{
    status=0
    echo NESTED_QEMU_START
    set -x
    timeout -k 5 "$time_limit" "$loader" --library-path ./lib "$qemu" "$@" 2>&1 || status=$?
    set +x
    echo "$status" > "$dir/status"
} | tee "$log"
status=$(cat "$dir/status")
echo "NESTED_QEMU_EXIT $status"
test "$status" = 0
# Require one start and one success for x86_64, AArch64 and LoongArch64, in that order,
# and reject any subsequent failure.
tr -d '\r' < "$log" | awk -v id="$id" -v arch="$inner_arch" '
    BEGIN { require_start = arch != "riscv64" }
    /^NESTED_INIT_STARTED$/ {
        started++
        if (require_start && (started != 1 || count != 0)) bad=1
    }
    /^NESTED_INIT_OK/ {
        if ($0 != "NESTED_INIT_OK arch=" arch " pid=1 child=42 boot=" id ||
            (require_start && started != 1)) bad=1
        count++
    }
    /NESTED_INIT_FAILED|panicked at|terminating on signal/ { bad=1 }
    END {
        if (bad || count != 1 || (require_start && started != 1)) {
            printf "NESTED_JUDGE arch=%s started=%d count=%d bad=%d\n",
                arch, started, count, bad > "/dev/stderr"
            exit 1
        }
    }'
if [ "$mode" = kvm ]; then
    grep '^kvm_create_vcpu ' "$dir/trace"
fi
echo "NESTED_RETURNED boot=$id"
