#!/bin/sh
set -eu

tty=/dev/ttyS0
stage=setup
saved=
cleanup() {
    status=$?
    if [ -n "$saved" ]; then
        stty -F "$tty" "$saved" || status=1
    fi
    if [ "$status" -ne 0 ]; then
        printf '\nSTARRY_UART_IRQ_FAILED: %s\n' "$stage"
    fi
    exit "$status"
}
trap cleanup EXIT
stage="checking the adopted console speed"
speed=$(stty -F "$tty" speed)
[ "$speed" = 115200 ] || {
    printf 'Expected firmware baud rate 115200, got %s\n' "$speed"
    exit 1
}
stage=setup
saved=$(stty -F "$tty" -g)
[ "$(cat /sys/devices/system/cpu/online)" = 0-3 ]

timer_irq_count() {
    awk '$1 == "0:" && $2 ~ /^[0-9]+$/ { print $2; exit }' /proc/interrupts
}

uart_rx_irq_count() {
    awk '$1 == "ttyS0" && $3 ~ /^[0-9]+$/ { print $3; exit }' /sys/kernel/debug/serial_irq
}

stage="checking that UART callbacks are separate from /proc/interrupts"
if grep -q '^UART-ttyS' /proc/interrupts; then
    exit 1
fi

timer_before=$(timer_irq_count)
test -n "$timer_before"
stty -F "$tty" -icanon -echo min 1 time 0
exec 3<"$tty"

burst="0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ-\
9876543210zyxwvutsrqponmlkjihgfedcbaZYXWVUTSRQPONMLKJIHGFEDCBA-\
a0b1c2d3e4f5g6h7i8j9kAlBmCnDoEpFqGrHsItJuKvLwMxNyOzPQRSTUVWXY"
round=0
for expected in K m7 R x2 "$burst"; do
    round=$((round + 1))
    stage="round $round waiting for the reader"
    (
        IFS= read -r input <&3
        test "$input" = "$expected"
    ) &
    reader=$!
    # Starry reports a parked or blocked thread as "S (sleeping)". This
    # reader does no other blocking work before the read on an empty tty.
    for attempt in $(seq 1 100); do
        if grep -q '^State:[[:space:]]*S ' "/proc/$reader/status"; then
            break
        fi
        [ "$attempt" -lt 100 ]
        sleep 0.01
    done
    stage="round $round checking the UART IRQ count before input"
    uart_before=$(uart_rx_irq_count)
    test -n "$uart_before"
    printf '\nSTARRY_UART_IRQ_READY_%s\n' "$round"
    stage="round $round checking the bytes"
    wait "$reader"
    stage="round $round checking the UART IRQ count after input"
    uart_after=$(uart_rx_irq_count)
    [ "$uart_after" -gt "$uart_before" ]
    printf 'STARRY_UART_IRQ_DELIVERED_%s: %s -> %s\n' "$round" "$uart_before" "$uart_after"
done

stage="checking timer IRQ progress"
timer_after=$(timer_irq_count)
[ "$timer_after" -gt "$timer_before" ]
printf '\nSTARRY_UART_IRQ_TIMER_ADVANCED: %s -> %s\n' "$timer_before" "$timer_after"

stage="restoring tty settings"
stty -F "$tty" "$saved"
trap - EXIT
printf '\nSTARRY_UART_IRQ_PASSED\n'
