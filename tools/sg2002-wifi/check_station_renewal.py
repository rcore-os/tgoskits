"""Verify one uninterrupted AX210 DHCP renewal during station_idle.sh sampling."""

import argparse
import re
from ipaddress import IPv4Address, IPv4Interface
from pathlib import Path


RTT = r"\d+(?:\.\d+)?"


def events(lines):
    for raw in lines:
        line = re.sub(r"\x1b\[[0-9;]*m", "", raw).strip()
        if re.match(r"^(?:SE_TEST_FAILED|\w+_FAILED|WLAN_PATH_CHANGED|RECONNECT|REJOIN_|IDLE_MISSED)", line):
            raise ValueError(f"unexpected {line.split()[0]}")
        if any(marker in line for marker in (
            "Wi-Fi reconnect attempt", "AX210 station link loss:", "AX210 TX completion timeout"
        )):
            raise ValueError("connection interrupted")
        if "AX210 station associated channel=" in line:
            yield "associated"
        elif "wlan0: DHCP " in line:
            event = line.split("wlan0: DHCP ", 1)[1]
            if not event.startswith("DNS "):
                yield event
        elif "AX210 station counters:" in line:
            for name in ("tx_pending", "tx_amsdu_pending"):
                if re.findall(rf"\b{name}: (\d+)(?=[, ])", line) != ["0"]:
                    raise ValueError("missing or nonempty TX queue")
            yield "drained"
        elif line.startswith(("SAMPLE ", "WLAN_GATEWAY ", "WLAN_ADDRESS ", "3 packets transmitted,",
                              "IDLE_START ", "IDLE_SAMPLE ", "IDLE_RESULT ", "IDLE_RTT_MS ",
                              "DISCONNECT_VERIFIED", "SE_BOARD_OK", "SE_RENEW_OK")):
            yield line


def check(lines, rounds, seconds):
    rows = events(lines)

    def expect(pattern):
        match = re.fullmatch(pattern, next(rows, ""))
        if not match:
            raise ValueError(f"expected {pattern}")
        return match

    expect("SAMPLE initial")
    expect("associated")
    expect("enabled")
    offered = expect(r"offered address ([0-9.]+) from [0-9.]+")[1]
    address = IPv4Interface(expect(r"acquired address ([0-9.]+/[0-9]+)")[1])
    router = IPv4Address(expect(r"router ([0-9.]+)")[1])
    if (address.ip != IPv4Address(offered) or router not in address.network or router == address.ip
            or any(ip.is_loopback or not 1 <= ip.packed[0] < 224 for ip in (router, address.ip))
            or (address.network.prefixlen < 31 and any(
                ip in (address.network.network_address, address.network.broadcast_address)
                for ip in (router, address.ip)
            ))):
        raise ValueError("invalid initial DHCP path")
    expect(f"WLAN_GATEWAY {re.escape(str(router))}")
    expect(f"WLAN_ADDRESS {re.escape(str(address))}")
    expect(r"3 packets transmitted, 3 (?:packets )?received, 0% packet loss")
    expect("SAMPLE connected")
    expect(rf"IDLE_START rounds={rounds} idle_s={seconds} baseline_ms={RTT}")
    renewing = False
    renewed_at = None
    for index in range(1, rounds + 1):
        row = next(rows, "")
        if row == "Renewing":
            if renewing or renewed_at is not None:
                raise ValueError("multiple renewal cycles")
            renewing = True
            row = next(rows, "")
        # A gateway sample may finish while the DHCP request is in flight.
        if renewing and row == f"acquired address {address}":
            expect(f"router {re.escape(str(router))}")
            renewing = False
            renewed_at = index
            row = next(rows, "")
        if not re.fullmatch(rf"IDLE_SAMPLE round={index} first_ms={RTT}", row):
            raise ValueError(f"missing or interrupted sample {index}")
    # The first reply after ACK might have already been in flight.
    if renewed_at is None or renewed_at >= rounds:
        raise ValueError("no complete gateway probe after renewal")
    expect(f"IDLE_RESULT received={rounds} requested={rounds}")
    expect(rf"IDLE_RTT_MS min={RTT} p50={RTT} p95={RTT} max={RTT}")
    expect("drained")
    expect("DISCONNECT_VERIFIED")
    expect("SAMPLE idle")
    expect("SE_(?:RENEW|BOARD)_OK")
    if next(rows, None) is not None:
        raise ValueError("additional station events")
    return renewed_at


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rounds", type=int)
    parser.add_argument("seconds", type=int)
    parser.add_argument("log", type=Path)
    args = parser.parse_args()
    if not 2 <= args.rounds <= 100 or not 1 <= args.seconds <= 600:
        parser.error("expected 2 to 100 samples and 1 to 600 seconds per interval")
    try:
        with args.log.open(errors="replace") as stream:
            first = check(stream, args.rounds, args.seconds)
    except ValueError as error:
        raise SystemExit(f"RENEW_CHECK_FAILED {error}") from None
    print(f"RENEW_CHECK samples={args.rounds} ack_before_sample={first} post_ack_probes={args.rounds - first}")
