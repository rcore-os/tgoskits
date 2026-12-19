# Starry node-lang App — Node.js 24 language + stdlib carpet suite

This app runs an industrial, carpet-coverage **Node.js 24 (V8)** language + core
API test suite inside StarryOS QEMU, across `x86_64 / aarch64 / riscv64 /
loongarch64`. It validates the *language/runtime layer* (V8, the ES2023+ language
surface and the `node:*` core modules). The `node` CLI option surface is
separately validated as host-side auxiliary evidence. This app does NOT cover
third-party npm packages or native addons (vite/astro/npm/… are separate cases).

## Node.js 24

Node v24 (LTS) is musl-native in Alpine **v3.23 main** (no gcompat), and 24 is the
floor for newer AI coding harnesses — DSH requires Node ≥ 24.9 (24.22.3+ in
current releases), and ZCode runs on top of DSH.
Alpine v3.23 ships **nodejs 24.22.3-r0**, so `prebuild.sh` provisions it portably
(mirrors the merged `python-lang` app): it extracts the base rootfs to a staging
tree, `apk add nodejs icu-data-full` from Alpine v3.23 into it via
`qemu-<arch>-static` (so it works for every target arch on an x86 build host),
enforces a hard version gate matching the selected major (24 by default), then
copies the `node` binary, its
shared-library closure (icu-libs/libssl3/libcrypto3/libstdc++/c-ares/brotli/
simdjson/…), and the ICU data table into the app overlay alongside the two carpet
sources under `/usr/bin`. If the build host has no network, the prebuild falls
back to a documented pre-fetched apk cache (`download/nodejs-apks/<arch>/`,
overridable via `NODE_APK_CACHE`) and installs the same closure offline.

Set `NODE_LANG_NODE_MAJOR=22` to provision the previous Node 22 closure (Alpine
v3.22) and run the very same carpet against it — useful for cross-major
compatibility evidence: the same carpet is expected to stay green on both Node 22
and Node 24. The default remains Node 24.

> **`icu-data-full` is required.** Alpine's `icu-libs` ships only a data-less stub
> `libicudata`; the real 31.8 MB `icudt76l.dat` is in the separate
> `icu-data-full` package. Without it `Intl.NumberFormat` / `Intl.DateTimeFormat`
> / `Number.toLocaleString` throw `Icu error`. The carpet exercises `Intl`, so the
> data package is provisioned and the `/usr/share/icu` tree is copied into the
> overlay.

## Layout

```text
apps/starry/node-lang/
  prebuild.sh                  # install Node 24 + ICU data + stage carpets (overlay)
  build-<target>.toml          # StarryOS build config (4 targets)
  qemu-<arch>.toml             # QEMU run config (4 arches)
  node/
    run_node_carpet.sh         # on-target gate: runs node-carpet.js and node-process-watch.js, prints TEST PASSED iff both succeed
    node-carpet.js             # language + stdlib carpet (367 checks; prints NODE_CARPET_OK)
    node-process-watch.js      # child_process (spawn/exec/fork/IPC/concurrent/SIGTERM), worker_threads, cluster, fs.watch/inotify & --watch/--watch-path/--test/--run suite (16 checks; prints NODE_PROCESS_WATCH_OK)
    node-cli-carpet.sh         # 184-check `node` CLI option-surface carpet — host-validated auxiliary, staged for inspection (NOT part of the on-target gate)
```

`node-carpet.js` covers the ES2023+ language surface (every primitive/operator,
typed arrays, Proxy/Reflect, generators/async, WeakRef/FinalizationRegistry,
Intl) plus the `node:*` core module index (fs/stream/crypto/events/util/assert/
net/http/dns/dgram/worker_threads/readline/timers/async_hooks/sqlite/…). Every
version-gated feature is guarded against the running Node major; pass and skip are
both logged. It prints `NODE_CARPET_OK` on its final line iff zero failures.

`node-cli-carpet.sh` exercises **every** documented `node` CLI option and
`NODE_*` env var (`node --help` / cli.html), each with an observable assertion or
an explicit, reasoned skip; version-specific flags are gated against the running
major. It is **host-validated** and
staged into the rootfs for inspection, but is NOT part of the StarryOS on-target
gate: a few options (e.g. `--watch`) drive fork/exec of a child node + fs-watch
(inotify), which are known StarryOS process-model gaps, so its full surface is
validated on the host build machine rather than gated in QEMU.

## Run

```bash
cargo xtask starry app qemu -t node-lang --arch aarch64
cargo xtask starry app qemu -t node-lang --arch riscv64
cargo xtask starry app qemu -t node-lang --arch loongarch64
cargo xtask starry app qemu -t node-lang --arch x86_64
```

Success criterion: `run_node_carpet.sh` prints `TEST PASSED` on its final line iff
`node-carpet.js` printed `NODE_CARPET_OK` with zero failures
(`success_regex = (?m)^TEST PASSED\s*$`); any failure prints `TEST FAILED` (a
`fail_regex`, so the run fails fast).

> **On-target watchdog budget.** `run_node_carpet.sh` exports
> `NODE_CARPET_WATCHDOG_MS=300000` before running the carpet. The carpet's global
> watchdog is a hang detector, not a speed grade: the 367 checks run much slower
> under the TCG-emulated guest. Measured on riscv64: 43 s for the Node 24 carpet
> process on QEMU 8.2.2, and 161-165 s end-to-end with the carpet still running
> at guest uptime 158.8 s on QEMU 11.1.1, so the earlier 180 s budget was too
> close on slower TCG hosts. Five minutes stays bounded (far below the 6000 s
> outer TOML timeout) — a genuinely wedged run still fails the gate — while
> covering V8 and host-speed variance. Native host runs of `node-carpet.js` keep
> the 60 s default.
>
> **On-target loopback budget.** The same runner exports
> `NODE_CARPET_NET_TIMEOUT_MS=30000`, which `node-carpet.js` uses for the dns,
> dgram, and http loopback checks (native default 4 s). One QEMU 11.1.1 riscv64
> run skipped `http/loopback-roundtrip` at the 4 s native default while a rerun
> passed 367/367, so the target budget is widened while staying bounded.

> **Known risk — StarryOS V8 mmap pressure (#242).** Node/V8 reserves a large
> virtual-memory "cage" at startup and is sensitive to the kernel `mmap` policy;
> StarryOS issue #242 tracks V8 mmap pressure that has blocked heavier Node
> workloads (npm/vite/astro). This carpet uses **no native addons and no heavy JS
> graph**, so it is the lightest possible Node workload — but the on-target boot
> is still the real test of whether plain `node` starts and runs under StarryOS.
> The host stage (below) validates that the staged binary + closure are correct
> and the carpet is green under qemu-user; whether V8 initializes under the
> StarryOS kernel mmap path is verified by the on-target run.

> x86_64 and loongarch64 boot through UEFI (the app runner fetches the OVMF
> firmware automatically); riscv64/aarch64 use the direct `-kernel` path.
> LoongArch64's UEFI path needs a QEMU with LoongArch pflash support (QEMU >= 9;
> the repo's CI uses 11.1.1) — QEMU 8.2.2's `virt` machine rejects the pflash
> drives. The current CI matrix skips `apps/starry/*` QEMU jobs by path filter
> (same as merged python-lang #1257), so x86_64 on-target evidence is not covered
> by CI.
