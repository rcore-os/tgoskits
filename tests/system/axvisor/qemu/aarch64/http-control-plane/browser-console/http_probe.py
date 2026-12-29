#!/usr/bin/env python3
"""Validate the minimal Axvisor browser console through QEMU hostfwd."""

import json
import os
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "common"))
from http_client import HttpClient
import websocket_client
import web_contract

BASE = os.environ.get("AXVISOR_HTTP_BASE", "http://127.0.0.1:8080").rstrip("/")
CONNECT_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_CONNECT_TIMEOUT", "120"))
REQUEST_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_REQUEST_TIMEOUT", "5"))
POLL_INTERVAL = 0.05
BURST_CHARACTER_COUNT = 96
BURST_CHARACTER_INTERVAL = 0.001
BURST_FRAME_LIMIT = 24


HTTP = HttpClient(BASE, REQUEST_TIMEOUT)

def get(path):
    status, _, body = HTTP.raw("GET", path)
    return status, body


def expect_status(label, actual, expected):
    if actual != expected:
        raise AssertionError("%s returned %d, expected %d" % (label, actual, expected))
    print("  browser console probe: %s -> %d" % (label, actual))


def poll_ready():
    HTTP.poll_ready("/api/consoles", CONNECT_TIMEOUT, POLL_INTERVAL)
    print("  browser console probe: guest HTTP server reachable")





def open_websocket(path, origin=None):
    return websocket_client.open_websocket(BASE, path, REQUEST_TIMEOUT, origin)


def expect_upgrade(path, expected, origin=None):
    return websocket_client.expect_upgrade(BASE, path, expected, REQUEST_TIMEOUT, origin)


def receive_until(websocket, marker):
    output = b""
    deadline = time.monotonic() + REQUEST_TIMEOUT
    while marker not in output:
        if time.monotonic() >= deadline:
            raise AssertionError("WebSocket output did not contain %r" % marker)
        opcode, payload = websocket.recv_frame(deadline)
        if opcode in (1, 2):
            output += payload
        elif opcode == 8:
            raise AssertionError("WebSocket closed before output marker %r" % marker)
    return output


def receive_until_counting_frames(websocket, marker):
    output = b""
    frames = 0
    deadline = time.monotonic() + REQUEST_TIMEOUT
    while marker not in output:
        if time.monotonic() >= deadline:
            raise AssertionError("WebSocket output did not contain %r" % marker)
        opcode, payload = websocket.recv_frame(deadline)
        if opcode in (1, 2):
            output += payload
            frames += 1
        elif opcode == 8:
            raise AssertionError("WebSocket closed before output marker %r" % marker)
    return output, frames


def check_gateway():
    """The console gateway of a build without the embedded dashboard.

    This case builds the unified `web` feature without `web-ui`: it is the
    terminal gateway the dashboard drives, and it deliberately owns no page. `/` and `/assets/*` stay
    404 here, which is what keeps "the UI is the embedded dashboard" true — the
    dashboard case (`qemu-web-ui`) asserts the other half of that contract.
    """
    status, _ = get("/")
    expect_status("GET / (no dashboard in this build)", status, 404)
    status, _ = get("/assets/xterm.js")
    expect_status("GET /assets/xterm.js (page asset is gone)", status, 404)

    status, body = get("/api/consoles")
    expect_status("GET /api/consoles", status, 200)
    consoles = json.loads(body.decode("utf-8"))
    expected = [{"route": "axvisor", "name": "Axvisor", "attached": False}]
    if consoles != expected:
        raise AssertionError("console snapshot returned %r, expected %r" % (consoles, expected))

    status, body = get("/api/vms")
    expect_status("GET /api/vms", status, 200)
    if json.loads(body.decode("utf-8")) != []:
        raise AssertionError("empty browser-console build listed unexpected VMs: %r" % body)

    # The capability declaration has to describe every route exposed by the
    # unified `web` feature, even when this fixture has no guest VM configured.
    status, body = get("/api/manifest")
    expect_status("GET /api/manifest", status, 200)
    manifest = json.loads(body.decode("utf-8"))
    if manifest.get("proto") != 1:
        raise AssertionError("manifest proto was %r, expected 1" % (manifest.get("proto"),))
    panels = manifest.get("panels")
    if not isinstance(panels, list):
        raise AssertionError("manifest panels was not a list: %r" % (manifest,))
    if [panel.get("kind") for panel in panels] != ["vms", "files", "host", "console", "shell"]:
        raise AssertionError("manifest panel kinds were %r" % (panels,))
    expected_verbs = {
        "vms": ["read", "write"],
        "files": ["read", "write"],
        "host": ["read"],
        "console": ["read", "write", "stream"],
        "shell": ["read", "write", "stream"],
    }
    for panel in panels:
        if panel.get("verbs") != expected_verbs[panel["kind"]]:
            raise AssertionError("manifest panel %r had unexpected verbs" % (panel,))
        if not panel.get("title"):
            raise AssertionError("manifest panel %r had no title" % (panel,))
        if not panel.get("root"):
            raise AssertionError("manifest panel %r had no root" % (panel,))
    check_manifest_links(panels)
    print("  browser console probe: GET /api/manifest -> unified web panels")





def check_manifest_links(panels):
    web_contract.check_manifest_links(HTTP, panels, 'browser console probe', CONNECT_TIMEOUT, POLL_INTERVAL)


def check_websocket():
    websocket = expect_upgrade("/ws/axvisor", 101)
    receive_until(websocket, b"Welcome to AxVisor Browser Shell!")
    websocket.send_binary(b"help\r")
    help_output = receive_until(websocket, b"axvisor:/$ ")
    if b"ArceOS Shell - Available Commands:" not in help_output:
        raise AssertionError("WebSocket help output was incomplete")
    print("  browser console probe: Axvisor WebSocket -> interactive")

    for _ in range(BURST_CHARACTER_COUNT):
        websocket.send_binary(b"x")
        time.sleep(BURST_CHARACTER_INTERVAL)
    websocket.send_binary(b"\r")
    burst_output, burst_frames = receive_until_counting_frames(websocket, b"axvisor:/$ ")
    if b"x" * BURST_CHARACTER_COUNT not in burst_output:
        raise AssertionError("WebSocket burst output lost or reordered echoed bytes")
    if burst_frames > BURST_FRAME_LIMIT:
        raise AssertionError(
            "WebSocket burst used %d frames for %d characters, expected at most %d"
            % (burst_frames, BURST_CHARACTER_COUNT, BURST_FRAME_LIMIT)
        )
    print(
        "  browser console probe: %d paced bytes -> %d output frames"
        % (BURST_CHARACTER_COUNT, burst_frames)
    )

    duplicate = expect_upgrade("/ws/axvisor", 409)
    duplicate.close()
    print("  browser console probe: duplicate Axvisor WebSocket -> 409")

    rejected = expect_upgrade("/ws/axvisor", 403, "https://unrelated.example")
    rejected.close()
    print("  browser console probe: cross-origin WebSocket -> 403")

    missing = expect_upgrade("/ws/vm-1", 404)
    missing.close()
    print("  browser console probe: absent VM WebSocket -> 404")

    websocket.close()
    deadline = time.monotonic() + REQUEST_TIMEOUT
    while True:
        reopened, response = open_websocket("/ws/axvisor")
        if response.startswith(b"HTTP/1.1 101"):
            reopened.close()
            break
        reopened.close()
        if not response.startswith(b"HTTP/1.1 409") or time.monotonic() >= deadline:
            raise AssertionError("released Axvisor WebSocket did not reopen: %r" % response)
        time.sleep(POLL_INTERVAL)
    print("  browser console probe: released Axvisor WebSocket -> reusable")


def main():
    poll_ready()
    check_gateway()
    check_websocket()
    print("  browser console probe: PASS")


if __name__ == "__main__":
    main()
