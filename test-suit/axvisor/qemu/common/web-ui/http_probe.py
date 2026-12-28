#!/usr/bin/env python3
"""Host-side probe asset for the AxVisor management dashboard.

Case asset for the `qemu-web-ui` test case
(`test-suit/axvisor/qemu/common/web-ui/`). It owns the test content — the
concrete requests and assertions — and can evolve independently of the axbuild
runner.

The generic axbuild probe runner
(`scripts/axbuild/src/test/normal/axvisor/http_probe.rs`) executes this script after
the QEMU hostfwd port is reachable, then treats the exit code as the verdict:
0 = all assertions passed, nonzero = a step failed. The script dials the axum
management API running *inside* AxVisor through QEMU user-mode networking
hostfwd. Nothing in the hypervisor knows a test is running.

This build is `web-ui` + unified `web`; the dashboard and terminal gateway are
live while the VM registry starts empty. The probe starts the builtin guest by
ID through HTTP, so creation and start are both lazy. The probe covers the
contract a browser depends on, not a browser:

    GET    /                      -> 200   (dashboard shell; CSP + no-cache + nosniff)
    GET    /assets/{hashed}       -> 200   (every asset the shell references and
                                            every chunk + stylesheet those refer
                                            to, all immutable; the graph has to
                                            hold the lazy panel chunks and a
                                            stylesheet)
    GET    /no-such-page          -> 404   (no SPA catch-all)
    GET    /assets/no-such.js     -> 404   (asset table is exact)
    <bundle>                      -> holds every endpoint the UI calls
    GET    /api/manifest          -> 200   (vms + files + host + console + shell panels)
    GET    /api/consoles          -> 200   (management lane initially; the guest
                                            lane appears after lazy start)
    GET    /ws/axvisor            -> 101   (management shell: help output)
    GET    /ws/vm-1               -> 101   (guest lane greeting)
    GET    /ws/events             -> 101   (snapshot, then created/removed frames)
    /ws/vm-1                      -> rejected input while the guest is stopped
    POST   /api/vms/1/start       -> 200   (guest really enters: guest_entry_count)
    /ws/vm-1                      -> guest shell runs a typed command
    POST   /api/vms/1/stop        -> 200   (guest settles, console lane kept,
                                            input rejected again)
    DELETE /api/vms/1             -> 204   (registry, lane and event frame follow)
    POST   /api/vms/create        -> 200   (recreate from the fixture TOML)
    DELETE /api/vms/1             -> 204   (cleanup)

The bundle assertions are the reason this case exists beyond the API cases: a
stale or mismatched dashboard build still serves a page, but it would call
endpoints this contract check pins down. They are byte-level checks on the
served asset, so they run without a browser.

Environment (set by the generic runner):

    AXVISOR_HTTP_BASE            http://127.0.0.1:<host_port> (forwarded)
    AXVISOR_HTTP_CASE_DIR        case directory of this case
    AXVISOR_HTTP_CONNECT_TIMEOUT seconds for the initial reachability wait
    AXVISOR_HTTP_REQUEST_TIMEOUT seconds per HTTP request
"""

import json
import os
from pathlib import Path
import re
import select
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from http_client import HttpClient
import websocket_client
import web_contract
import event_progress

BASE = os.environ.get("AXVISOR_HTTP_BASE", "http://127.0.0.1:8080").rstrip("/")
CONNECT_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_CONNECT_TIMEOUT", "120"))
REQUEST_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_REQUEST_TIMEOUT", "5"))
# Deadline for VM state transitions (guest entry, delete): well below the case
# `timeout` so a stuck transition fails on the probe, not on QEMU.
POLL_DEADLINE = 120.0
POLL_INTERVAL = event_progress.RECHECK_INTERVAL
# The event watcher samples the registry every 250ms, so a frame takes a moment.
EVENT_TIMEOUT = 60.0
# The guest fixture boots a Linux kernel and a BusyBox initramfs; its shell
# prompt is the precondition for the input check.
GUEST_BOOT_DEADLINE = 90.0

# The guest shell writes this when it is ready for input; the status query on the
# same line is what a terminal has to answer for line editing to proceed.
GUEST_PROMPT = b"~ #"
TERMINAL_STATUS_QUERY = b"\x1b[6n"
TERMINAL_STATUS_REPLY = b"\x1b[1;1R"
# Typed command whose result cannot be found in its own text: echoing the line
# back contains `111*111`, never `12321`, so seeing `12321` proves the guest shell
# evaluated it — not that the host echoed keystrokes somewhere.
GUEST_INPUT_COMMAND = b"echo $((111*111))\r"
GUEST_INPUT_RESULT = b"12321"
# The lane tells a browser why a keystroke went nowhere while the guest is not
# running. Silent rejection is what makes a working terminal look broken.
GUEST_INPUT_REJECTED = b"is not running; input was dropped"
# Second guest command and its result, used by the lane-isolation check. The
# value cannot appear in the command text, so seeing it proves the guest ran it.
GUEST_ISOLATION_COMMAND = b"echo $((222*222))\r"
GUEST_ISOLATION_RESULT = b"49284"
GUEST_BARRIER_COMMAND = b"echo $((333*333))\r"
GUEST_BARRIER_RESULT = b"110889"

# The builtin guest (`linux-virtio-blk-fs.toml` in the shared config library),
# indexed at build time and created on the first HTTP start request.
DEFAULT_VM_ID = int(os.environ.get("AXVISOR_HTTP_VM_ID", "1"))
DEFAULT_VM_ROUTE = "vm-%d" % DEFAULT_VM_ID
# The operations each panel declares, as the dashboard relies on them: the shell
# opens a panel per kind, the VM panel drives the whole lifecycle and the pool,
# the console panel lists lanes and streams one, and the management panel streams
# its own lane. Pinning the names here is what keeps the declaration and the UI
# from drifting apart in either direction: a link the UI needs but nobody
# declares fails the case, and a declared link that stops being served fails it
# too (`check_manifest_links`).
MANIFEST_LINKS = {
    "host": ["get"],
    "vms": [
        "browse",
        "create",
        "defaults",
        "delete",
        "detail",
        "events",
        "list",
        "pause",
        "pool",
        "pool_save",
        "resume",
        "schema",
        "start",
        "stop",
    ],
    "console": ["list", "stream"],
    "shell": ["stream"],
    # One upload split into the steps an interrupted transfer needs: the
    # dashboard drags a file through exactly these operations.
    "files": ["browse", "drop", "list", "mkdir", "open", "place", "resume", "send"],
}
MANIFEST_ROOTS = {
    "vms": "/api/vms",
    "files": "/api/files",
    "host": "/api/host",
    "console": "/api/consoles",
    "shell": "/ws",
}

HTTP = HttpClient(BASE, REQUEST_TIMEOUT)




def _request(method, path, body=None):
    return HTTP.json(method, path, body)


def request(method, path, body=None, *, with_detail=False):
    return event_progress.advance(
        _request, lambda: expect_upgrade("/ws/events", 101),
        receive_text, method, path, body, budget=POLL_DEADLINE, with_detail=with_detail,
    )


def get(path, label):
    return HTTP.get(path, label, POLL_DEADLINE, POLL_INTERVAL)


def check(label, actual, expected):
    if actual != expected:
        raise AssertionError("%s was %r, expected %r" % (label, actual, expected))
    print("  web-ui probe: %s -> %r" % (label, actual))


def expect_status(label, actual, expected):
    if actual != expected:
        raise AssertionError("%s returned %s, expected %s" % (label, actual, expected))
    print("  web-ui probe: %s -> %s" % (label, actual))


def poll_ready():
    HTTP.poll_ready("/api/vms", CONNECT_TIMEOUT, POLL_INTERVAL)
    print("  web-ui probe: guest management HTTP server reachable")








def open_websocket(path, origin=None):
    return websocket_client.open_websocket(BASE, path, REQUEST_TIMEOUT, origin)


def expect_upgrade(path, expected, origin=None):
    return websocket_client.expect_upgrade(BASE, path, expected, REQUEST_TIMEOUT, origin)


receive_text = websocket_client.receive_text


def expect_event(websocket, expected_type, vm_id, deadline, label):
    """Read frames until the expected one arrives, ignoring the others."""
    while True:
        frame = receive_text(websocket, deadline)
        if frame.get("type") == expected_type and frame.get("id") == vm_id:
            print("  web-ui probe: %s -> %r" % (label, frame))
            return frame


def expect_started_event(websocket, vm_id, deadline):
    """Accept either diff shape when lazy create and start overlap one poll."""
    while True:
        frame = receive_text(websocket, deadline)
        if frame.get("id") != vm_id or frame.get("type") not in ("created", "status"):
            continue
        if frame.get("status") not in ("running", "ready"):
            continue
        print("  web-ui probe: start event frame -> %r" % (frame,))
        return frame


def receive_until_prompt(websocket, timeout=REQUEST_TIMEOUT):
    """Wait for the management shell prompt, whatever cwd it reports.

    The shell prints `axvisor:<cwd>$ `, and the cwd is empty when the build has
    no root filesystem, so a fixed marker would only match one of the two builds.
    """
    output = b""
    deadline = time.monotonic() + timeout
    while not re.search(rb"axvisor:[^\r\n]*\$ ", output):
        if time.monotonic() >= deadline:
            raise AssertionError("management shell prompt never arrived: %r" % (output[-200:],))
        opcode, payload = websocket.recv_frame(deadline)
        if opcode in (1, 2):
            output += payload
            continue
        if opcode == 8:
            raise AssertionError("WebSocket closed before the shell prompt")
    return output


def receive_until(websocket, marker, timeout=REQUEST_TIMEOUT):
    output = b""
    deadline = time.monotonic() + timeout
    while marker not in output:
        if time.monotonic() >= deadline:
            raise AssertionError("WebSocket output did not contain %r" % marker)
        opcode, payload = websocket.recv_frame(deadline)
        if opcode in (1, 2):
            output += payload
            continue
        if opcode == 8:
            raise AssertionError("WebSocket closed before output marker %r" % marker)
    return output


def receive_some(websocket, deadline):
    """Next data frame, answering the terminal status query a shell may send.

    BusyBox's line editor asks the *terminal* for the cursor position and waits
    for the answer, so a console that never replies can look exactly like a
    console whose input is broken.
    """
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise AssertionError("no console output arrived before the deadline")
        if not websocket.buffered:
            ready, _, _ = select.select([websocket.stream], [], [], remaining)
            if not ready:
                continue
        opcode, payload = websocket.recv_frame(deadline)
        if opcode == 8:
            raise AssertionError("the console closed before the output arrived")
        if opcode not in (1, 2):
            continue
        if TERMINAL_STATUS_QUERY in payload:
            websocket.send_binary(TERMINAL_STATUS_REPLY)
        return payload


def receive_output_until(websocket, marker, deadline, label):
    """Accumulate console output until it contains `marker`, or fail."""
    output = b""
    while marker not in output:
        if time.monotonic() >= deadline:
            raise AssertionError(
                "%s: %r never arrived; last output was %r" % (label, marker, output[-400:])
            )
        try:
            output += receive_some(websocket, deadline)
        except AssertionError as error:
            raise AssertionError("%s: %s; last output was %r" % (label, error, output[-12000:])) from error
    print("  web-ui probe: %s -> %r" % (label, marker.decode("utf-8", "replace")))
    return output


def console_routes(label):
    """Fetch `/api/consoles` as {route: display name}."""
    status, body = get("/api/consoles", label)
    expect_status(label, status, 200)
    if not isinstance(body, list):
        raise AssertionError("%s did not return a JSON array: %r" % (label, body))
    routes = {}
    for console in body:
        if not isinstance(console, dict):
            raise AssertionError("%s listed a non-object console: %r" % (label, console))
        routes[console.get("route")] = console.get("name")
    print("  web-ui probe: %s -> %r" % (label, sorted(routes)))
    return routes


def lane_attached(label, route):
    """`attached` for one lane, checking the field on every reported console.

    The dashboard needs this fact to explain a refused terminal: a browser
    WebSocket hides the server's 409 (lane already taken) behind an anonymous
    1006 close, so a missing or non-boolean field turns "close the other page"
    back into "typing does nothing".
    """
    status, body = get("/api/consoles", label)
    expect_status(label, status, 200)
    if not isinstance(body, list):
        raise AssertionError("%s did not return a JSON array: %r" % (label, body))
    table = {}
    for console in body:
        if not isinstance(console, dict):
            raise AssertionError("%s listed a non-object console: %r" % (label, console))
        attached = console.get("attached")
        if not isinstance(attached, bool):
            raise AssertionError(
                "%s reported attached=%r for lane %r"
                % (label, attached, console.get("route"))
            )
        table[console.get("route")] = attached
    if route not in table:
        raise AssertionError("%s has no lane %r: %r" % (label, route, sorted(table)))
    print("  web-ui probe: %s -> %s attached=%r" % (label, route, table[route]))
    return table[route]


def poll_lane_attached(label, route, expected, deadline):
    """Wait until one lane reports `expected`; a released lane has to come back."""
    while True:
        if lane_attached(label, route) == expected:
            return
        if time.monotonic() >= deadline:
            raise AssertionError("%s never became attached=%r" % (label, expected))
        time.sleep(POLL_INTERVAL)


def poll_consoles_for(label, expected_routes, deadline):
    """Wait until the lane table holds exactly `expected_routes`.

    Only the route set is compared: the display name is the guest's configured
    name, which a case fixture may change without making this probe wrong.
    """
    while True:
        routes = console_routes(label)
        if sorted(routes) == sorted(expected_routes):
            for route, name in routes.items():
                if not name:
                    raise AssertionError("%s reported no name for %s" % (label, route))
            return
        if time.monotonic() >= deadline:
            raise AssertionError(
                "%s never reached %r (last saw %r)" % (label, sorted(expected_routes), sorted(routes))
            )
        time.sleep(POLL_INTERVAL)


def vm_detail(vm_id, label):
    status, body = get("/api/vms/%d" % vm_id, label)
    expect_status(label, status, 200)
    return body


def check_dashboard():
    web_contract.check_dashboard(HTTP, 'web-ui probe')





def check_manifest_links(panels):
    web_contract.check_manifest_links(HTTP, panels, 'web-ui probe', POLL_DEADLINE, POLL_INTERVAL)


def check_manifest():
    """The capability declaration has to describe this build: all three panels."""
    status, body = get("/api/manifest", "GET /api/manifest")
    expect_status("GET /api/manifest", status, 200)
    if not isinstance(body, dict):
        raise AssertionError("GET /api/manifest did not return an object: %r" % (body,))
    check("manifest proto", body.get("proto"), 1)
    panels = body.get("panels")
    if not isinstance(panels, list):
        raise AssertionError("manifest panels was not a list: %r" % (body,))
    declared = {panel.get("kind"): panel.get("verbs") for panel in panels}
    check("manifest panel kinds", sorted(declared), ["console", "files", "host", "shell", "vms"])
    check("files panel verbs", declared["files"], ["read", "write"])
    check("vms panel verbs", declared["vms"], ["read", "write"])
    check("console panel verbs", declared["console"], ["read", "write", "stream"])
    check("shell panel verbs", declared["shell"], ["read", "write", "stream"])
    for panel in panels:
        if not isinstance(panel.get("root"), str) or not panel["root"]:
            raise AssertionError("manifest panel had no root: %r" % (panel,))
        check(
            "%s panel root" % panel["kind"],
            panel["root"],
            MANIFEST_ROOTS[panel["kind"]],
        )
        check(
            "%s panel links" % panel["kind"],
            sorted(link.get("name") for link in panel.get("links", [])),
            MANIFEST_LINKS[panel["kind"]],
        )
    check_manifest_links(panels)


def check_terminals():
    """The management lane exists before any builtin VM is created."""
    routes = console_routes("GET /api/consoles (empty VM registry)")
    if sorted(routes) != ["axvisor"]:
        raise AssertionError("startup exposed a guest lane before lazy start: %r" % (routes,))

    shell = expect_upgrade("/ws/axvisor", 101)
    receive_until(shell, b"Welcome to AxVisor Browser Shell!")
    # A held lane is the one fact a refused browser cannot see for itself.
    check("held management lane", lane_attached("GET /api/consoles (shell held)", "axvisor"), True)
    # A real command, not just a greeting: the web shell drives the same
    # interpreter as the board console. The VM list is empty until the later
    # lazy start request.
    shell.send_binary(b"vm list\r")
    output = receive_until_prompt(shell)
    for marker in (b"No virtual machines found.",):
        if marker not in output:
            raise AssertionError("`vm list` output is missing %r: %r" % (marker, output))
    print("  web-ui probe: /ws/axvisor -> interactive management shell")

    # The management lane is exclusive: the dashboard also opens one socket,
    # so a second subscriber has to be refused rather than silently sharing the
    # input.
    duplicate = expect_upgrade("/ws/axvisor", 409)
    duplicate.close()
    print("  web-ui probe: duplicate /ws/axvisor -> 409")

    shell.close()
    # The management lane must be reusable once its subscriber is gone, otherwise
    # the dashboard could only ever be opened once per boot.
    deadline = time.monotonic() + POLL_DEADLINE
    while True:
        reopened, response = open_websocket("/ws/axvisor")
        if response.startswith(b"HTTP/1.1 101"):
            reopened.close()
            break
        reopened.close()
        if not response.startswith(b"HTTP/1.1 409") or time.monotonic() >= deadline:
            raise AssertionError("released /ws/axvisor did not reopen: %r" % response)
        time.sleep(POLL_INTERVAL)
    print("  web-ui probe: released management lane -> reusable")


def check_lifecycle(events):
    """Drive the registry the dashboard renders, watching the event channel."""
    # The registry is empty at boot. A start request resolves the builtin
    # catalog, creates VM[1], and starts it in one operation.
    status, body = _request("POST", "/api/vms/%d/start" % DEFAULT_VM_ID)
    expect_status(f"POST /api/vms/{DEFAULT_VM_ID}/start (lazy builtin)", status, 200)
    if body.get("ok") is not True:
        raise AssertionError("start returned %r" % (body,))

    # The completed start response does not by itself prove vCPU progress: the
    # counter proves that the guest actually entered, while the event frame is
    # an eager update and the shell's HTTP registry refresh remains authoritative.
    expect_started_event(events, DEFAULT_VM_ID, time.monotonic() + EVENT_TIMEOUT)

    deadline = time.monotonic() + POLL_DEADLINE
    detail = event_progress.wait_state(_request, DEFAULT_VM_ID, "running", deadline)
    while True:
        if (detail.get("guest_entry_count") or 0) >= 1 and detail.get("status") == "running":
            print(
                f"  web-ui probe: VM[{DEFAULT_VM_ID}] running, guest_entry_count=%d"
                % detail["guest_entry_count"]
            )
            break
        if time.monotonic() >= deadline:
            raise AssertionError(f"VM[{DEFAULT_VM_ID}] never entered the guest: %r" % (detail,))
        time.sleep(POLL_INTERVAL)
        detail = vm_detail(DEFAULT_VM_ID, f"GET /api/vms/{DEFAULT_VM_ID} (waiting for guest entry)")

    # Attach after lazy creation. The route did not exist in the initial
    # console list, and now appears with the configured guest name.
    routes = console_routes("GET /api/consoles (builtin guest created)")
    if sorted(routes) != ["axvisor", DEFAULT_VM_ROUTE]:
        raise AssertionError("lazy start did not publish the guest lane: %r" % (routes,))
    check("guest lane name", routes[DEFAULT_VM_ROUTE], "linux-web-ui")
    guest = expect_upgrade("/ws/" + DEFAULT_VM_ROUTE, 101)
    receive_until(guest, ("browser console attached to VM %d" % DEFAULT_VM_ID).encode())
    check(
        "guest lane held",
        lane_attached("GET /api/consoles (guest lane held)", DEFAULT_VM_ROUTE),
        True,
    )

    # vCPU affinity is a *bitmask* (`Option<usize>` on the AxVisor side) and the
    # fixture pins vCPU 0 to Core 1 (`phys_cpu_ids = [1]`), so the detail has to
    # report 2 — not a CPU id, not a list. The dashboard decodes this mask; a
    # `number[]` reading is what blanked the page.
    vcpus = detail.get("vcpu_states")
    if not isinstance(vcpus, list) or not vcpus:
        raise AssertionError(f"GET /api/vms/{DEFAULT_VM_ID} reported no vcpu_states: %r" % (detail,))
    masks = [vcpu.get("phys_cpu_set") for vcpu in vcpus]
    for mask in masks:
        if mask is not None and not isinstance(mask, int):
            raise AssertionError("phys_cpu_set was %r, expected a bitmask or null" % (mask,))
    check("vcpu affinity mask", masks[0], 2)

    # Input path: bytes sent to the guest lane have to reach the guest's UART and
    # be executed there. A start that only flips the VMM status leaves the
    # console mux's own "running" set empty, which silently drops every byte a
    # browser types — the queue accepts it and nobody answers.
    receive_output_until(
        guest, GUEST_PROMPT, time.monotonic() + GUEST_BOOT_DEADLINE, "guest shell prompt"
    )
    guest.send_binary(GUEST_INPUT_COMMAND)
    receive_output_until(
        guest, GUEST_INPUT_RESULT, time.monotonic() + GUEST_BOOT_DEADLINE, "guest ran typed command"
    )

    # Wiring: the management lane and a guest lane are two independent byte
    # streams -- the dashboard shows them as separate panes, and a browser that
    # reads one must never see the other's traffic. Both are attached at once
    # here, which is the only way that claim can fail if routing is wrong.
    shell = expect_upgrade("/ws/axvisor", 101)
    receive_until_prompt(shell)
    guest.send_binary(GUEST_ISOLATION_COMMAND)
    receive_output_until(
        guest,
        GUEST_ISOLATION_RESULT,
        time.monotonic() + GUEST_BOOT_DEADLINE,
        "guest ran a second command with the management lane attached",
    )
    # Complete a command on each destination after observing the source's
    # output. FIFO lane output puts any misrouted bytes before that reply;
    # silence for a fixed duration is not an isolation postcondition.
    shell.send_binary(b"vm list\r")
    stray = receive_until_prompt(shell, timeout=REQUEST_TIMEOUT * 3)
    if (GUEST_ISOLATION_RESULT in stray
            or b"[Axvisor browser console dropped " in stray):
        raise AssertionError("guest output leaked or console bytes dropped: %r" % (stray[-200:],))
    if b"VM ID" not in stray:
        raise AssertionError("management lane did not list VMs: %r" % (stray[-200:],))
    guest.send_binary(GUEST_BARRIER_COMMAND)
    stray = receive_output_until(
        guest,
        GUEST_BARRIER_RESULT,
        time.monotonic() + GUEST_BOOT_DEADLINE,
        "guest reply after management output",
    )
    if (b"VM ID" in stray or b"linux-web-ui" in stray
            or b"[Axvisor browser console dropped " in stray):
        raise AssertionError("management output leaked or console bytes dropped: %r" % (stray[-200:],))
    shell.close()
    print("  web-ui probe: management and guest lanes carry separate streams")

    # `stop` settles the guest but keeps it registered, so its console lane stays
    # in place and input is still routed -- and still rejected. This proves the
    # rejection notice is re-armed after a successful guest session.
    status, body = _request("POST", "/api/vms/%d/stop" % DEFAULT_VM_ID)
    expect_status(f"POST /api/vms/{DEFAULT_VM_ID}/stop", status, 200)
    # This stream was subscribed before every action. Reuse it for the stop
    # wakeup without consuming any later create/remove contract evidence.
    detail = event_progress.wait_state(
        _request, DEFAULT_VM_ID, "stopped", time.monotonic() + POLL_DEADLINE,
        events, receive_text,
    )
    check("stopped guest state", detail["status"], "stopped")
    print(f"  web-ui probe: VM[{DEFAULT_VM_ID}] stopped, console lane kept")
    guest.send_binary(b"x")
    receive_output_until(
        guest,
        GUEST_INPUT_REJECTED,
        time.monotonic() + REQUEST_TIMEOUT * 3,
        "input rejected again after the guest stopped",
    )

    guest.close()
    poll_lane_attached(
        "GET /api/consoles (guest lane released)",
        DEFAULT_VM_ROUTE,
        False,
        time.monotonic() + POLL_DEADLINE,
    )

    status, _ = _request("DELETE", "/api/vms/%d" % DEFAULT_VM_ID)
    expect_status(f"DELETE /api/vms/{DEFAULT_VM_ID}", status, 204)
    expect_event(
        events, "removed", DEFAULT_VM_ID, time.monotonic() + EVENT_TIMEOUT, "close event frame"
    )
    event_progress.wait_state(_request, DEFAULT_VM_ID, None, time.monotonic() + POLL_DEADLINE)
    poll_consoles_for(
        "GET /api/consoles (guest closed)", ["axvisor"], time.monotonic() + POLL_DEADLINE
    )
    print("  web-ui probe: closing the guest released its console lane")


def check_recreate(events):
    """Recreate the builtin guest from the read-only builtin catalog."""
    # The build rewrites managed image paths when it packages the guest. Read
    # the resulting candidate from the control plane instead of sending the
    # source fixture's `${workspace}` path back to the hypervisor.
    status, pool = _request("GET", "/api/vms/pool")
    expect_status("GET /api/vms/pool (recreate source)", status, 200)
    builtin = pool.get("builtin")
    if not isinstance(builtin, list):
        raise AssertionError("pool response did not expose builtin catalog: %r" % (pool,))
    candidates = [entry for entry in builtin if entry.get("id") == DEFAULT_VM_ID]
    if len(candidates) != 1:
        raise AssertionError(f"builtin catalog did not expose exactly one VM[{DEFAULT_VM_ID}] candidate: %r" % candidates)
    vm_config = candidates[0].get("toml")
    if not isinstance(vm_config, str) or not vm_config:
        raise AssertionError("pool candidate did not contain TOML: %r" % candidates[0])
    status, body = _request(
        "POST", "/api/vms/create", json.dumps({"toml": vm_config})
    )
    expect_status("POST /api/vms/create", status, 200)
    check("created id", body.get("id"), DEFAULT_VM_ID)
    expect_event(
        events, "created", DEFAULT_VM_ID, time.monotonic() + EVENT_TIMEOUT, "create event frame"
    )
    event_progress.wait_state(_request, DEFAULT_VM_ID, "ready", time.monotonic() + POLL_DEADLINE)
    poll_consoles_for(
        "GET /api/consoles (guest recreated)",
        ["axvisor", DEFAULT_VM_ROUTE],
        time.monotonic() + POLL_DEADLINE,
    )
    status, _ = _request("DELETE", "/api/vms/%d" % DEFAULT_VM_ID)
    expect_status(f"DELETE /api/vms/{DEFAULT_VM_ID} (cleanup)", status, 204)
    event_progress.wait_state(_request, DEFAULT_VM_ID, None, time.monotonic() + POLL_DEADLINE)


def main():
    poll_ready()
    check_dashboard()
    check_manifest()

    events = expect_upgrade("/ws/events", 101)
    snapshot = receive_text(events, time.monotonic() + EVENT_TIMEOUT)
    if snapshot.get("type") != "snapshot":
        raise AssertionError("first event frame was %r, expected a snapshot" % (snapshot,))
    listed = {vm.get("id"): vm.get("status") for vm in snapshot.get("vms", [])}
    check("event snapshot (empty startup registry)", listed, {})

    check_terminals()
    check_lifecycle(events)
    check_recreate(events)
    events.close()
    print("  web-ui probe: PASS")


if __name__ == "__main__":
    main()
