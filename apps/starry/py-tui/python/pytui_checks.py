"""Shared checks for headless Textual applications."""

import asyncio


def visible_text(app, selector):
    """Read only the rendered cells of the selected widget."""
    region = app.screen.query_one(selector).region
    rows = app.screen._compositor.render_strips()
    return "\n".join(
        row.crop(region.x, region.right).text.strip() for row in rows[region.y:region.bottom]
    ).strip()


def run_carpet(name, scenario):
    passed = 0

    def expect(actual, expected, label):
        nonlocal passed
        if actual != expected:
            raise AssertionError(f"{label}: got {actual!r}, expected {expected!r}")
        passed += 1

    try:
        asyncio.run(scenario(expect))
        if not passed:
            raise AssertionError("no checks ran")
    except Exception as error:
        print(f"  FAIL {name}: {error!r}")
        print(f"{name}_RESULT ok={passed} fail=1")
        raise
    print(f"{name}_RESULT ok={passed} fail=0")
    print(f"{name}_DONE")
