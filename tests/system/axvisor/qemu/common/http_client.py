"""HTTP transport for host probes; importing this module performs no I/O."""

import json
import time
import urllib.error
import urllib.request


class HttpClient:
    def __init__(self, base, request_timeout):
        self.base = base.rstrip("/")
        self.request_timeout = request_timeout

    def raw(self, method, path, headers=None, body=None, timeout=None):
        """Preserve bytes and case-insensitive headers, including error replies."""
        request = urllib.request.Request(
            self.base + path, data=body, headers=headers or {}, method=method
        )
        try:
            response = urllib.request.urlopen(
                request, timeout=self.request_timeout if timeout is None else timeout
            )
        except urllib.error.HTTPError as error:
            response = error
        except (urllib.error.URLError, OSError) as error:
            raise RuntimeError("request %s %s failed: %s" % (method, path, error)) from error
        try:
            with response:
                return response.code, response.headers, response.read()
        except OSError as error:
            raise RuntimeError("request %s %s failed: %s" % (method, path, error)) from error

    def json(self, method, path, body=None, timeout=None):
        headers = {"Content-Type": "application/json"} if body is not None else {}
        status, _, raw = self.raw(
            method, path, headers, None if body is None else body.encode("utf-8"), timeout
        )
        return status, json.loads(raw.decode("utf-8")) if raw else None

    def raw_get(self, path):
        status, headers, body = self.raw("GET", path)
        return status, {key.lower(): value for key, value in headers.items()}, body

    def get(self, path, label, budget, interval):
        deadline = time.monotonic() + budget
        while True:
            try:
                return self.json("GET", path)
            except RuntimeError as error:
                if time.monotonic() >= deadline:
                    raise AssertionError("%s: %s (and it never recovered)" % (label, error))
                time.sleep(min(interval, max(0, deadline - time.monotonic())))

    def request_status(self, method, path, budget, interval):
        """Do not parse plain-text extractor errors while checking declared routes."""
        deadline = time.monotonic() + budget
        while True:
            try:
                return self.raw(method, path)[0]
            except RuntimeError as error:
                if time.monotonic() >= deadline:
                    raise AssertionError("%s %s never answered: %s" % (method, path, error))
                time.sleep(min(interval, max(0, deadline - time.monotonic())))

    def poll_ready(self, path, budget, interval):
        deadline = time.monotonic() + budget
        last = None
        while time.monotonic() < deadline:
            try:
                status, body = self.json("GET", path)
                if status == 200:
                    return body
                last = "HTTP %d" % status
            except RuntimeError as error:
                last = str(error)
            time.sleep(min(interval, max(0, deadline - time.monotonic())))
        raise AssertionError("guest HTTP server did not become ready within %.0fs: %s" % (budget, last))
