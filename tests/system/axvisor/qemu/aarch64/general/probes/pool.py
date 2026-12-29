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
    POST   /api/vms/create × 6     -> 200             (2 running guests + 6 fillers fill every lane)
    GET    /api/consoles           -> 200              (8 guests + management)
    POST   /api/vms/1/start        -> 503             (no console lane left)
    GET    /api/vms/1              -> 404             (and no half-created VM behind it)
    DELETE /api/vms/{filler}       -> 204             (frees one lane)
    POST   /api/vms/1/start        -> 200 running     (the freed lane is reusable)
    DELETE /api/vms/{1,2,3,filler×5}   -> 204             (close everything)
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

import json
import os
from pathlib import Path
import re
import signal
import sys
import time
import urllib.parse

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "common"))
from http_client import HttpClient
import websocket_client
import web_contract
import event_progress

BASE = os.environ.get("AXVISOR_HTTP_BASE", "http://127.0.0.1:8080").rstrip("/")
CASE_DIR = os.environ.get(
    "AXVISOR_HTTP_CASE_DIR", os.path.dirname(os.path.abspath(__file__))
)
CONNECT_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_CONNECT_TIMEOUT", "120"))
REQUEST_TIMEOUT = float(os.environ.get("AXVISOR_HTTP_REQUEST_TIMEOUT", "5"))
# Deadline for VM state transitions (boot, delete): stays well below the case
# `timeout` (600s) so a stuck transition fails on the probe, not on QEMU.
POLL_DEADLINE = 120.0
POLL_INTERVAL = event_progress.RECHECK_INTERVAL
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
FILLER_VM_IDS = tuple(
    range(FILLER_ID_BASE, FILLER_ID_BASE + GUEST_CONSOLE_LANES - 2)
)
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


HTTP = HttpClient(BASE, REQUEST_TIMEOUT)

def _request(method, path, body=None):
    return HTTP.json(method, path, body)


def get(path, label):
    return HTTP.get(path, label, POLL_DEADLINE, POLL_INTERVAL)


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
    HTTP.poll_ready("/api/vms", CONNECT_TIMEOUT, POLL_INTERVAL)
    print("  pool http probe: guest management HTTP server reachable")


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


def check_config_inputs(request):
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

    valid_toml = fixture_text(POOL_ENTRIES[FIRST_VM_ID])
    for name in ("", "guest", "../escape.toml", ".hidden.toml"):
        status, _ = _request(
            "POST", "/api/vms/pool", json.dumps({"name": name, "toml": valid_toml})
        )
        expect_status("POST /api/vms/pool (name %r)" % name, status, 400)
    status, _ = _request(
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


def check_manifest_links(panels):
    web_contract.check_manifest_links(HTTP, panels, 'pool http probe', POLL_DEADLINE, POLL_INTERVAL)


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


def open_websocket(path):
    websocket = websocket_client.expect_upgrade(BASE, path, 101, REQUEST_TIMEOUT)
    print("  pool http probe: %s upgrade -> 101" % path)
    return websocket


def expect_websocket(path):
    """Assert one console route upgrades, then close it again.

    This is the cheapest proof that a declared `console`/`shell` panel is backed
    by a real socket in this build.
    """
    websocket = open_websocket(path)
    websocket.close()


read_json_frame = websocket_client.receive_text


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
    """Recheck authoritative state, including a lost action response."""
    return event_progress.wait_state(
        _request, vm_id, expected, time.monotonic() + POLL_DEADLINE
    )


def check_guest_ran(vm_id, detail):
    """Reuse only the observation from this start, then re-read if needed."""
    deadline = time.monotonic() + POLL_DEADLINE
    while True:
        if (isinstance(detail, dict) and detail.get("status") == "running"
                and isinstance(detail.get("guest_entry_count"), int)
                and detail["guest_entry_count"] >= 1):
            print("  pool http probe: VM[%d] -> guest_entry_count %d" % (vm_id, detail["guest_entry_count"]))
            return
        if time.monotonic() >= deadline:
            raise AssertionError("VM[%d] never entered the guest; last detail: %r" % (vm_id, detail))
        time.sleep(POLL_INTERVAL)
        status, detail = get("/api/vms/%d" % vm_id, "VM[%d] detail" % vm_id)
        expect_status("VM[%d] detail" % vm_id, status, 200)


def start_vm(vm_id, request=None, expected_body_status="running", *, event_contract=False):
    """Start one pool entry.

    Pass the scope's bound action, or `event_contract` to drive the action over
    the phase's own event socket and assert the frame contract. Never both.
    """
    if (request is None) == (not event_contract):
        raise AssertionError("start_vm needs a bound request or event_contract, not both")
    detail = None
    try:
        if event_contract:
            status, body = _request("POST", "/api/vms/%d/start" % vm_id)
        else:
            status, body, detail = request("POST", "/api/vms/%d/start" % vm_id, with_detail=True)
        expect_status("POST /api/vms/%d/start" % vm_id, status, 200)
        check("POST /api/vms/%d/start status" % vm_id, vm_status(body), expected_body_status)
    except RuntimeError as error:
        # Creating the guest synchronously (kernel image read from the host
        # filesystem, VM build, vCPU start) can outlast the request timeout, so
        # a lost response does not mean the request was refused. Decide by the
        # resulting state instead: the VM has to appear and run, or the poll
        # below fails on its deadline.
        print("  pool http probe: POST /api/vms/%d/start -> no response (%s); checking state" % (vm_id, error))
    if event_contract:
        expect_frame(
            lambda frame: frame.get("type") == "created" and frame.get("id") == vm_id,
            "created VM[%d]" % vm_id,
        )
    if detail is None:
        detail = poll_vm_status(vm_id, "running")
    check_guest_ran(vm_id, detail)


def create_vm(toml, request):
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


def close_vm(vm_id, request=None, *, event_contract=False):
    """Close one guest: `delete` is the close action, not `stop`.

    Pass the scope's bound action, or `event_contract` to drive the action over
    the phase's own event socket and assert the frame contract. Never both.
    """
    if (request is None) == (not event_contract):
        raise AssertionError("close_vm needs a bound request or event_contract, not both")
    needs_rest_check = event_contract
    try:
        if event_contract:
            status, _ = _request("DELETE", "/api/vms/%d" % vm_id)
        else:
            status, _ = request("DELETE", "/api/vms/%d" % vm_id)
        expect_status("DELETE /api/vms/%d" % vm_id, status, 204)
    except RuntimeError as error:
        print(
            "  pool http probe: DELETE /api/vms/%d -> no response (%s); checking state"
            % (vm_id, error)
        )
        needs_rest_check = True
    if event_contract:
        expect_frame(
            lambda frame: frame.get("type") == "removed" and frame.get("id") == vm_id,
            "removed VM[%d]" % vm_id,
        )
    if needs_rest_check:
        poll_vm_gone(vm_id)


def poll_vm_gone(vm_id):
    """A removed notification is not proof until REST returns 404."""
    return event_progress.wait_state(
        _request, vm_id, None, time.monotonic() + POLL_DEADLINE
    )


def list_report(label, *, retry=True):
    """Fetch `GET /api/vms` and return {id: status} for the registered VMs."""
    if retry:
        status, body = get("/api/vms", label)
    else:
        status, body = _request("GET", "/api/vms")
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


def phase_pool(request):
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
    check_config_inputs(request)

    # An id that is neither registered nor pooled is unknown, not created.
    status, _ = request("POST", "/api/vms/99/start")
    expect_status("POST /api/vms/99/start", status, 404)


def phase_lifecycle(request):
    """Start-on-demand, duplicate start, coexistence, close and restart."""
    start_vm(FIRST_VM_ID, request)
    # The guest console lane follows the registry, not a startup snapshot.
    routes = console_routes("GET /api/consoles after start 1")
    check("console routes after start 1", sorted(routes), ["axvisor", f"vm-{FIRST_VM_ID}"])
    check("guest console name", routes[f"vm-{FIRST_VM_ID}"], "pool-guest-1")
    # A declared console panel must be backed by a socket a browser can open.
    expect_websocket(f"/ws/vm-{FIRST_VM_ID}")

    status, _ = request("POST", f"/api/vms/{FIRST_VM_ID}/start")
    expect_status(f"POST /api/vms/{FIRST_VM_ID}/start (running)", status, 409)

    start_vm(SECOND_VM_ID, request)
    start_vm(THIRD_VM_ID, request)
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
    close_vm(SECOND_VM_ID, event_contract=True)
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

    start_vm(SECOND_VM_ID, event_contract=True)
    EVENTS_SOCKET.close()
    EVENTS_SOCKET = None


def phase_lane_limit(request):
    """A full console lane table refuses the start instead of hiding it."""
    # Keep the two running peers: they own real lanes too. Only the target
    # must be absent to prove a failed lazy create leaves no registry residue.
    close_vm(FIRST_VM_ID, request)
    existing = [SECOND_VM_ID, THIRD_VM_ID]
    check(
        "VM registry before filling the lanes",
        list_report("GET /api/vms before filling lanes"),
        {vm_id: "running" for vm_id in existing},
    )

    fillers = list(FILLER_VM_IDS)
    for vm_id in fillers:
        create_vm(FILLER_TOML.format(vm_id=vm_id), request)
    check(
        "console lanes are full",
        len(console_routes("GET /api/consoles with full lanes")),
        GUEST_CONSOLE_LANES + 1,
    )

    # Both running guests and unstarted fillers consume lanes. The failed
    # lazy create must return 503 without leaving a partial VM behind.
    status, _ = request("POST", f"/api/vms/{FIRST_VM_ID}/start")
    expect_status(f"POST /api/vms/{FIRST_VM_ID}/start (no lane left)", status, 503)
    status, _ = get(f"/api/vms/{FIRST_VM_ID}", "VM[1] after the refused start")
    expect_status("GET /api/vms/1 after the refused start", status, 404)

    # Closing one guest frees exactly its lane for the next start.
    close_vm(fillers[0], request)
    start_vm(FIRST_VM_ID, request)
    check(
        "console routes after the lane was freed",
        sorted(console_routes("GET /api/consoles after freeing a lane")),
        sorted(["axvisor", f"vm-{FIRST_VM_ID}"]
               + ["vm-%d" % vm_id for vm_id in existing + fillers[1:]]),
    )

    close_vm(FIRST_VM_ID, request)
    for vm_id in existing + fillers[1:]:
        close_vm(vm_id, request)
    check("VM registry after closing all guests", list_report("GET /api/vms after close all"), {})
    check(
        "console routes after closing all guests",
        sorted(console_routes("GET /api/consoles after close all")),
        ["axvisor"],
    )
    body = pool_body("GET /api/vms/pool at the end")
    check_pool_matches_fixtures("GET /api/vms/pool at the end", body)


def check_dashboard():
    """Pool smoke only; the shared UI case checks the full served asset graph."""
    deadline = time.monotonic() + POLL_DEADLINE
    while True:
        try:
            status, _, body = HTTP.raw_get("/")
            expect_status("GET / (dashboard shell)", status, 200)
            break
        except RuntimeError as error:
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

    status, body = _request("GET", "/api/vms/browse?path=/pool")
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
            owned_ids = set(POOL_VM_IDS) | set(FILLER_VM_IDS)
            try:
                registered = list_report("registry before cleanup", retry=False)
            except AssertionError as exc:
                errors.append("list registry before cleanup: %s" % exc)
                registered = {}
            for vm_id in sorted(owned_ids.intersection(registered)):
                status, _ = _request("DELETE", f"/api/vms/{vm_id}")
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
        # One channel serves the adjacent lifecycle actions of these phases; the
        # event-contract phase keeps its own socket for the frame assertions.
        with event_progress.actions(
            _request, lambda: open_websocket("/ws/events"), read_json_frame, POLL_DEADLINE
        ) as request:
            phase_pool(request)
            owns_registry_ids = True
            completed.append(stage)
            stage = "VM lifecycle"
            phase_lifecycle(request)
            completed.append(stage)
            stage = "WebSocket events"
            phase_events()
            completed.append(stage)
            stage = "console lane limit"
            phase_lane_limit(request)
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
