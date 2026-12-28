#!/usr/bin/env python3
"""Protocol-compatible fake guest used by the host harness decision tests."""

from __future__ import annotations

import sys
import time


def expected_sums(seq: int, work_bytes: int, passes: int) -> tuple[int, int]:
    cycles, remainder = divmod(work_bytes, 256)
    low = seq & 0xFF
    high = (seq >> 8) & 0xFF
    values = [((((index * 31) & 0xFF) + low) & 0xFF) ^ high for index in range(256)]
    cycle_sum = sum(value * (index + 1) for index, value in enumerate(values))
    cycle_flipped = sum(
        (value ^ 0xA5) * (index + 1) for index, value in enumerate(values)
    )
    remainder_sum = sum(values[index] * (index + 1) for index in range(remainder))
    remainder_flipped = sum(
        (values[index] ^ 0xA5) * (index + 1) for index in range(remainder)
    )
    total = cycles * cycle_sum + remainder_sum
    total_flipped = cycles * cycle_flipped + remainder_flipped
    return total * passes, total_flipped * passes


def main() -> None:
    work_bytes = int(sys.argv[1])
    passes = int(sys.argv[2])
    mode = sys.argv[3] if len(sys.argv) > 3 else "normal"
    output = sys.stdout
    if mode == "no-ready":
        time.sleep(30.0)
        return
    output.write(f"RMEM READY 1 {work_bytes} {passes}\n")
    output.flush()
    if mode == "exit-early":
        time.sleep(0.05)
        return
    completed = 0
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if line == "QUIT":
            count = completed
            if mode == "bye-count":
                count = max(0, completed - 1)
            output.write(f"RMEM BYE {count}\n")
            output.flush()
            time.sleep(30.0)
            return
        if not line.startswith("REQ "):
            continue
        seq = int(line[4:])
        if mode in ("no-ack", "missing-ack"):
            continue
        sum_a, sum_b = expected_sums(seq, work_bytes, passes)
        if mode == "legacy-constant":
            sum_a, sum_b = 267386880, 267386880
        if mode == "missing-xor":
            sum_b = sum_a
        if mode == "wrong-digest" and seq == 2:
            sum_a += 1
        if mode == "extra-ack" and seq == 1:
            output.write(f"RMEM ACK {seq} {sum_a} {sum_b}\n")
        output.write(f"RMEM ACK {seq} {sum_a} {sum_b}\n")
        output.flush()
        completed += 1
    time.sleep(30.0)


if __name__ == "__main__":
    main()
