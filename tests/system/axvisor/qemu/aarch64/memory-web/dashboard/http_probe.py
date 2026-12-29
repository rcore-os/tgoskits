#!/usr/bin/env python3
"""Host-side probe asset for the diskless Axvisor management dashboard.

Case asset for the `qemu-web-ui/web-ui-diskless` test case
(`tests/system/axvisor/qemu/aarch64/memory-web/`). It owns the test
content and can evolve independently of the axbuild runner; the generic probe
runner (`tools/axbuild/src/test/normal/axvisor/http_probe.rs`) executes it after the
QEMU hostfwd port is reachable and treats the exit code as the verdict.

This case runs the same `web-ui` feature build as the NVMe-root case but with
no host disk at all: QEMU attaches no block device and the boot arguments
request no `root=`, so Axvisor keeps the initramfs memory root. Everything the
probe touches therefore has to come out of the host initramfs bundle:

    GET    /                      -> 200   (dashboard shell from the memory root;
                                            CSP + no-cache + nosniff)
    GET    /assets/{hashed}       -> 200   (the full asset graph the shell
                                            references, all immutable)
    GET    /no-such-page          -> 404   (no SPA catch-all)
    GET    /assets/no-such.js     -> 404   (served tree is exact)
    GET    /api/manifest          -> 200   (same panel set as the disk case)
    GET    /ws/axvisor            -> 101   (management lane greeting)

The guest lifecycle, the event channel and the terminal exclusivity rules are
covered by the NVMe-root case; this probe deliberately stops at what the
memory root has to provide.
"""

import os
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "common"))
from http_client import HttpClient
import websocket_client
import web_contract

BASE = os.environ.get("AXVISOR_HTTP_BASE", "http://127.0.0.1:8080").rstrip("/")
CONNECT_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_CONNECT_TIMEOUT", "120"))
REQUEST_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_REQUEST_TIMEOUT", "5"))
POLL_INTERVAL = 1.0

MANIFEST_PANEL_KINDS = ["console", "files", "host", "shell", "vms"]

HTTP = HttpClient(BASE, REQUEST_TIMEOUT)




def request(method, path, body=None):
    return HTTP.json(method, path, body)





def expect_status(label, actual, expected):
    if actual != expected:
        raise AssertionError("%s returned %s, expected %s" % (label, actual, expected))
    print("  web-ui diskless probe: %s -> %s" % (label, actual))


def poll_ready():
    body = HTTP.poll_ready("/api/vms", CONNECT_TIMEOUT, POLL_INTERVAL)
    if body != []:
        raise AssertionError("diskless boot registered guests: %r" % (body,))
    print("  web-ui diskless probe: management HTTP server reachable")


def check_dashboard():
    web_contract.check_dashboard(HTTP, 'web-ui diskless probe', memory_root=True)


def check_manifest():
    """The capability declaration matches the same-feature disk case."""
    status, body = request("GET", "/api/manifest")
    expect_status("GET /api/manifest", status, 200)
    if not isinstance(body, dict):
        raise AssertionError("GET /api/manifest did not return an object: %r" % (body,))
    if body.get("proto") != 1:
        raise AssertionError("manifest proto was %r" % (body.get("proto"),))
    panels = body.get("panels")
    if not isinstance(panels, list):
        raise AssertionError("manifest panels was not a list: %r" % (panels,))
    declared = sorted(panel.get("kind") for panel in panels)
    if declared != MANIFEST_PANEL_KINDS:
        raise AssertionError(
            "diskless manifest panels %r, expected %r" % (declared, MANIFEST_PANEL_KINDS)
        )
    print("  web-ui diskless probe: manifest panels -> %r" % (declared,))


def check_management_lane():
    websocket = websocket_client.expect_upgrade(BASE, "/ws/axvisor", 101, REQUEST_TIMEOUT)
    websocket.close()
    print("  web-ui diskless probe: /ws/axvisor -> 101")


def main():
    poll_ready()
    check_dashboard()
    check_manifest()
    check_management_lane()
    print("  web-ui diskless probe: PASS")


if __name__ == "__main__":
    main()
