#!/usr/bin/env python3
"""Host-side probe asset for the AxVisor control plane over the VM pool.

Case asset for the `qemu-vm-pool-http` test case
(`tests/system/axvisor/qemu/aarch64/general/`). It owns the test content — the
concrete requests and assertions — and can evolve independently of the axbuild
runner.

The generic axbuild probe runner
(`tools/axbuild/src/test/normal/axvisor/http_probe.rs`) executes this script after
the QEMU hostfwd port is reachable, then treats the exit code as the verdict:
0 = all assertions passed, nonzero = a step failed. The script dials the axum
management API running *inside* the AxVisor guest through QEMU user-mode
networking hostfwd. Nothing in the hypervisor knows a test is running.

Environment (set by the generic runner):

    AXVISOR_HTTP_BASE            http://127.0.0.1:<host_port> (forwarded)
    AXVISOR_HTTP_CASE_DIR        case directory holding the `sh/` fixtures
    AXVISOR_HTTP_CONNECT_TIMEOUT seconds for the initial reachability wait
    AXVISOR_HTTP_REQUEST_TIMEOUT seconds per HTTP request

The case boots with no builtin guest selected and a pool directory holding three complete
guest configs plus one unusable file, copied from the `sh/` assets by the
prepare check. The probe drives the whole browser control plane in one
boot:

    GET    /api/manifest           -> 200 vms + files + host + console + shell panels
    GET    /api/consoles           -> 200, management console only (no guest yet)
    GET    /api/vms                -> 200 []          (nothing created at startup)
    GET    /api/vms/pool           -> 200             (3 entries + 1 issue, TOML verbatim)
    GET    /api/vms/browse         -> 200             (folders are folders, `/usr/bin` is startable)
    GET    /api/vms/browse         -> 200             (a missing folder is an empty listing + reason)
    POST   /api/vms/create         -> 400             (a config path that does not exist)
    POST   /api/vms/pool           -> 400             (a name that would escape the directory)
    POST   /api/vms/pool           -> 400             (text that is not a guest config)
    POST   /api/vms/99/start       -> 404             (neither registered nor pooled)
    POST   /api/vms/1/start        -> 200 running     (created on demand from its entry)
    GET    /api/consoles           -> 200             (the new guest console appeared)
    POST   /api/vms/1/start        -> 409             (already running)
    POST   /api/vms/2/start        -> 200 running     (second guest starts beside the first)
    POST   /api/vms/3/start        -> 200 running
    GET    /api/vms                -> 200             (exactly the three, all running)
    GET    /api/vms/pool           -> 200             (entries survive being started)
    GET    /ws/events              -> 101 snapshot     (then created/removed frames)
    DELETE /api/vms/2              -> 204             (close; a `removed` frame follows)
    GET    /api/vms/2              -> 404             (gone from the registry)
    GET    /api/consoles           -> 200             (its console lane is gone too)
    POST   /api/vms/2/start        -> 200 running     (restart from the same entry,
                                                       announced as `created`)
    POST   /api/vms/create × 8     -> 200             (fill every guest console lane)
    GET    /api/consoles           -> 200              (8 guests + management)
    POST   /api/vms/1/start        -> 503             (no console lane left)
    GET    /api/vms/1              -> 404             (and no half-created VM behind it)
    DELETE /api/vms/{filler}       -> 204             (frees one lane)
    POST   /api/vms/1/start        -> 200 running     (the freed lane is reusable)
    DELETE /api/vms/{1,filler×7}   -> 204             (close everything)
    GET    /api/vms                -> 200 []          (registry empty again)
    GET    /api/vms/pool           -> 200             (pool unchanged throughout)

Every start is additionally checked against `guest_entry_count` from the VM
detail: the hypervisor's vCPU run loop increments it only after the guest has
actually (re-)entered, so a start that merely flips a status without running the
guest cannot pass. The pool listing is compared against the fixture files in
`sh/` byte for byte, so a listing that invents or mangles configs cannot pass,
and entries are matched by id rather than by position so the assertions do not
depend on the directory's enumeration order. The browser surfaces are checked
against the registry rather than against each other: consoles must appear and
disappear with the VM, the manifest must only declare panels this build can
serve, and the event frames must follow the create/remove cycle.
"""

import base64
import json
import os
import re
import select
import signal
import socket
import struct
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

BASE = os.environ.get("AXVISOR_HTTP_BASE", "http://127.0.0.1:8080").rstrip("/")
CASE_DIR = os.environ.get(
    "AXVISOR_HTTP_CASE_DIR", os.path.dirname(os.path.abspath(__file__))
)
CONNECT_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_CONNECT_TIMEOUT", "120"))
REQUEST_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_REQUEST_TIMEOUT", "5"))
# Deadline for VM state transitions (boot, delete): stays well below the case
# `timeout` (600s) so a stuck transition fails on the probe, not on QEMU.
POLL_DEADLINE = 120.0
POLL_INTERVAL = 1.0
# The event watcher samples the registry every 250ms, so a frame can take a
# moment to arrive; this is far above that and only bounds a broken channel.
EVENT_TIMEOUT = 60.0
# One wall-clock budget for all teardown I/O, not a timeout per guest.
CLEANUP_BUDGET = 8.0

# The prepared pool entries, keyed by profile VM id. The default profile
# remains standalone-compatible; general supplies its directory, disjoint IDs
# and expected builtin candidates through host_http_probe.env.
POOL_VM_IDS = tuple(int(value) for value in os.environ.get("AXVISOR_POOL_VM_IDS", "1,2,3").split(","))
assert len(POOL_VM_IDS) == len(set(POOL_VM_IDS)) == 3
FIRST_VM_ID, SECOND_VM_ID, THIRD_VM_ID = POOL_VM_IDS
POOL_DIRECTORY = os.environ.get("AXVISOR_POOL_DIRECTORY", "/usr/bin")
EXPECTED_BUILTIN_IDS = sorted(int(value) for value in os.environ.get("AXVISOR_POOL_BUILTIN_IDS", "").split(",") if value)
POOL_ENTRIES = {
    FIRST_VM_ID: "pool-guest-1.toml",
    SECOND_VM_ID: "pool-guest-2.toml",
    THIRD_VM_ID: "pool-guest-3.toml",
}
BROKEN_ENTRY = "pool-broken.toml"

# Guest console lanes the build provides, excluding the management console. The
# lane-limit phase fills all of them with cheap configs (a 16M guest region, no
# device, never started) and then starts a pool entry to observe the refusal.
GUEST_CONSOLE_LANES = 8
FILLER_ID_BASE = 21
# A filler only has to be created, never run: it exists to occupy one console
# lane, so its region is far smaller than a bootable guest's.
FILLER_TOML = """[base]
id = {vm_id}
name = "lane-filler-{vm_id}"
cpu_num = 1
phys_cpu_ids = [1]

[kernel]
entry_point = 0x8020_0000
kernel_path = "/guest/arceos/arceos-qemu"
kernel_load_addr = 0x8020_0000
dtb_load_addr = 0x8000_0000
memory_regions = [{{ gpa = 0x8000_0000, size = 0x1000000 }}]
"""


def request(method, path, body=None):
    """One HTTP request; returns (status, parsed JSON or None).

    The control plane has no authentication, so no request carries an
    Authorization header. A non-2xx response is not an error here — the caller
    asserts the status. A transport error (connection refused/reset/timeout
    while the guest server is coming up, or while it is busy creating a guest)
    raises RuntimeError for the caller to retry or verify.
    """
    headers = {}
    data = None
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = body.encode("utf-8")
    req = urllib.request.Request(BASE + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=REQUEST_TIMEOUT) as resp:
            status = resp.status
            raw = resp.read()
    except urllib.error.HTTPError as err:
        status = err.code
        raw = err.read()
    except urllib.error.URLError as err:
        raise RuntimeError("request %s %s failed: %s" % (method, path, err.reason))
    except OSError as err:
        # `resp.read()` raises a bare socket timeout (an OSError) that the
        # URLError handler does not wrap. QEMU's user-mode hostfwd accepts the
        # host-side connection before the in-guest server binds, so a first
        # request can stall; retry instead of crashing in the boot window.
        raise RuntimeError("request %s %s failed: %s" % (method, path, err))
    if not raw:
        return status, None
    return status, json.loads(raw.decode("utf-8"))


def get(path, label):
    """One GET, retried until the deadline.

    The management API runs on a single-threaded runtime *inside* the guest and
    a create or start request builds the VM synchronously, so the server stops
    answering while it reads a guest kernel image and builds the VM. A read that
    lands in that window times out at the transport level; retrying keeps the
    probe deterministic without turning a busy server into a failure.
    """
    start = time.monotonic()
    while True:
        try:
            return request("GET", path)
        except RuntimeError as error:
            if time.monotonic() - start > POLL_DEADLINE:
                raise AssertionError("%s: %s (and it never recovered)" % (label, error))
            time.sleep(POLL_INTERVAL)


def check(label, actual, expected):
    """Assert an observed value, printing a progress line."""
    if actual != expected:
        raise AssertionError("%s was %r, expected %r" % (label, actual, expected))
    print("  pool http probe: %s -> %r" % (label, actual))


def expect_status(label, actual, expected):
    """Assert a status code, printing a progress line."""
    if actual != expected:
        raise AssertionError("%s returned %s, expected %s" % (label, actual, expected))
    print("  pool http probe: %s -> %s" % (label, actual))


def poll_ready():
    """Poll `GET /api/vms` until it returns 200 or the connect deadline passes."""
    start = time.monotonic()
    while True:
        if time.monotonic() - start > CONNECT_TIMEOUT:
            raise AssertionError(
                "guest management HTTP server never became reachable within %.0fs"
                % CONNECT_TIMEOUT
            )
        try:
            status, _ = request("GET", "/api/vms")
            if status == 200:
                print("  pool http probe: guest management HTTP server reachable")
                return
        except RuntimeError:
            pass
        time.sleep(POLL_INTERVAL)


def fixture_text(name):
    """Read one injected fixture from the case directory on the host."""
    path = os.path.join(CASE_DIR, "sh", name)
    with open(path, "r", encoding="utf-8") as handle:
        return handle.read()


def pool_body(label):
    """Fetch the pool listing, asserting 200 and the expected shape."""
    status, body = get("/api/vms/pool", label)
    expect_status(label, status, 200)
    if not isinstance(body, dict):
        raise AssertionError("%s did not return a JSON object: %r" % (label, body))
    for field in ("directory", "sources", "builtin", "entries", "issues"):
        if field not in body:
            raise AssertionError("%s had no %s field: %r" % (label, field, body))
    if not all(isinstance(body[field], list) for field in ("builtin", "entries", "issues")):
        raise AssertionError("%s had non-list builtin/entries/issues: %r" % (label, body))
    return body


def check_pool_matches_fixtures(label, body):
    """Assert the listing holds exactly the injected valid entries, verbatim.

    Entries are matched by id, so the check does not depend on the directory's
    enumeration order. Each reported `toml` must equal the fixture file byte for
    byte: the pool is the authority for the config, so a listing that drops,
    reorders into the wrong ids, or rewrites configs cannot pass.
    """
    entries = {entry.get("id"): entry for entry in body["entries"]}
    if sorted(entries) != sorted(POOL_ENTRIES):
        raise AssertionError(
            "%s listed ids %r, expected %r"
            % (label, sorted(entries), sorted(POOL_ENTRIES))
        )
    for vm_id, fixture in POOL_ENTRIES.items():
        entry = entries[vm_id]
        for field in ("id", "name", "path", "toml", "source"):
            if field not in entry:
                raise AssertionError("%s entry %d had no %s: %r" % (label, vm_id, field, entry))
        # Every entry says which folder it came from, which is what makes a
        # config in the second folder traceable instead of anonymous.
        if entry["source"] != body["directory"]:
            raise AssertionError(
                "%s entry %d came from %r, expected %r"
                % (label, vm_id, entry["source"], body["directory"])
            )
        expected_toml = fixture_text(fixture)
        if entry["toml"] != expected_toml:
            raise AssertionError(
                "%s entry %d returned a TOML body that differs from %s"
                % (label, vm_id, fixture)
            )
        if not isinstance(entry["name"], str) or not entry["name"]:
            raise AssertionError("%s entry %d had no name: %r" % (label, vm_id, entry))
    print(
        "  pool http probe: %s -> ids %r with TOML verbatim from sh/"
        % (label, sorted(entries))
    )


def check_pool_issue(label, body):
    """Assert the unusable fixture is reported with its kind and path."""
    issues = [
        issue
        for issue in body["issues"]
        if isinstance(issue, dict) and issue.get("path", "").endswith(BROKEN_ENTRY)
    ]
    if len(issues) != 1:
        raise AssertionError(
            "%s reported %d issues for %s, expected 1: %r"
            % (label, len(issues), BROKEN_ENTRY, body["issues"])
        )
    issue = issues[0]
    check("%s issue kind" % label, issue.get("kind"), "invalid-toml")
    if not isinstance(issue.get("detail"), str) or not issue["detail"]:
        raise AssertionError("%s issue had no detail text: %r" % (label, issue))
    print("  pool http probe: %s -> %s reported as %r" % (label, BROKEN_ENTRY, issue["kind"]))


def check_folder_browsing():
    """Browsing lists folders as folders and configs as parsed candidates.

    Both halves matter: a folder reported as an unreadable file is a browse that
    cannot be walked, and a config listed as a folder is a browse that cannot be
    used. A directory that is not there is a visible empty listing with a reason,
    not a failed request.
    """
    status, body = get("/api/vms/browse?path=/usr", "GET /api/vms/browse?path=/usr")
    expect_status("GET /api/vms/browse?path=/usr", status, 200)
    check("browse path", body.get("path"), "/usr")
    check("browse parent", body.get("parent"), "/")
    listed = {item.get("path"): item.get("name") for item in body.get("directories", [])}
    if "/usr/bin" not in listed:
        raise AssertionError("browse did not list /usr/bin as a folder: %r" % (body,))
    for issue in body.get("issues", []):
        if issue.get("path") == "/usr/bin":
            raise AssertionError(
                "browse reported the pool folder as unusable (%s): %r"
                % (issue.get("kind"), issue)
            )
    print("  pool http probe: GET /api/vms/browse?path=/usr -> %r" % sorted(listed))

    # The pool folder itself holds the case's fixtures, so browsing it must
    # offer the same startable ids the pool lists.
    status, body = get("/api/vms/browse?path=" + urllib.parse.quote(POOL_DIRECTORY), "GET pool folder browse")
    expect_status("GET /api/vms/browse?path=/usr/bin", status, 200)
    check("browse has no subdirectories", body.get("directories"), [])
    check(
        "browse lists the pooled ids",
        sorted(entry.get("id") for entry in body.get("entries", [])),
        sorted(POOL_ENTRIES),
    )
    check(
        "browse reports the unusable file",
        sorted(issue.get("kind") for issue in body.get("issues", [])),
        ["invalid-toml"],
    )

    status, body = get(
        "/api/vms/browse?path=/no/such/directory",
        "GET /api/vms/browse?path=/no/such/directory",
    )
    expect_status("GET /api/vms/browse?path=/no/such/directory", status, 200)
    check("absent folder has no entries", body.get("entries"), [])
    check(
        "absent folder reports why",
        [issue.get("kind") for issue in body.get("issues", [])],
        ["directory-unavailable"],
    )


def check_config_inputs():
    """Creating from a path and writing to the pool reject what they cannot use.

    Only refusals are exercised here: a valid save would add a file to the case's
    pool directory and change what every later phase lists, and the completed path
    is already covered by `sh/` provisioning. The refusals are the part that must
    not regress — a config path that is not there and a pool name that could
    escape its directory alike have to be errors.
    """
    status, _ = request(
        "POST", "/api/vms/create", json.dumps({"path": "/no/such/config.toml"})
    )
    expect_status("POST /api/vms/create (absent path)", status, 400)

    # A directory is not a config either: the path form reads a file.
    status, _ = request("POST", "/api/vms/create", json.dumps({"path": "/usr/bin"}))
    expect_status("POST /api/vms/create (directory path)", status, 400)

    status, _ = request("POST", "/api/vms/create", json.dumps({}))
    expect_status("POST /api/vms/create (no body fields)", status, 400)

    valid_toml = fixture_text(POOL_ENTRIES[FIRST_VM_ID])
    for name in ("", "guest", "../escape.toml", ".hidden.toml"):
        status, _ = request(
            "POST", "/api/vms/pool", json.dumps({"name": name, "toml": valid_toml})
        )
        expect_status("POST /api/vms/pool (name %r)" % name, status, 400)
    status, _ = request(
        "POST",
        "/api/vms/pool",
        json.dumps({"name": "broken.toml", "toml": "base = { id = 1,"}),
    )
    expect_status("POST /api/vms/pool (unparsable toml)", status, 400)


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
    print("  pool http probe: %s -> %r" % (label, sorted(routes)))
    return routes


def request_status(method, path):
    """One request, returning only the status.

    The link check asks whether a route answers the method it declares, so the
    body is not parsed: an empty `POST` body is refused by the JSON extractor
    with a plain-text 4xx, which is still a registered route answering. Transport
    errors are retried while the guest server is busy.
    """
    deadline = time.monotonic() + POLL_DEADLINE
    while True:
        request = urllib.request.Request(BASE + path, method=method)
        try:
            with urllib.request.urlopen(request, timeout=REQUEST_TIMEOUT) as response:
                return response.status
        except urllib.error.HTTPError as error:
            return error.code
        except (OSError, urllib.error.URLError) as error:
            if time.monotonic() > deadline:
                raise AssertionError("%s %s never answered: %s" % (method, path, error))
            time.sleep(POLL_INTERVAL)


def check_manifest_links(panels):
    """Assert every declared link is served, not merely declared.

    A link whose method its route does not implement answers 405, so calling
    each declared link is what makes the declaration falsifiable: a table entry
    whose method and route disagree cannot pass. `{id}` is filled with a VM id
    this probe never creates and `{endpoint}` with the management lane, so every
    call stays side-effect free.
    """
    calls = 0
    for panel in panels:
        links = panel.get("links")
        if not isinstance(links, list) or not links:
            raise AssertionError("manifest panel %r declared no links" % (panel,))
        for link in links:
            if not link.get("name") or not link.get("verb"):
                raise AssertionError("manifest link had no name/verb: %r" % (link,))
            path = link["href"].replace("{id}", "4242").replace("{endpoint}", "axvisor")
            status = request_status(link["method"], path)
            if status == 405:
                raise AssertionError(
                    "%s link %s %s is declared but not served"
                    % (panel.get("kind"), link["method"], path)
                )
            calls += 1
    print("  pool http probe: manifest links all served (%d)" % calls)


def check_manifest():
    """Assert the capability declaration describes this build.

    The case builds the unified `web` feature with the dashboard enabled, so all
    five panels are declared. Every declared panel is checked against the route
    that backs it, so the manifest cannot drift from the router.
    """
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
    for kind, route in (("vms", "/api/vms"), ("console", "/api/consoles")):
        if kind in declared:
            status, _ = get(route, "%s backing route" % kind)
            expect_status("%s panel backing route %s" % (kind, route), status, 200)
    for panel in panels:
        if not isinstance(panel.get("title"), str) or not panel["title"]:
            raise AssertionError("manifest panel had no title: %r" % (panel,))
        if not isinstance(panel.get("root"), str) or not panel["root"]:
            raise AssertionError("manifest panel had no root: %r" % (panel,))
    check_manifest_links(panels)


class WebSocket:
    """Small RFC 6455 client sufficient for the in-guest socket checks."""

    def __init__(self, stream, buffered):
        self.stream = stream
        self.buffered = buffered

    def recv_exact(self, length, deadline):
        while len(self.buffered) < length:
            # The upgrade response or the previous read may already contain
            # frame bytes. Wait on the socket only for bytes still missing.
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("timed out waiting for WebSocket frame")
            ready, _, _ = select.select([self.stream], [], [], remaining)
            if not ready:
                raise TimeoutError("timed out waiting for WebSocket frame")
            chunk = self.stream.recv(length - len(self.buffered))
            if not chunk:
                raise AssertionError("WebSocket closed while receiving a frame")
            self.buffered += chunk
        output = self.buffered[:length]
        self.buffered = self.buffered[length:]
        return output

    def recv_frame(self, deadline):
        first, second = self.recv_exact(2, deadline)
        opcode = first & 0x0F
        length = second & 0x7F
        if length == 126:
            length = struct.unpack("!H", self.recv_exact(2, deadline))[0]
        elif length == 127:
            length = struct.unpack("!Q", self.recv_exact(8, deadline))[0]
        if second & 0x80:
            mask = self.recv_exact(4, deadline)
            payload = bytes(
                byte ^ mask[index % 4]
                for index, byte in enumerate(self.recv_exact(length, deadline))
            )
        else:
            payload = self.recv_exact(length, deadline)
        return opcode, payload

    def send_binary(self, payload):
        # The cleanup command fits in a short WebSocket frame.
        if len(payload) >= 126:
            raise ValueError("cleanup command exceeds the short WebSocket frame limit")
        mask = os.urandom(4)
        masked = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
        self.stream.sendall(bytes([0x82, 0x80 | len(payload)]) + mask + masked)

    def close(self):
        self.stream.close()


def open_websocket(path):
    """Upgrade one WebSocket route from the probe's own origin."""
    parsed = urllib.parse.urlsplit(BASE)
    host = parsed.hostname
    port = parsed.port or 80
    key = base64.b64encode(os.urandom(16)).decode("ascii")
    stream = socket.create_connection((host, port), timeout=REQUEST_TIMEOUT)
    stream.settimeout(REQUEST_TIMEOUT)
    handshake = (
        "GET %s HTTP/1.1\r\n"
        "Host: %s:%d\r\n"
        "Origin: %s\r\n"
        "Upgrade: websocket\r\n"
        "Connection: Upgrade\r\n"
        "Sec-WebSocket-Version: 13\r\n"
        "Sec-WebSocket-Key: %s\r\n\r\n"
    ) % (path, host, port, BASE, key)
    stream.sendall(handshake.encode("ascii"))
    response = b""
    while b"\r\n\r\n" not in response:
        chunk = stream.recv(4096)
        if not chunk:
            raise AssertionError("%s closed during the WebSocket upgrade" % path)
        response += chunk
    response_head, buffered = response.split(b"\r\n\r\n", 1)
    if not response_head.startswith(b"HTTP/1.1 101"):
        raise AssertionError("%s upgrade returned %r" % (path, response_head))
    print("  pool http probe: %s upgrade -> 101" % path)
    return WebSocket(stream, buffered)


def expect_websocket(path):
    """Assert one console route upgrades, then close it again.

    This is the cheapest proof that a declared `console`/`shell` panel is backed
    by a real socket in this build.
    """
    websocket = open_websocket(path)
    websocket.close()


def read_json_frame(websocket, deadline):
    """Read buffered or incoming frame bytes under one absolute deadline."""
    opcode, payload = websocket.recv_frame(deadline)
    if opcode == 8:
        raise AssertionError("event socket closed while waiting for a frame")
    if opcode not in (1, 2):
        raise AssertionError("event socket sent unexpected opcode %d" % opcode)
    return json.loads(payload.decode("utf-8"))


def expect_frame(predicate, description):
    """Read frames until `predicate(frame)` holds, or fail on the deadline."""
    deadline = time.monotonic() + EVENT_TIMEOUT
    seen = []
    while True:
        try:
            frame = read_json_frame(EVENTS_SOCKET, deadline)
        except TimeoutError:
            raise AssertionError(
                "no event matched %s within %.0fs; frames seen: %r"
                % (description, EVENT_TIMEOUT, seen)
            )
        seen.append(frame)
        if predicate(frame):
            print("  pool http probe: event %s -> %r" % (description, frame))
            return frame


def vm_status(body):
    if not isinstance(body, dict) or not isinstance(body.get("status"), str):
        raise AssertionError("VM detail response had no status: %r" % (body,))
    return body["status"]


def poll_vm_status(vm_id, expected):
    """Poll `GET /api/vms/{id}` until it reports `expected`.

    `start` waits for the lifecycle operation to complete, and the running state
    is still observed through the detail endpoint. A transition that never
    arrives fails on the poll deadline.
    """
    start = time.monotonic()
    last = None
    while True:
        if time.monotonic() - start > POLL_DEADLINE:
            raise AssertionError(
                "VM[%d] never reached %s within %.0fs (last %r)"
                % (vm_id, expected, POLL_DEADLINE, last)
            )
        status, body = get("/api/vms/%d" % vm_id, "VM[%d] detail" % vm_id)
        if status == 200:
            last = vm_status(body)
            if last == expected:
                print("  pool http probe: VM[%d] -> status %s" % (vm_id, expected))
                return body
        time.sleep(POLL_INTERVAL)


def check_guest_ran(vm_id):
    """Poll until the guest has entered the vCPU run loop at least once.

    `guest_entry_count` is incremented by the hypervisor only after a successful
    guest entry, so this distinguishes a started guest from a status transition
    that made no guest progress. It must be polled, not read once, because the
    completed HTTP action does not itself prove guest execution. A guest that
    never enters fails on the poll deadline.
    """
    start = time.monotonic()
    last = None
    while True:
        if time.monotonic() - start > POLL_DEADLINE:
            raise AssertionError(
                "VM[%d] guest_entry_count never reached 1 within %.0fs (last report %r)"
                % (vm_id, POLL_DEADLINE, last)
            )
        status, body = get("/api/vms/%d" % vm_id, "VM[%d] detail" % vm_id)
        if status == 200 and isinstance(body, dict):
            last = body.get("guest_entry_count")
            if isinstance(last, int) and last >= 1:
                print("  pool http probe: VM[%d] -> guest_entry_count %d" % (vm_id, last))
                return
        time.sleep(POLL_INTERVAL)


def start_vm(vm_id, expected_body_status="running"):
    """Start one pool entry through the control API and verify it runs."""
    try:
        status, body = request("POST", "/api/vms/%d/start" % vm_id)
        expect_status("POST /api/vms/%d/start" % vm_id, status, 200)
        check("POST /api/vms/%d/start status" % vm_id, vm_status(body), expected_body_status)
    except RuntimeError as error:
        # Creating the guest synchronously (kernel image read from the host
        # filesystem, VM build, vCPU start) can outlast the request timeout, so
        # a lost response does not mean the request was refused. Decide by the
        # resulting state instead: the VM has to appear and run, or the poll
        # below fails on its deadline.
        print("  pool http probe: POST /api/vms/%d/start -> no response (%s); checking state" % (vm_id, error))
    poll_vm_status(vm_id, "running")
    check_guest_ran(vm_id)


def create_vm(toml):
    """Create one VM from a TOML body, asserting it completed."""
    status, body = request("POST", "/api/vms/create", body=json.dumps({"toml": toml}))
    expect_status("POST /api/vms/create (id %s)" % _toml_id(toml), status, 200)
    return body


def _toml_id(toml):
    """Read `base.id` out of a generated config for labelling only."""
    for line in toml.splitlines():
        if line.startswith("id = "):
            return int(line.split("=", 1)[1].strip())
    return "?"


def close_vm(vm_id):
    """Close one guest: `delete` is the close action, not `stop`."""
    try:
        status, _ = request("DELETE", "/api/vms/%d" % vm_id)
        expect_status("DELETE /api/vms/%d" % vm_id, status, 204)
    except RuntimeError as error:
        print(
            "  pool http probe: DELETE /api/vms/%d -> no response (%s); checking state"
            % (vm_id, error)
        )
    # A lost response also covers the case where the delete completed: the
    # registry has to show the VM gone either way.
    poll_vm_gone(vm_id)


def poll_vm_gone(vm_id):
    """Poll `GET /api/vms/{id}` until it returns 404."""
    start = time.monotonic()
    last = None
    while True:
        if time.monotonic() - start > POLL_DEADLINE:
            raise AssertionError(
                "VM[%d] was still registered within %.0fs (last status %r)"
                % (vm_id, POLL_DEADLINE, last)
            )
        status, _ = get("/api/vms/%d" % vm_id, "VM[%d] detail" % vm_id)
        if status == 404:
            print("  pool http probe: GET /api/vms/%d after delete -> 404" % vm_id)
            return
        last = status
        time.sleep(POLL_INTERVAL)


def list_report(label, *, retry=True):
    """Fetch `GET /api/vms` and return {id: status} for the registered VMs."""
    if retry:
        status, body = get("/api/vms", label)
    else:
        status, body = request("GET", "/api/vms")
    expect_status(label, status, 200)
    if not isinstance(body, list):
        raise AssertionError("%s did not return a JSON array: %r" % (label, body))
    report = {}
    for item in body:
        if not isinstance(item, dict):
            raise AssertionError("%s listed a non-object entry: %r" % (label, item))
        report[item.get("id")] = item.get("status")
    print("  pool http probe: %s -> %r" % (label, report))
    return report


EVENTS_SOCKET = None


def phase_pool():
    """The pool is a candidate list: nothing in it is created at startup."""
    check("VM registry at startup", list_report("GET /api/vms"), {})
    check("console routes at startup", sorted(console_routes("GET /api/consoles")), ["axvisor"])

    pool = pool_body("GET /api/vms/pool")
    check("pool directory", pool["directory"], POOL_DIRECTORY)
    # Other builtin candidates may coexist, but each guest started by this
    # contract must resolve from the dynamic pool, never from builtin fallback.
    builtin_ids = sorted(entry["id"] for entry in pool["builtin"])
    check("builtin catalog IDs", builtin_ids, EXPECTED_BUILTIN_IDS)
    if set(builtin_ids).intersection(POOL_VM_IDS):
        raise AssertionError("dynamic pool guests must not have builtin candidates")
    # The read sources are the folder a config is written to and, last, the guest
    # tree: a config anywhere under the tree is a candidate, and the write folder
    # is read first so it keeps precedence for a taken id.
    check("pool folders", pool["sources"], [POOL_DIRECTORY, "/guest"])
    check_pool_matches_fixtures("GET /api/vms/pool", pool)
    check_pool_issue("GET /api/vms/pool", pool)
    check_folder_browsing()
    check_config_inputs()

    # An id that is neither registered nor pooled is unknown, not created.
    status, _ = request("POST", "/api/vms/99/start")
    expect_status("POST /api/vms/99/start", status, 404)


def phase_lifecycle():
    """Start-on-demand, duplicate start, coexistence, close and restart."""
    start_vm(FIRST_VM_ID)
    # The guest console lane follows the registry, not a startup snapshot.
    routes = console_routes("GET /api/consoles after start 1")
    check("console routes after start 1", sorted(routes), ["axvisor", f"vm-{FIRST_VM_ID}"])
    check("guest console name", routes[f"vm-{FIRST_VM_ID}"], "pool-guest-1")
    # A declared console panel must be backed by a socket a browser can open.
    expect_websocket(f"/ws/vm-{FIRST_VM_ID}")

    status, _ = request("POST", f"/api/vms/{FIRST_VM_ID}/start")
    expect_status(f"POST /api/vms/{FIRST_VM_ID}/start (running)", status, 409)

    start_vm(SECOND_VM_ID)
    start_vm(THIRD_VM_ID)
    check(
        "three pooled guests running",
        list_report("GET /api/vms"),
        {FIRST_VM_ID: "running", SECOND_VM_ID: "running", THIRD_VM_ID: "running"},
    )
    check(
        "three guest consoles",
        sorted(console_routes("GET /api/consoles after starts")),
        ["axvisor", f"vm-{FIRST_VM_ID}", f"vm-{SECOND_VM_ID}", f"vm-{THIRD_VM_ID}"],
    )

    # Starting is not consuming: every entry is still a candidate.
    body = pool_body("GET /api/vms/pool after starts")
    check_pool_matches_fixtures("GET /api/vms/pool after starts", body)


def phase_events():
    """The event channel follows the same create/close cycle."""
    global EVENTS_SOCKET
    EVENTS_SOCKET = open_websocket("/ws/events")
    snapshot = read_json_frame(EVENTS_SOCKET, time.monotonic() + EVENT_TIMEOUT)
    check("event snapshot type", snapshot.get("type"), "snapshot")
    check(
        "event snapshot list",
        {vm["id"]: vm["status"] for vm in snapshot.get("vms", [])},
        {FIRST_VM_ID: "running", SECOND_VM_ID: "running", THIRD_VM_ID: "running"},
    )

    # Close one guest and start it again from the same entry: this is the
    # repeated start/close cycle the pool exists for, observed through both the
    # REST list and the event socket.
    close_vm(SECOND_VM_ID)
    expect_frame(
        lambda frame: frame.get("type") == "removed" and frame.get("id") == SECOND_VM_ID,
        "removed VM[2]",
    )
    check(
        "registry after closing one guest",
        list_report("GET /api/vms after close"),
        {FIRST_VM_ID: "running", THIRD_VM_ID: "running"},
    )
    check(
        "console routes after close",
        sorted(console_routes("GET /api/consoles after close")),
        ["axvisor", f"vm-{FIRST_VM_ID}", f"vm-{THIRD_VM_ID}"],
    )
    body = pool_body("GET /api/vms/pool after close")
    check_pool_matches_fixtures("GET /api/vms/pool after close", body)

    start_vm(SECOND_VM_ID)
    expect_frame(
        lambda frame: frame.get("type") == "created" and frame.get("id") == SECOND_VM_ID,
        "created VM[2]",
    )
    EVENTS_SOCKET.close()
    EVENTS_SOCKET = None


def phase_lane_limit():
    """A full console lane table refuses the start instead of hiding it."""
    # Start from an empty registry so the lane arithmetic is exact: eight
    # fillers take all eight guest lanes and the ninth guest is refused. The
    # guests from the earlier phases have to go first, otherwise the fillers
    # would consume the lanes they still hold.
    for vm_id in POOL_VM_IDS:
        close_vm(vm_id)
    check(
        "VM registry before filling the lanes",
        list_report("GET /api/vms before filling lanes"),
        {},
    )

    fillers = [FILLER_ID_BASE + index for index in range(GUEST_CONSOLE_LANES)]
    for vm_id in fillers:
        create_vm(FILLER_TOML.format(vm_id=vm_id))
    check(
        "console lanes are full",
        len(console_routes("GET /api/consoles with full lanes")),
        GUEST_CONSOLE_LANES + 1,
    )

    # Every lane is taken by a VM that never runs, so starting a pool entry has
    # to fail with the resource-exhaustion status, and the failed creation must
    # not leave the VM behind.
    status, _ = request("POST", f"/api/vms/{FIRST_VM_ID}/start")
    expect_status(f"POST /api/vms/{FIRST_VM_ID}/start (no lane left)", status, 503)
    status, _ = get(f"/api/vms/{FIRST_VM_ID}", "VM[1] after the refused start")
    expect_status("GET /api/vms/1 after the refused start", status, 404)

    # Closing one guest frees exactly its lane for the next start.
    close_vm(fillers[0])
    start_vm(FIRST_VM_ID)
    check(
        "console routes after the lane was freed",
        sorted(console_routes("GET /api/consoles after freeing a lane")),
        ["axvisor", f"vm-{FIRST_VM_ID}"] + ["vm-%d" % vm_id for vm_id in fillers[1:]],
    )

    close_vm(FIRST_VM_ID)
    for vm_id in fillers[1:]:
        close_vm(vm_id)
    check("VM registry after closing all guests", list_report("GET /api/vms after close all"), {})
    check(
        "console routes after closing all guests",
        sorted(console_routes("GET /api/consoles after close all")),
        ["axvisor"],
    )
    body = pool_body("GET /api/vms/pool at the end")
    check_pool_matches_fixtures("GET /api/vms/pool at the end", body)


def check_dashboard():
    """The dashboard is served in this build too (`web-ui` plus unified `web`).

    This case is about the pool, not about the UI, so the check is deliberately
    minimal: the shell resolves and the page it serves is the embedded bundle
    rather than a directory listing or a 404. The dashboard's own contract is
    asserted by the `qemu-web-ui` case.
    """
    # Raw on purpose: `get()` parses JSON, and this response is HTML.
    deadline = time.monotonic() + POLL_DEADLINE
    while True:
        try:
            with urllib.request.urlopen(BASE + "/", timeout=REQUEST_TIMEOUT) as resp:
                expect_status("GET / (dashboard shell)", resp.status, 200)
                body = resp.read()
            break
        except urllib.error.HTTPError as error:
            raise AssertionError("GET / (dashboard shell) returned %d" % error.code)
        except (urllib.error.URLError, OSError) as error:
            if time.monotonic() >= deadline:
                raise AssertionError("GET / (dashboard shell) failed: %s" % error)
            time.sleep(POLL_INTERVAL)
    for marker in (b'<div id="root">', b"/assets/"):
        if marker not in body:
            raise AssertionError("dashboard shell is missing %r" % marker)
    print("  pool http probe: GET / -> embedded dashboard shell")


def remove_prepared_configs(shell):
    """Use the browser shell: the file API cannot unlink placed files."""
    paths = {f"/pool/{name}" for name in (*POOL_ENTRIES.values(), BROKEN_ENTRY)}
    deadline = time.monotonic() + REQUEST_TIMEOUT
    opcode, greeting = shell.recv_frame(deadline)
    if opcode not in (1, 2) or not greeting.startswith(b"Welcome to AxVisor Browser Shell!"):
        raise AssertionError("missing browser shell greeting: %r" % greeting)
    shell.send_binary(("rm -f " + " ".join(sorted(paths)) + "\r").encode("ascii"))
    output = b""
    while not re.search(rb"\naxvisor:[^\r\n]*\$ ", output):
        opcode, payload = shell.recv_frame(deadline)
        if opcode == 8:
            raise AssertionError("browser shell closed during config cleanup")
        if opcode in (1, 2):
            output += payload
    errors = [line for line in output.splitlines() if line.startswith(b"rm:")]
    check("browser shell rm errors", errors, [])

    status, body = request("GET", "/api/vms/browse?path=/pool")
    expect_status("browse after pool cleanup", status, 200)
    check("browsed folder after pool cleanup", body["path"], "/pool")
    directory_errors = [issue for issue in body["issues"] if issue["path"] == "/pool"]
    check("pool directory read errors", directory_errors, [])
    remaining = {item["path"] for item in body["files"] + body["directories"]}
    check("prepared configs remaining", sorted(paths & remaining), [])


def cleanup_pool(shell, owns_registry_ids):
    errors = []
    try:
        if EVENTS_SOCKET is not None:
            try:
                EVENTS_SOCKET.close()
            except OSError as exc:
                errors.append("close event socket: %s" % exc)

        # Never sweep the candidate IDs if the registry cannot be read. A
        # transport failure aborts cleanup rather than retrying on a dead API.
        if owns_registry_ids:
            owned_ids = set(POOL_VM_IDS) | set(
                range(FILLER_ID_BASE, FILLER_ID_BASE + GUEST_CONSOLE_LANES)
            )
            try:
                registered = list_report("registry before cleanup", retry=False)
            except AssertionError as exc:
                errors.append("list registry before cleanup: %s" % exc)
                registered = {}
            for vm_id in sorted(owned_ids.intersection(registered)):
                status, _ = request("DELETE", f"/api/vms/{vm_id}")
                if status not in (204, 404):
                    errors.append("DELETE /api/vms/%d returned %d" % (vm_id, status))

        # Only general owns copies in /pool. Never unlink source assets in
        # the standalone profile's /usr/bin.
        if POOL_DIRECTORY == "/pool":
            try:
                if shell is None:
                    shell = open_websocket("/ws/axvisor")
                remove_prepared_configs(shell)
            except AssertionError as exc:
                errors.append("remove prepared configs: %s" % exc)

        try:
            registry = list_report("GET /api/vms after pool cleanup", retry=False)
            check("registry after pool cleanup", registry, {})
        except AssertionError as exc:
            errors.append("verify registry after cleanup: %s" % exc)
    finally:
        if shell is not None:
            try:
                shell.close()
            except OSError as exc:
                errors.append("close browser shell: %s" % exc)

    if errors:
        raise AssertionError("; ".join(errors))


def cleanup_timed_out(_signum, _frame):
    raise RuntimeError(f"shared {CLEANUP_BUDGET:g}s cleanup deadline exceeded")


def cleanup_with_budget(shell, owns_registry_ids):
    # The mixed serial/HTTP runner requires Unix. A real timer also bounds
    # blocking reads that keep receiving data without hitting a socket timeout.
    previous_handler = signal.signal(signal.SIGALRM, cleanup_timed_out)
    try:
        signal.setitimer(signal.ITIMER_REAL, CLEANUP_BUDGET)
        cleanup_pool(shell, owns_registry_ids)
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous_handler)


def main():
    shell = None
    owns_registry_ids = False
    completed = []
    stage = "startup"
    try:
        poll_ready()
        check_dashboard()
        check_manifest()
        shell = open_websocket("/ws/axvisor")
        completed.append(stage)
        stage = "pool inputs"
        phase_pool()
        owns_registry_ids = True
        completed.append(stage)
        for stage, phase in (
            ("VM lifecycle", phase_lifecycle),
            ("WebSocket events", phase_events),
            ("console lane limit", phase_lane_limit),
        ):
            phase()
            completed.append(stage)
    except BaseException as exc:
        verdict = "FAILED" if isinstance(exc, AssertionError) else "ERROR"
        print(
            f"  pool http probe: {verdict} during {stage}: {exc}; "
            f"completed phases: {', '.join(completed) or 'none'}; cleanup not yet verified",
            file=sys.stderr,
            flush=True,
        )
        sys.stdout.flush()
        raise
    finally:
        # If prepare fails after copying some files, this probe never starts.
        # Fail-stop discards the QEMU snapshot and registry without running
        # another member. Once started, the probe owns its sockets and cleanup.
        probe_failed = sys.exc_info()[0] is not None
        try:
            cleanup_with_budget(shell, owns_registry_ids)
        except Exception as exc:
            print(
                f"  pool http probe: CLEANUP INCOMPLETE/UNVERIFIED: {exc}",
                file=sys.stderr,
                flush=True,
            )
            if not probe_failed:
                raise
        else:
            if probe_failed:
                print("  pool http probe: cleanup verified after probe failure", flush=True)
    print("  pool http probe: PASS")


if __name__ == "__main__":
    try:
        main()
    except AssertionError:
        sys.exit(1)
    except Exception:
        sys.exit(2)
