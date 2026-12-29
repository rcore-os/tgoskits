#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
set -u

export PATH=/bin:/sbin:/usr/bin:/usr/sbin

mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc 2>/dev/null || true
mount -t sysfs sysfs /sys 2>/dev/null || true

# Attach init stdio to the kernel-selected serial console.
if [ -c /dev/console ]; then
  exec </dev/console >/dev/console 2>&1
elif [ -c /dev/ttyAMA0 ]; then
  exec </dev/ttyAMA0 >/dev/ttyAMA0 2>&1
elif [ -c /dev/ttyS0 ]; then
  exec </dev/ttyS0 >/dev/ttyS0 2>&1
fi

backend=
if [ -r /proc/cmdline ]; then
  cmdline=$(cat /proc/cmdline 2>/dev/null || true)
  for argument in $cmdline; do
    case "$argument" in
      industrial_tiered_backend=*)
        backend=${argument#industrial_tiered_backend=}
        ;;
    esac
  done
fi

hold_pid1() {
  while :; do
    sleep 3600
  done
}

wait_for_start() {
  started_backend=$1
  carriage_return=$(printf '\r')
  while :; do
    printf 'industrial-tiered> '
    input_line=
    read_status=0
    IFS= read -r input_line || read_status=$?
    if [ "$read_status" -ne 0 ] && [ -z "$input_line" ]; then
      printf '\nINDUSTRIAL_TIERED_FAIL role=linux backend=%s reason=stdin-closed\n' \
        "$started_backend"
      hold_pid1
    fi
    case "$input_line" in
      *"$carriage_return"*)
        input_line=${input_line%%"$carriage_return"*}
        ;;
    esac
    if [ "$input_line" = "start" ]; then
      printf '\n'
      return 0
    fi
    printf '\n'
  done
}

case "$backend" in
  kvm|axvisor)
    ;;
  *)
    printf '\nINDUSTRIAL_TIERED_FAIL role=linux backend=%s reason=invalid-backend\n' \
      "${backend:-missing}"
    hold_pid1
    ;;
esac

cd / || {
  printf '\nINDUSTRIAL_TIERED_FAIL role=linux backend=%s reason=working-directory-missing\n' \
    "$backend"
  hold_pid1
}

binary=./build/plc_main
if [ ! -x "$binary" ]; then
  printf '\nINDUSTRIAL_TIERED_FAIL role=linux backend=%s reason=binary-missing\n' \
    "$backend"
  hold_pid1
fi

log_receiver=/bin/log_receiver
if [ ! -x "$log_receiver" ]; then
  printf '\nINDUSTRIAL_TIERED_FAIL role=linux backend=%s reason=log-receiver-missing\n' \
    "$backend"
  hold_pid1
fi

if command -v mkdir >/dev/null 2>&1; then
  mkdir -p /run/runtime 2>/dev/null || true
fi

export INDUSTRIAL_TIERED_BACKEND="$backend"
if [ "$backend" = "axvisor" ]; then
  wait_for_start "$backend"
fi
"$log_receiver"
receiver_status=$?
if [ "$receiver_status" -ne 0 ]; then
  printf '\nINDUSTRIAL_TIERED_FAIL role=linux backend=%s reason=log-receiver-exit status=%s\n' \
    "$backend" "$receiver_status"
  hold_pid1
fi
"$binary" --print-logs
status=$?
if [ "$status" -ne 0 ]; then
  printf '\nINDUSTRIAL_TIERED_FAIL role=linux backend=%s reason=main-exit status=%s\n' \
    "$backend" "$status"
  hold_pid1
fi

# Let the serial console drain the final output before poweroff on both backends.
sleep 2

if command -v poweroff >/dev/null 2>&1; then
  poweroff -f >/dev/null 2>&1 || true
fi
hold_pid1
