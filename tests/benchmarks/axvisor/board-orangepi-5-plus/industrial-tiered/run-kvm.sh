#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
set -u

PATH=/bin:/usr/bin
export PATH

failure_reported=0
shm=
console_log=
zephyr_log=
zephyr_qemu_log=
watchdog_pid=
zephyr_wrapper_pid=
linux_wrapper_pid=

fail() {
  failure_reported=1
  printf '\nINDUSTRIAL_TIERED_FAIL backend=kvm reason=%s exit=1\n' "$1"
  exit 1
}

handle_signal() {
  failure_reported=1
  printf '\nINDUSTRIAL_TIERED_FAIL backend=kvm reason=%s exit=%s\n' "$1" "$2"
  exit "$2"
}

cleanup() {
  status=$?
  trap - 0 1 2 15
  for pid in "$watchdog_pid" "$zephyr_wrapper_pid" "$linux_wrapper_pid"; do
    if [ -n "$pid" ]; then
      kill "$pid" 2>/dev/null || true
    fi
  done
  for pid in "$watchdog_pid" "$zephyr_wrapper_pid" "$linux_wrapper_pid"; do
    if [ -n "$pid" ]; then
      wait "$pid" 2>/dev/null || true
    fi
  done
  if [ "$status" -ne 0 ] && [ "$failure_reported" -eq 0 ]; then
    printf '\nINDUSTRIAL_TIERED_FAIL backend=kvm reason=unexpected-exit exit=%s\n' \
      "$status"
  fi
  for path in "$shm" "$console_log" "$zephyr_log" "$zephyr_qemu_log"; do
    if [ -n "$path" ]; then
      rm -f "$path" 2>/dev/null || true
    fi
  done
  exit "$status"
}

trap cleanup 0
trap 'handle_signal interrupted SIGINT 130' 2
trap 'handle_signal terminated SIGHUP 129' 1
trap 'handle_signal terminated SIGTERM 143' 15

case "$0" in
  */*)
    script_dir=${0%/*}
    [ -n "$script_dir" ] || script_dir=/
    ;;
  *)
    script_dir=.
    ;;
esac
root=$(CDPATH= cd -- "$script_dir" && pwd) || fail script-root
image=$root/linux/Image
initrd=$root/linux/initramfs.cpio.gz
zephyr=$root/zephyr/kvm/zephyr.elf
manifest=$root/SHA256SUMS

[ -f "$manifest" ] || fail asset-manifest-missing
command -v sha256sum >/dev/null 2>&1 || fail dependency-sha256sum

manifest_files=0
listed_run_kvm=0
listed_linux_image=0
listed_linux_initramfs=0
listed_axvisor_bin=0
listed_axvisor_dtb=0
listed_kvm_elf=0
while IFS= read -r manifest_line || [ -n "$manifest_line" ]; do
  [ -n "$manifest_line" ] || fail asset-manifest-format
  manifest_path=${manifest_line#*  }
  case "$manifest_path" in
    run-kvm.sh) listed_run_kvm=1 ;;
    linux/Image) listed_linux_image=1 ;;
    linux/initramfs.cpio.gz) listed_linux_initramfs=1 ;;
    zephyr/axvisor/zephyr.bin) listed_axvisor_bin=1 ;;
    zephyr/axvisor/zephyr.dtb) listed_axvisor_dtb=1 ;;
    zephyr/kvm/zephyr.elf) listed_kvm_elf=1 ;;
  esac
  manifest_files=$((manifest_files + 1))
done < "$manifest"

[ "$manifest_files" -eq 6 ] || fail asset-manifest-files
[ "$listed_run_kvm" -eq 1 ] &&
  [ "$listed_linux_image" -eq 1 ] &&
  [ "$listed_linux_initramfs" -eq 1 ] &&
  [ "$listed_axvisor_bin" -eq 1 ] &&
  [ "$listed_axvisor_dtb" -eq 1 ] &&
  [ "$listed_kvm_elf" -eq 1 ] || fail asset-manifest-files

if ! (cd "$root" && sha256sum -c "$manifest" >/dev/null 2>&1); then
  (cd "$root" && sha256sum -c "$manifest") >&2 || true
  fail asset-manifest-mismatch
fi

if [ -n "${QEMU_AARCH64_BIN:-}" ]; then
  qemu=$QEMU_AARCH64_BIN
  case "$qemu" in
    */*) ;;
    *) qemu=$(command -v "$qemu" 2>/dev/null || true) ;;
  esac
  [ -n "$qemu" ] && [ -x "$qemu" ] || fail qemu-system-aarch64
else
  qemu=$(command -v qemu-system-aarch64 2>/dev/null || true)
  [ -n "$qemu" ] || fail qemu-system-aarch64
fi

[ -c /dev/kvm ] && [ -r /dev/kvm ] && [ -w /dev/kvm ] || fail kvm-device
[ -d /dev/shm ] && [ -w /dev/shm ] || fail dev-shm
command -v taskset >/dev/null 2>&1 || fail dependency-taskset
command -v rm >/dev/null 2>&1 || fail dependency-rm
command -v sleep >/dev/null 2>&1 || fail dependency-sleep

timeout_s=${INDUSTRIAL_TIERED_KVM_TIMEOUT_S:-1800}
case "$timeout_s" in
  ''|*[!0-9]*) fail kvm-timeout-invalid ;;
esac
[ "$timeout_s" -gt 0 ] || fail kvm-timeout-invalid

run_id=$$
shm=/dev/shm/industrial-tiered-kvm.$run_id.shm
console_log=/dev/shm/industrial-tiered-kvm.$run_id.console
zephyr_log=/dev/shm/industrial-tiered-kvm.$run_id.zephyr.log
zephyr_qemu_log=/dev/shm/industrial-tiered-kvm.$run_id.zephyr.qemu.log
rm -f "$shm" "$console_log" "$zephyr_log" "$zephyr_qemu_log" 2>/dev/null ||
  fail tmp-file
: > "$console_log" || fail console-log
if command -v dd >/dev/null 2>&1; then
  dd if=/dev/zero of="$shm" bs=262144 count=1 2>/dev/null || fail shm-create
fi

(
  watchdog_sleep=
  trap 'if [ -n "$watchdog_sleep" ]; then kill "$watchdog_sleep" 2>/dev/null || true; wait "$watchdog_sleep" 2>/dev/null || true; fi; exit 0' 1 2 15
  sleep "$timeout_s" &
  watchdog_sleep=$!
  wait "$watchdog_sleep"
  printf '\nINDUSTRIAL_TIERED_FAIL backend=kvm reason=timeout exit=124\n' \
    >> "$console_log"
) &
watchdog_pid=$!

(
  zephyr_qemu=
  zephyr_stopping=0
  stop_zephyr() {
    zephyr_stopping=1
    if [ -n "$zephyr_qemu" ]; then
      kill -KILL "$zephyr_qemu" 2>/dev/null || true
      wait "$zephyr_qemu" 2>/dev/null || true
    fi
    exit 0
  }
  trap stop_zephyr 1 2 15
  # CPU affinity mask 4 selects host CPU2.
  taskset 4 "$qemu" \
    -accel kvm -cpu host \
    -machine virt,gic-version=3,highmem=off \
    -smp 1 -m 128M \
    -display none -monitor none -nic none -no-reboot \
    -kernel "$zephyr" \
    -object "memory-backend-file,share=on,size=256K,mem-path=$shm,id=shm" \
    -device "ivshmem-plain,memdev=shm,bus=pcie.0,addr=0x1" \
    -chardev "file,id=zlog,path=$zephyr_log" \
    -serial chardev:zlog \
    </dev/null >"$zephyr_qemu_log" 2>&1 &
  zephyr_qemu=$!
  wait "$zephyr_qemu"
  rc=$?
  if [ "$zephyr_stopping" -eq 1 ]; then
    exit 0
  fi
  printf '\nINDUSTRIAL_TIERED_FAIL backend=kvm reason=zephyr-qemu-exit status=%s exit=1\n' \
    "$rc" >> "$console_log"
) &
zephyr_wrapper_pid=$!

if ! sleep 0.2 2>/dev/null; then
  sleep 1
fi
if ! kill -0 "$zephyr_wrapper_pid" 2>/dev/null; then
  wait "$zephyr_wrapper_pid" 2>/dev/null || true
  zephyr_wrapper_pid=
  fail zephyr-start
fi

append="console=ttyAMA0 rdinit=/init loglevel=3 quiet industrial_tiered_backend=kvm"
(
  linux_qemu=
  linux_stopping=0
  stop_linux() {
    linux_stopping=1
    if [ -n "$linux_qemu" ]; then
      kill -KILL "$linux_qemu" 2>/dev/null || true
      wait "$linux_qemu" 2>/dev/null || true
    fi
    exit 0
  }
  trap stop_linux 1 2 15
  # CPU affinity mask 1 selects host CPU0.
  taskset 1 "$qemu" \
    -accel kvm -cpu host \
    -machine virt,gic-version=3,highmem=off \
    -smp 1 -m 512M \
    -display none -monitor none -nic none -no-reboot \
    -kernel "$image" -initrd "$initrd" -append "$append" \
    -object "memory-backend-file,share=on,size=256K,mem-path=$shm,id=shm" \
    -device "ivshmem-plain,memdev=shm,bus=pcie.0,addr=0x1" \
    -serial stdio \
    </dev/null >> "$console_log" 2>&1 &
  linux_qemu=$!
  wait "$linux_qemu"
  rc=$?
  if [ "$linux_stopping" -eq 1 ]; then
    exit 0
  fi
  printf '\nINDUSTRIAL_TIERED_FAIL backend=kvm reason=linux-qemu-exit status=%s exit=1\n' \
    "$rc" >> "$console_log"
) &
linux_wrapper_pid=$!

seen_lines=0
terminal=0
status=1
pending_fail=
while [ "$terminal" -eq 0 ]; do
  line_count=0
  while IFS= read -r line; do
    line_count=$((line_count + 1))
    if [ "$line_count" -le "$seen_lines" ]; then
      continue
    fi
    case "$line" in
      *"INDUSTRIAL_TIERED_DONE backend=kvm status=ok"*)
        printf '%s\n' "$line"
        terminal=1
        status=0
        break
        ;;
      *INDUSTRIAL_TIERED_FAIL*)
        pending_fail="INDUSTRIAL_TIERED_FAIL${line#*INDUSTRIAL_TIERED_FAIL}"
        terminal=1
        failure_reported=1
        status=1
        break
        ;;
      *INDUSTRIAL_TIERED_DONE*)
        printf '%s\n' "$line"
        pending_fail='INDUSTRIAL_TIERED_FAIL backend=kvm reason=unexpected-done exit=1'
        terminal=1
        failure_reported=1
        status=1
        break
        ;;
      *"Kernel panic"*)
        printf '%s\n' "$line"
        pending_fail='INDUSTRIAL_TIERED_FAIL backend=kvm reason=linux-kernel-panic exit=1'
        terminal=1
        failure_reported=1
        status=1
        break
        ;;
      *)
        printf '%s\n' "$line"
        ;;
    esac
  done < "$console_log"
  seen_lines=$line_count
  if [ "$terminal" -eq 0 ]; then
    if ! sleep 0.1 2>/dev/null; then
      sleep 1
    fi
  fi
done

if [ "$terminal" -eq 0 ]; then
  failure_reported=1
  status=1
  pending_fail='INDUSTRIAL_TIERED_FAIL backend=kvm reason=console-closed exit=1'
fi

if [ "$status" -ne 0 ]; then
  if [ -s "$zephyr_log" ]; then
    printf '\nINDUSTRIAL_TIERED_KVM_ZEPHYR_LOG_BEGIN\n'
    while IFS= read -r zephyr_line || [ -n "$zephyr_line" ]; do
      printf 'zephyr-qemu: %s\n' "$zephyr_line"
    done <"$zephyr_log"
    printf 'INDUSTRIAL_TIERED_KVM_ZEPHYR_LOG_END\n'
  fi
  if [ -s "$zephyr_qemu_log" ]; then
    printf '\nINDUSTRIAL_TIERED_KVM_ZEPHYR_QEMU_LOG_BEGIN\n'
    while IFS= read -r qemu_line || [ -n "$qemu_line" ]; do
      printf 'zephyr-qemu: %s\n' "$qemu_line"
    done <"$zephyr_qemu_log"
    printf 'INDUSTRIAL_TIERED_KVM_ZEPHYR_QEMU_LOG_END\n'
  fi
  printf '%s\n' \
    "${pending_fail:-INDUSTRIAL_TIERED_FAIL backend=kvm reason=unknown-failure exit=1}"
fi

exit "$status"
