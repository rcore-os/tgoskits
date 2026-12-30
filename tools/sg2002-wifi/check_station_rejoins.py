"""Verify a single AX210 manual reconnect run from a board serial log."""

import argparse
import re
from ipaddress import IPv4Address, IPv4Interface
from pathlib import Path


def events(lines, recovery=False):
    for raw in lines:
        line = re.sub(r"\x1b\[[0-9;]*m", "", raw).strip()
        if recovery and line.startswith(("STALL_", "PAIR_")):
            yield line
            continue
        if re.match(r"^(?:SE_TEST_FAILED|\w+_FAILED|PAIR_ABORT|DHCP_MISSING|AUTO_RECOVERY_OK)\b", line):
            raise ValueError(f"unexpected {line.split()[0]}")
        if "AX210 station counters:" in line:
            if not re.search(r"AX210 station counters: StationStats \{ .+ \}$", line):
                raise ValueError("incomplete station counters")
            pending = re.findall(r"\btx_pending: ([^, ]+)", line)
            aggregates = re.findall(r"\btx_amsdu_pending: ([^, ]+)", line)
            if pending != ["0"] or aggregates != ["0"]:
                raise ValueError("missing, incomplete or nonempty TX queue")
            yield line
        elif re.match(r"^\d+ packets transmitted,", line) and "duplicate" in line:
            raise ValueError("duplicate ping reply")
        elif re.match(r"^(?:SAMPLE |MemFree:|WLAN_GATEWAY|WLAN_ADDRESS|RECONNECT|REJOIN_|"
                      r"LARGE_PING|LOAD_SUMMARY|1501 packets transmitted,|"
                      r"DISCONNECT_|3 packets transmitted,|SE_(?:POWER|LONG|RECOVERY|REJOIN)_OK)", line):
            yield line


def check(lines, rounds, blocks=0, recovery_pairs=0):
    rows = events(lines, recovery=bool(recovery_pairs))

    def expect(pattern):
        match = re.fullmatch(pattern, next(rows, ""))
        if not match:
            raise ValueError(f"round {turn} expected {pattern}")
        return match

    def sample(name):
        expect(f"SAMPLE {name}")
        return int(expect(r"MemFree:\s+(\d+) kB")[1])

    def gateway_check():
        gateway = IPv4Address(expect(r"WLAN_GATEWAY ([0-9.]+)")[1])
        address = IPv4Interface(expect(r"WLAN_ADDRESS ([0-9.]+/[0-9]+)")[1])
        network = address.network
        if (
            gateway == address.ip
            or gateway not in network
            or (network.prefixlen < 31 and any(
                ip in (network.network_address, network.broadcast_address) for ip in (gateway, address.ip)
            ))
            or any(ip.is_loopback or not 1 <= ip.packed[0] < 224 for ip in (gateway, address.ip))
        ):
            raise ValueError(f"round {turn} invalid station path")
        expect(r"3 packets transmitted, 3 (?:packets )?received, 0% packet loss")

    def disconnect():
        counters = expect(r".*AX210 station counters: StationStats .*")[0]
        return counters, expect("DISCONNECT_VERIFIED")[0]

    # The fault-injection association owns its own queue and cleanup.
    # Never skip to a success marker after an arbitrary failure.
    turn = 0
    if recovery_pairs:
        expect("STALL_READY")
        sample("initial")
        gateway_check()
        sample("connected")
        expect("PAIR_ROUND 1")
        expect("STALL_ENTER")
        status = expect("PAIR_ABORT round=1 status=(124|143)")[1]
        disconnect()
        # Earlier station_stress.sh releases mapped both aborts to exit 1.
        duration = int(expect(rf"STALL_DURATION (\d+) EXIT (?:1|{status})")[1])
        if not 44 <= duration < 90:
            raise ValueError("outside the 45s watchdog window")
        expect("STALL_CLEAN")

    idle = []
    paired = []
    total = 0
    for turn in range(rounds + 1):
        if turn == 0:
            sample("initial")
        else:
            expect(f"RECONNECT {turn}")
        gateway_check()
        if turn == 0:
            sample("connected")
            if recovery_pairs:
                while True:
                    line = expect(r"PAIR_(?:ROUND|PROGRESS|QUEUE|LOSS|ECHO|SUMMARY) .+")[0]
                    paired.append(line)
                    if line.startswith("PAIR_SUMMARY "):
                        break
            for block in range(1, blocks + 1):
                expect(f"LARGE_PING {block}")
                received = int(expect(
                    r"1501 packets transmitted, (\d+) (?:packets )?received, [01]% packet loss"
                )[1])
                if not 1486 <= received <= 1501:
                    raise ValueError(f"block {block} received {received}/1501")
                total += received
                sample(f"load-{block}")
            if blocks:
                expect(f"LOAD_SUMMARY received={total} sent={1501 * blocks}")
        else:
            expect("REJOIN_OK")
        drained = disconnect()
        if turn == 0 and recovery_pairs:
            paired.extend(drained)
        if turn % 10 == 0:
            idle.append(sample(f"idle-{turn}" if turn else "idle"))
    expect("SE_RECOVERY_OK" if recovery_pairs else "SE_(?:POWER|LONG|RECOVERY|REJOIN)_OK")
    if next(rows, None) is not None:
        raise ValueError("extra events after completion")
    if recovery_pairs:
        from check_station_pairs import check as check_pairs

        # The first gateway check and all large pings share the paired
        # load's counters. The watchdog and each rejoin have separate queues.
        check_pairs(paired, recovery_pairs, aggregate=True, min_mcs7=1, require_trace=True,
                    confirmed_pings=3 + total)
    return idle


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rounds", type=int)
    parser.add_argument("log", type=Path)
    parser.add_argument("--blocks", type=int, default=0,
                        help="expected five-minute load samples before the first disconnect")
    parser.add_argument("--recovery-pairs", type=int, metavar="N",
                        help="verify an intentional timeout, cleanup and N traced HT20 aggregate rounds before reconnects")
    args = parser.parse_args()
    if not 1 <= args.rounds <= 1000:
        parser.error("expected 1 to 1000 reconnects")
    if not 0 <= args.blocks <= 12:
        parser.error("expected 0 to 12 load blocks")
    if args.recovery_pairs is not None and not 1 <= args.recovery_pairs <= 120:
        parser.error("expected 1 to 120 recovery rounds")
    try:
        with args.log.open(errors="replace") as stream:
            memory = check(stream, args.rounds, args.blocks, args.recovery_pairs or 0)
    except ValueError as error:
        raise SystemExit(f"REJOIN_CHECK_FAILED {error}") from None
    if args.recovery_pairs:
        print(f"STALL_CHECK cleanup=verified recovery_pairs={args.recovery_pairs}")
    print(f"REJOIN_CHECK rounds={args.rounds} replies={3 * (args.rounds + 1)} "
          f"disconnects={args.rounds + 1} last_idle_round={args.rounds // 10 * 10} "
          f"idle_kib={','.join(map(str, memory))} delta_kib={memory[-1] - memory[0]}")
