#!/usr/bin/env python3
"""t26: socket module basics (Python3.12 stdlib, kernel-facing).

Covers TCP loopback streams (bind/listen/connect/send/recv/shutdown),
UDP datagrams, AF_UNIX socketpairs, SO_REUSEADDR get/set and receive
timeouts. Any family or feature the kernel does not provide is reported
as FAIL (never as a pass), so the script is honest both on the Linux
host and inside StarryOS.

Exit code: 0 iff every check passed.
"""

import errno
import socket
import sys
import time

FAILS = []


def ok(cond, name):
    if cond:
        print("  ok   %s" % name)
    else:
        print("  FAIL %s" % name)
        FAILS.append(name)


def missing(reason):
    print("  FAIL %s (capability missing)"% reason)
    FAILS.append("%s (capability missing)"% reason)


def check_basic_options():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        ok(s.getsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR) == 1,
           "SO_REUSEADDR set and read back")
        s.settimeout(1.5)
        ok(s.gettimeout() == 1.5, "socket timeout roundtrip")
        ok(s.fileno() >= 0, "socket exposes a descriptor")
    finally:
        s.close()


def _recv_exact(sock, size):
    """Collect exactly size bytes unless EOF or the socket deadline fires."""
    buf = b""
    while len(buf) < size:
        chunk = sock.recv(size - len(buf))
        if not chunk:
            break
        buf += chunk
    return buf


def check_tcp_loopback():
    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        try:
            server.bind(("127.0.0.1", 0))
        except OSError as e:
            if e.errno in (errno.EADDRNOTAVAIL, errno.EADDRINUSE,
                           errno.ENETUNREACH, errno.EAFNOSUPPORT):
                missing("loopback bind unavailable (%s)" % e)
                return
            raise
        ok(True, "TCP server bound to loopback ephemeral port")
        port = server.getsockname()[1]
        ok(isinstance(port, int) and port > 0,
           "getsockname reports the assigned port")

        server.listen(1)
        ok(True, "listen succeeded")
        # Bound accept() so a lost handshake cannot hang the suite.
        server.settimeout(3)

        client = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            client.settimeout(3)
            client.connect(("127.0.0.1", port))
            ok(True, "client connected to the loopback server")
            conn, addr = server.accept()
            try:
                # Bound every server-side recv: a missing FIN must surface
                # as a timeout here, not as an app-level watchdog kill.
                conn.settimeout(3)
                ok(addr[0] == "127.0.0.1", "accept reports the peer address")
                client.sendall(b"ping")
                data = _recv_exact(conn, 4)
                ok(data == b"ping", "stream data survived the roundtrip")
                conn.sendall(b"pong")
                ok(_recv_exact(client, 4) == b"pong",
                   "reverse direction works")

                # Negative probe: with the write end still open no EOF may
                # arrive; the bounded recv must fail by deadline instead.
                # Time it like the accept check so an immediate timeout
                # cannot masquerade as a real wait.
                conn.settimeout(0.4)
                started = time.monotonic()
                try:
                    conn.recv(16)
                    ok(False, "half-open connection times out instead of EOF")
                except socket.timeout:
                    elapsed = time.monotonic() - started
                    ok(0.3 <= elapsed <= 3.0,
                       "half-open connection times out instead of EOF "
                       "(elapsed %.2fs)" % elapsed)
                finally:
                    # Restore the generous deadline for the FIN check below.
                    conn.settimeout(3)

                client.shutdown(socket.SHUT_WR)
                try:
                    eof = conn.recv(16)
                    ok(eof == b"",
                       "shutdown(SHUT_WR) surfaces as EOF to the peer")
                except socket.timeout:
                    ok(False,
                       "EOF after shutdown(SHUT_WR) (FIN not delivered)")
            finally:
                conn.close()
        finally:
            client.close()
    finally:
        server.close()


def check_udp():
    rx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        try:
            rx.bind(("127.0.0.1", 0))
        except OSError as e:
            if e.errno in (errno.EADDRNOTAVAIL, errno.ENETUNREACH,
                           errno.EAFNOSUPPORT):
                missing("loopback UDP bind unavailable (%s)" % e)
                return
            raise
        port = rx.getsockname()[1]
        rx.settimeout(3)
        tx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            tx.settimeout(3)
            tx.sendto(b"dgram", ("127.0.0.1", port))
            data, addr = rx.recvfrom(32)
            ok(data == b"dgram", "datagram payload survived")
            ok(addr[0] == "127.0.0.1", "datagram source address reported")
        finally:
            tx.close()
    finally:
        rx.close()


def check_socketpair():
    try:
        a, b = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    except (OSError, AttributeError, ValueError) as e:
        missing("AF_UNIX socketpair unavailable (%s)" % e)
        return
    try:
        a.settimeout(3)
        b.settimeout(3)
        a.sendall(b"unix")
        ok(_recv_exact(b, 4) == b"unix", "socketpair carries data both ways")
        b.sendall(b"pair")
        ok(_recv_exact(a, 4) == b"pair", "socketpair reverse direction works")
    finally:
        a.close()
        b.close()


def check_recv_timeout():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        try:
            s.bind(("127.0.0.1", 0))
            s.listen(1)
        except OSError as e:
            if e.errno in (errno.EADDRNOTAVAIL, errno.ENETUNREACH,
                           errno.EAFNOSUPPORT):
                missing("loopback unavailable for timeout test (%s)" % e)
                return
            raise
        deadline = 0.4
        s.settimeout(deadline)
        started = time.monotonic()
        try:
            s.accept()
            ok(False, "accept on a listening socket with no peer times out")
        except socket.timeout:
            elapsed = time.monotonic() - started
            # Only Python's timeout contract counts: the deadline must fire
            # late but within a generous upper bound. A raw EAGAIN is a
            # kernel gap, never a pass.
            ok(0.3 <= elapsed <= 3.0,
               "accept times out by the deadline (elapsed %.2fs)" % elapsed)
        except OSError as e:
            ok(False,
               "accept raised %s instead of socket.timeout (capability gap)"
               % e)
    finally:
        s.close()


def main():
    check_basic_options()
    check_tcp_loopback()
    check_udp()
    check_socketpair()
    check_recv_timeout()

    if FAILS:
        print("T26: %d FAILED" % len(FAILS))
        return 1
    print("T26_OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
