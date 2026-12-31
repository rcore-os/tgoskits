# SPDX-License-Identifier: MIT
"""Check UDP flow steering and dual-stack TCP uploads in a private TAP network."""

import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import re
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile


VECTORS = {"msix": 10, "shared": 2, "intx": 0}


def capture(command, echo, listener):
    log = bytearray()
    next_seq = {}
    expected = b"".join(struct.pack("!I", i) for i in range(1 << 18))
    uploaded = 0
    stream = None
    peers = ["::ffff:10.0.2.15", "fd73:6773::15"]
    with subprocess.Popen(
        command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True
    ) as child, ExitStack() as clients:
        try:
            while True:
                readers = [child.stdout, echo, listener]
                if stream is not None:
                    readers.append(stream)
                ready, _, _ = select.select(readers, [], [])
                if listener in ready:
                    if stream is not None or not peers:
                        raise ValueError("unexpected TCP connection")
                    stream, peer = listener.accept()
                    clients.enter_context(stream)
                    if peer[0] != peers[0]:
                        raise ValueError(f"unexpected TCP peer {peer}")
                    uploaded = 0
                if stream in ready:
                    data = stream.recv(65536)
                    if data:
                        if data != expected[uploaded : uploaded + len(data)]:
                            raise ValueError(f"incorrect TCP data near offset {uploaded}")
                        uploaded += len(data)
                    else:
                        if uploaded != len(expected):
                            raise ValueError(f"short TCP upload {uploaded}")
                        stream.sendall(b"K")
                        stream.close()
                        stream = None
                        peers.pop(0)
                if echo in ready:
                    packet, peer = echo.recvfrom(65)
                    if len(packet) != 64 or peer[0] != "10.0.2.15":
                        raise ValueError(f"unexpected datagram from {peer}")
                    flow, seq = struct.unpack_from("!II", packet)
                    if flow >= 32 or seq != next_seq.get((flow, peer), 0):
                        raise ValueError(f"unexpected flow or sequence {flow}/{seq} from {peer}")
                    next_seq[flow, peer] = seq + 1
                    echo.sendto(packet, peer)
                if child.stdout in ready:
                    chunk = os.read(child.stdout.fileno(), 65536)
                    if not chunk:
                        break
                    log.extend(chunk)
                    sys.stdout.buffer.write(chunk)
                    sys.stdout.buffer.flush()
            if child.wait():
                raise RuntimeError(
                    f"xtask failed with status {child.returncode}, "
                    f"UDP flows={len(next_seq)} exchanges={sum(next_seq.values())}, "
                    f"TCP confirmed={2 - len(peers)} uploaded={uploaded}"
                )
        finally:
            if child.poll() is None:
                os.killpg(child.pid, signal.SIGTERM)
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)
    if peers:
        raise ValueError(f"missing TCP confirmation from {peers[0]} after {uploaded} bytes")
    if (
        {flow for flow, _ in next_seq} != set(range(32))
        or len({peer for _, peer in next_seq}) != 32
        or len(next_seq) != 32
        or set(next_seq.values()) != {200}
    ):
        raise ValueError(f"incomplete exchanges {next_seq}")
    return log.decode(errors="replace").splitlines()


def snapshot(lines, marker):
    rows = {}
    start = lines.index(marker)
    header = None
    for line in lines[start + 1:]:
        if line.startswith("NET_MQ_"):
            break
        fields = line.split()
        if fields[:2] == ["#", "discovery_order"]:
            header = fields[1:]
        elif header and fields and fields[0].isdigit():
            record = dict(zip(header, fields, strict=True))
            if record["interface"] != "eth0":
                continue
            group = int(record["group"])
            if group in rows:
                raise ValueError(f"duplicate queue group {group}")
            rows[group] = record
    if sorted(rows) != [0, 1, 2, 3]:
        raise ValueError(f"unexpected queue groups {rows.keys()}")
    return rows


def verify(lines, mode):
    routes = re.findall(
        r"virtio-net PCI mode=(\w+) pairs=(\d+) sources=(\d+)", "\n".join(lines)
    )
    if routes != [(mode, "4", "4" if mode == "msix" else "1")]:
        raise ValueError(f"expected {mode} routing, observed {routes}")
    before = snapshot(lines, "NET_MQ_BEFORE")
    udp = snapshot(lines, "NET_MQ_UDP")
    tcp4 = snapshot(lines, "NET_MQ_TCP4")
    after = snapshot(lines, "NET_MQ_AFTER")
    tso4 = tso6 = 0
    owners = set()
    for group, row in udp.items():
        old = before[group]
        owner = row["owner_cpu"]
        owners.add(int(owner))
        for sample in (row, tcp4[group], after[group]):
            if old["discovery_order"] != sample["discovery_order"] or any(
                sample[key] != old["owner_cpu"]
                for key in ("owner_cpu", "last_irq_cpu", "last_poll_cpu")
            ):
                raise ValueError(f"unexpected affinity {old} -> {sample}")
        delta = {
            key: int(row[key]) - int(old[key])
            for key in ("rx_packets", "tx_submitted", "irq", "tx_checksum")
        }
        if min(delta.values()) <= 0:
            raise ValueError(f"inactive group {group} {delta}")
        last = after[group]
        for key in ("irq_to_poll_remote_wake", "rx_drops", "rx_checksum_failed"):
            if int(last[key]) != int(old[key]):
                raise ValueError(f"unexpected {key} on group {group}")
        tso4 += int(tcp4[group]["tx_tso"]) - int(row["tx_tso"])
        tso6 += int(last["tx_tso"]) - int(tcp4[group]["tx_tso"])
        print(f"group {group}, cpu {owner}, changes {delta}")
    if not owners <= set(range(4)) or len(owners) != (4 if mode == "msix" else 1):
        raise ValueError(f"unexpected CPU distribution for {mode} {owners}")
    if min(tso4, tso6) <= 0:
        raise ValueError(f"missing TCP segmentation requests: IPv4 {tso4}, IPv6 {tso6}")
    print(
        f"NET_MQ_VERIFIED mode={mode} flows=32 exchanges=6400 "
        f"tcp4_bytes=1048576 tcp6_bytes=1048576 tx_tso4={tso4} tx_tso6={tso6}"
    )


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("mode", choices=VECTORS)
    args = cli.parse_args()
    source = Path(__file__).with_name("qemu-x86_64-msix.toml").read_text()
    with (
        tempfile.TemporaryDirectory() as tmp,
        socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as echo,
        socket.create_server(("::", 55000), family=socket.AF_INET6, dualstack_ipv6=True) as listener,
    ):
        config = Path(tmp) / f"qemu-x86_64-{args.mode}.toml"
        config.write_text(source.replace("vectors=10", f"vectors={VECTORS[args.mode]}"))
        echo.bind(("10.0.2.2", 55000))
        command = [
            "cargo", "xtask", "starry", "app", "qemu", "-t", "benchmark/qemu/virtio-net-mq",
            "--arch", "x86_64", "--qemu-config", str(config),
        ]
        verify(capture(command, echo, listener), args.mode)


if __name__ == "__main__":
    main()
