#!/usr/bin/python3 -S
"""Route Cargo compiler invocations inside a Jenkins check container."""

import os
import sys


if __name__ == "__main__":
    # sccache 0.22 can leave a client waiting after writing build-std's core.
    # Keep caching project crates, including any unrelated package named core.
    argv = sys.argv[1:]
    manifest = os.getenv("CARGO_MANIFEST_DIR", "")
    if not (os.getenv("CARGO_PKG_NAME") == "core" and manifest.endswith("/lib/rustlib/src/rust/library/core")):
        argv.insert(0, os.environ["TGOSKITS_SCCACHE_BIN"])
    os.execvp(argv[0], argv)
