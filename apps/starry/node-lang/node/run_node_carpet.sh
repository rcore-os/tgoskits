#!/bin/sh
# run_node_carpet.sh — on-target aggregator for the Starry node-lang carpet (#764).
#
# #764 item: `nodejs <!-- v8 engine -->: cjs/esm · kotlin <!-- js --> · type <!-- typescript -->`
# == the LANGUAGE layer. The on-target gated test is the language/runtime carpet:
#   node /usr/bin/node-carpet.js
# It exercises the V8 language surface, ESM/CJS interop, modern JS (ES2023+),
# worker_threads, timers, and the core stdlib (367 checks), printing NODE_CARPET_OK
# on its final line iff ZERO failures. TEST PASSED is printed iff it passes.
#
# The `node` CLI option carpet (node-cli-carpet.sh, full host-green evidence of every
# documented --help flag, 184 checks) is staged at /usr/bin/node-cli-carpet.sh for
# manual inspection but is NOT part of the on-target gate: a few CLI options (e.g.
# --watch) drive kernel process-model features (fork/exec of a child node + fs
# watch/inotify) that are KNOWN Starry gaps (the npm/astro V8-mmap / stack-growsdown
# demand-paging kernel work), NOT the language layer. That CLI surface is fully
# validated on the host build machine; its Starry coverage is tracked separately.
set -u

NODE=/usr/bin/node

# The carpet's global watchdog is a hang detector, not a speed grade. This gate
# runs inside a TCG-emulated Starry guest, where the 367 checks take far longer
# than natively. Measured on riscv64 across two host/QEMU generations:
#   - QEMU 8.2.2, Node 24.22.3: the carpet process took 43 s;
#   - QEMU 11.1.1, Node 24.22.3: the whole app run took 161-165 s, with the
#     carpet still executing at guest uptime 158.8 s.
# The earlier 180 s budget left too little margin on slower TCG hosts, so the
# on-target gate gets a bounded 5-minute budget (still far below the 6000 s
# outer TOML timeout); a genuinely wedged carpet still fails. Native host runs
# of node-carpet.js keep the 60 s default.
NODE_CARPET_WATCHDOG_MS="${NODE_CARPET_WATCHDOG_MS:-300000}"
export NODE_CARPET_WATCHDOG_MS

# Loopback and name-resolution checks keep a bounded per-check budget too. The
# native default is 4 s, but one QEMU 11.1.1 riscv64 run skipped
# http/loopback-roundtrip at that default while a rerun passed 367/367, so the
# on-target gate gets 30 s — enough for a slow TCG guest, still bounded.
NODE_CARPET_NET_TIMEOUT_MS="${NODE_CARPET_NET_TIMEOUT_MS:-30000}"
export NODE_CARPET_NET_TIMEOUT_MS

# Multi-process / watch-reload / cluster checks spawn multiple V8 instances
# inside a TCG-emulated Starry guest. Measured on non-KVM QEMU 11.1.1 x86_64:
#   - child_process/multi-fork-concurrent: ~50 s
#   - cli/--watch-reload: ~51 s
#   - cluster/fork-http: >60 s (timed out under the earlier 30 s * 2 = 60 s cap)
# Give the on-target suite a 120 s base budget (240 s for 2x multi-process
# checks, matching the 300 s NODE_CARPET_WATCHDOG_MS margin above while staying
# well below the 6000 s outer TOML timeout). Native host runs keep 25 s.
NODE_PROCESS_WATCH_TIMEOUT_MS="${NODE_PROCESS_WATCH_TIMEOUT_MS:-120000}"
export NODE_PROCESS_WATCH_TIMEOUT_MS

echo "NODELANG node $("$NODE" -p 'process.versions.node' 2>/dev/null) v8 $("$NODE" -p 'process.versions.v8' 2>/dev/null)"

"$NODE" /usr/bin/node-carpet.js
js_rc=$?

if [ "$js_rc" -ne 0 ]; then
  echo "NODELANG: node-carpet.js failed (rc=$js_rc)"
  echo "TEST FAILED"
  exit 1
fi

"$NODE" /usr/bin/node-process-watch.js
pw_rc=$?

if [ "$pw_rc" -eq 0 ]; then
  echo "TEST PASSED"
  exit 0
fi
echo "NODELANG: node-process-watch.js failed (rc=$pw_rc)"
echo "TEST FAILED"
exit 1
