"""Served dashboard and capability-link contracts; no startup side effects."""

import re


def expect_status(label, operation, actual, expected):
    if actual != expected:
        raise AssertionError("%s returned %s, expected %s" % (operation, actual, expected))
    print("  %s: %s -> %s" % (label, operation, actual))


IMMUTABLE_CACHE = "public, max-age=31536000, immutable"

# How the emitted bundle names the assets it needs. vite lists the chunks in the
# preload map as bare `assets/<name>` entries, and imports the panel chunks by
# relative name (`import("./chunk.js")`), so both forms have to be followed —
# following only the shell would miss every lazily loaded panel.
ASSET_REFERENCE_PATTERNS = (
    re.compile(rb"/?assets/([A-Za-z0-9._-]+)"),
    re.compile(rb"""import\(\s*["']\./([A-Za-z0-9._-]+)["']\s*\)"""),
)


def asset_references(payload):
    """Every asset path `payload` refers to, as absolute `/assets/...` paths."""
    found = set()
    for pattern in ASSET_REFERENCE_PATTERNS:
        found.update(b"/assets/" + name for name in pattern.findall(payload))
    return found


def check_dashboard(client, label, memory_root=False):
    """The dashboard shell, its hashed assets, the headers, and the bundle wiring."""
    status, headers, page = client.raw_get("/")
    expect_status(label, "GET /", status, 200)
    for marker in (b'<div id="root">', "<title>AxVisor 管理台</title>".encode("utf-8")):
        if marker not in page:
            raise AssertionError("dashboard shell is missing %r" % marker)
    if "text/html" not in headers.get("content-type", ""):
        raise AssertionError("GET / served %r" % headers.get("content-type"))
    if headers.get("cache-control") != "no-cache":
        raise AssertionError("GET / Cache-Control=%r" % headers.get("cache-control"))
    if headers.get("x-content-type-options") != "nosniff":
        raise AssertionError("GET / is missing nosniff")
    csp = headers.get("content-security-policy", "")
    if "default-src 'self'" not in csp or "frame-ancestors 'none'" not in csp:
        raise AssertionError("GET / Content-Security-Policy=%r" % csp)

    # Every asset the shell references must resolve, and so must every chunk
    # those assets lazily import: the panels are separate chunks, so the entry
    # only carries their URLs. A missing chunk would break the dashboard at the
    # moment a user opens its panel, which is exactly what this crawl prevents.
    fetched = {}
    pending = asset_references(page)
    if not pending:
        raise AssertionError("dashboard shell references no assets")
    while pending:
        path = pending.pop().decode("utf-8")
        if path in fetched:
            continue
        status, headers, payload = client.raw_get(path)
        expect_status(label, "GET %s" % path, status, 200)
        if not payload:
            raise AssertionError("%s served an empty body" % path)
        if headers.get("cache-control") != IMMUTABLE_CACHE:
            raise AssertionError("%s Cache-Control=%r" % (path, headers.get("cache-control")))
        if headers.get("x-content-type-options") != "nosniff":
            raise AssertionError("%s is missing nosniff" % path)
        content_type = headers.get("content-type", "")
        if path.endswith(".js"):
            if "javascript" not in content_type:
                raise AssertionError("%s served as %r" % (path, content_type))
        elif path.endswith(".css") and "css" not in content_type:
            raise AssertionError("%s served as %r" % (path, content_type))
        fetched[path] = payload
        for reference in asset_references(payload):
            if reference.decode("utf-8") not in fetched:
                pending.add(reference)
    scripts = sorted(path for path in fetched if path.endswith(".js"))
    stylesheets = sorted(path for path in fetched if path.endswith(".css"))
    # The panels are lazily imported chunks, so the graph always holds more than
    # the shell script, and it always holds the stylesheet that comes with the
    # terminal chunk. A graph without them means the crawl stopped following the
    # bundle's references: the check would keep passing while covering almost
    # nothing, which is worse than failing.
    if len(scripts) < 2:
        raise AssertionError(
            "the shell is the only script in the asset graph: %r" % (scripts,)
        )
    if not stylesheets:
        raise AssertionError("the asset graph carries no stylesheet")
    suffix = " from the memory root" if memory_root else ""
    print("  %s: asset graph resolved%s -> %d files" % (label, suffix, len(fetched)))
    for path in sorted(fetched):
        print("  %s:   asset %s" % (label, path))

    # No SPA catch-all: an unknown path keeps the router's 404, and the asset
    # table is exact rather than a directory listing.
    status, _, _ = client.raw_get("/no-such-dashboard-page")
    expect_status(label, "GET /no-such-dashboard-page", status, 404)
    status, _, _ = client.raw_get("/assets/no-such-asset.js")
    expect_status(label, "GET /assets/no-such-asset.js", status, 404)

    # The served bundle must be the one wired to this contract. What the UI is
    # wired to is now the manifest, so the bundle only has to carry the bootstrap
    # path; the operations themselves are checked against the declaration above,
    # which is where they are actually read from. The path has to appear as a
    # quoted literal: a substring match would also accept a longer path that
    # happens to start with it, and the point is that this bundle carries it.
    union = b"".join(fetched[path] for path in scripts)
    missing = [
        path
        for path in (b"/api/manifest",)
        if b'"%s"' % path not in union and b"'%s'" % path not in union
    ]
    if missing:
        raise AssertionError("the served bundle is missing %r" % (missing,))
    print("  %s: bundle carries the bootstrap path" % label)



def check_manifest_links(client, panels, label, budget, interval):
    """Assert every declared link is served, not merely declared.

    A link whose method its route does not implement answers 405, so calling
    each declared link is what makes the declaration falsifiable. `{id}` is
    filled with a VM id this probe never creates and `{endpoint}` with the
    management lane, so every call stays side-effect free.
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
            status = client.request_status(link["method"], path, budget, interval)
            if status == 405:
                raise AssertionError(
                    "%s link %s %s is declared but not served"
                    % (panel.get("kind"), link["method"], path)
                )
            calls += 1
    print("  %s: manifest links all served (%d)" % (label, calls))
