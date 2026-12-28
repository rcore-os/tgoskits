"""Minimal bounded RFC 6455 transport shared by the real QEMU probes."""

import base64
import json
import os
import socket
import struct
import time
import urllib.parse


class WebSocket:
    def __init__(self, stream, buffered):
        self.stream = stream
        self.buffered = buffered

    def recv_exact(self, length, deadline=None):
        timeout = self.stream.gettimeout()
        try:
            while len(self.buffered) < length:
                if deadline is not None:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError("WebSocket frame deadline expired")
                    self.stream.settimeout(remaining if timeout is None else min(timeout, remaining))
                try:
                    chunk = self.stream.recv(length - len(self.buffered))
                except TimeoutError as error:
                    raise TimeoutError("WebSocket frame read timed out: %s" % error) from error
                if not chunk:
                    raise AssertionError("WebSocket closed while receiving a frame")
                self.buffered += chunk
        finally:
            if deadline is not None:
                self.stream.settimeout(timeout)
        output = self.buffered[:length]
        self.buffered = self.buffered[length:]
        return output

    def recv_frame(self, deadline=None):
        consumed = []

        def take(length):
            chunk = self.recv_exact(length, deadline)
            consumed.append(chunk)
            return chunk

        try:
            first, second = take(2)
            opcode = first & 0x0F
            length = second & 0x7F
            if length == 126:
                length = struct.unpack("!H", take(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", take(8))[0]
            mask = take(4) if second & 0x80 else None
            payload = take(length)
            if mask is not None:
                payload = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
            return opcode, payload
        except TimeoutError:
            # Resume a partially read frame after a short notification window.
            self.buffered = b"".join(consumed) + self.buffered
            raise

    def send_binary(self, payload):
        mask = os.urandom(4)
        length = len(payload)
        if length < 126:
            header = bytes([0x82, 0x80 | length])
        elif length <= 0xFFFF:
            header = bytes([0x82, 0x80 | 126]) + struct.pack("!H", length)
        else:
            header = bytes([0x82, 0x80 | 127]) + struct.pack("!Q", length)
        masked = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
        self.stream.sendall(header + mask + masked)

    def close(self):
        self.stream.close()


def open_websocket(base, path, timeout, origin=None):
    """Return the socket and raw response head, even for 403/404/409."""
    parsed = urllib.parse.urlsplit(base)
    host, port = parsed.hostname, parsed.port or 80
    key = base64.b64encode(os.urandom(16)).decode("ascii")
    stream = socket.create_connection((host, port), timeout=timeout)
    try:
        stream.settimeout(timeout)
        deadline = time.monotonic() + timeout
        request = (
            "GET %s HTTP/1.1\r\nHost: %s:%d\r\nOrigin: %s\r\n"
            "Upgrade: websocket\r\nConnection: Upgrade\r\n"
            "Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: %s\r\n\r\n"
        ) % (path, host, port, base if origin is None else origin, key)
        stream.sendall(request.encode("ascii"))
        response = b""
        while b"\r\n\r\n" not in response:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("WebSocket upgrade deadline expired")
            stream.settimeout(remaining)
            chunk = stream.recv(4096)
            if not chunk:
                raise AssertionError("HTTP server closed during WebSocket upgrade")
            response += chunk
        head, buffered = response.split(b"\r\n\r\n", 1)
        stream.settimeout(timeout)
        return WebSocket(stream, buffered), head + b"\r\n\r\n"
    except BaseException:
        stream.close()
        raise


def expect_upgrade(base, path, expected, timeout, origin=None):
    websocket, response = open_websocket(base, path, timeout, origin)
    if response.split(b" ", 2)[:2] != [b"HTTP/1.1", str(expected).encode("ascii")]:
        websocket.close()
        raise AssertionError("%s upgrade returned %r" % (path, response))
    return websocket


def receive_text(websocket, deadline):
    """Read one JSON event under an absolute deadline, retaining partial bytes."""
    while time.monotonic() < deadline:
        opcode, payload = websocket.recv_frame(deadline)
        if opcode in (1, 2):
            return json.loads(payload.decode("utf-8"))
        if opcode == 8:
            raise AssertionError("the event socket closed before the frame arrived")
        raise AssertionError("event socket sent unexpected opcode %d" % opcode)
    raise TimeoutError("WebSocket frame deadline expired")
