"""Event-assisted REST postconditions for standalone host probes."""

import re
import time
from contextlib import contextmanager


# Events are sampled diffs, not a reliable operation log. A dropped/coalesced
# notification must not strand a transition whose authoritative state is ready.
RECHECK_INTERVAL = 0.1
EVENT_RESYNC_INTERVAL = 1.0


def lifecycle_target(method, path):
    if method == "POST" and path == "/api/vms/create":
        # Create leaves an unstarted VM ready. Lazy start instead targets
        # running directly; its intermediate ready state need not be observed.
        return None, "ready"
    match = re.fullmatch(r"/api/vms/(\d+)(?:/(start|resume|pause|stop))?", path)
    if match is None:
        return None
    vm_id, action = match.groups()
    if method == "DELETE" and action is None:
        return int(vm_id), None
    if method == "POST" and action:
        return int(vm_id), {
            "start": "running", "resume": "running",
            "pause": "paused", "stop": "stopped",
        }[action]
    return None


def wait_state(request, vm_id, expected, deadline, websocket=None, read_frame=None):
    """Only REST can prove success; matching events advance the next read."""
    last = None
    while time.monotonic() < deadline:
        try:
            last = request("GET", "/api/vms/%d" % vm_id)
        except RuntimeError as error:
            last = str(error)
        else:
            status, body = last
            if expected is None and status == 404:
                print("  http progress: VM[%d] -> gone (REST 404)" % vm_id)
                return body
            if (expected is not None and status == 200
                    and isinstance(body, dict) and body.get("status") == expected):
                print("  http progress: VM[%d] -> %s (REST 200)" % (vm_id, expected))
                return body

        if websocket is None:
            # Counters and other conditions without an event source need
            # bounded retries; the next observation, not elapsed time, proves
            # success. Do not busy-loop or disguise this delay as socket I/O.
            time.sleep(min(RECHECK_INTERVAL, max(0, deadline - time.monotonic())))
            continue

        # Prefer a matching notification. Only a full window without a match
        # (longer than the watcher's 250ms sample) triggers fallback.
        recheck = min(deadline, time.monotonic() + EVENT_RESYNC_INTERVAL)
        while time.monotonic() < recheck:
            # Readers block under this deadline and retain incomplete frames.
            # Unrelated frames neither advance REST nor extend the window.
            try:
                frame = read_frame(websocket, recheck)
            except TimeoutError:
                # A shorter socket timeout must not shorten the resync window.
                continue
            if frame.get("id") != vm_id:
                continue
            if expected is None:
                matched = frame.get("type") == "removed"
            else:
                matched = (frame.get("type") in ("created", "status")
                           and frame.get("status") == expected)
            if matched:
                break
    raise AssertionError(
        "VM[%d] never reached %r before the transition deadline; last REST: %r"
        % (vm_id, expected, last)
    )


@contextmanager
def actions(request, open_events, read_frame, budget):
    """Own one event channel for the adjacent actions of one probe scope.

    The channel is subscribed, and its snapshot validated, before the scope's
    first action; it is closed on every exit path. The yielded function only
    issues an action and compares it against authoritative REST reads, so a
    frame left over from an earlier action can advance the next read but can
    never fake a completed transition. Explicit event-contract assertions keep
    their own socket; this reader is only a wakeup aid and never consumes
    their evidence.
    """
    websocket = open_events()
    try:
        snapshot = read_frame(websocket, time.monotonic() + budget)
        if snapshot.get("type") != "snapshot" or not isinstance(snapshot.get("vms"), list):
            raise AssertionError("expected initial event snapshot, got %r" % snapshot)

        def act(method, path, *args, with_detail=False, **kwargs):
            target = lifecycle_target(method, path)
            result = request(method, path, *args, **kwargs)
            if target is None:
                return (*result, None) if with_detail else result
            status, body = result
            detail = None
            if 200 <= status < 300:
                vm_id, expected = target
                if vm_id is None:
                    if not isinstance(body, dict) or not isinstance(body.get("id"), int):
                        raise AssertionError("create response has no VM id: %r" % body)
                    vm_id = body["id"]
                # Completion-awaited HTTP routes have their own request timeout.
                # Preserve the separate postcondition budget used by the probes.
                detail = wait_state(
                    request, vm_id, expected, time.monotonic() + budget,
                    websocket, read_frame,
                )
            # Return the just-verified observation explicitly, never as a cache:
            # another action can invalidate both status and per-run counters.
            return (*result, detail) if with_detail else result

        yield act
    finally:
        websocket.close()
