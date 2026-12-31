# block-rw-bench

Starry board file-I/O benchmark with a Linux baseline and board-specific runtime parameters.

Run a paired profile with its explicit board config, for example:

```bash
(
  set -e
  TG_BENCH_BOARD_ID_FILE="$(mktemp)"
  export TG_BENCH_BOARD_ID_FILE
  trap 'rm -f -- "$TG_BENCH_BOARD_ID_FILE"' EXIT
  cargo xtask benchmark --os linux --test block-rw \
    --board-config board-orangepi-5-plus.toml \
    --board-type OrangePi-5-Plus
  cargo xtask benchmark --os starry --test block-rw \
    --board-config board-orangepi-5-plus.toml \
    --board-type OrangePi-5-Plus
)
```

The two commands share the board ID through a temporary file so Linux and
StarryOS run on the same physical board.

Linux uses an auto-login ordinary user shell and verifies `uname` and `/proc/version`; it never elevates privileges. The board must already allow access to the target block device and writes in the working directory, `HOME` and `/` must be on the same root device, and each run must upload the current helper rather than reuse an old program. Both sides need network access to download current-session assets and require `sha256sum` and `mktemp`; an offline board must not reuse an old persistent helper for unified pairing.

For single-side protocol diagnostics, the underlying `cargo xtask starry app board -t benchmark/block-rw-bench ...` command remains available:

```bash
cargo xtask starry app board -t benchmark/block-rw-bench \
  --board-config board-orangepi-5-plus.toml \
  --board-type OrangePi-5-Plus
```

On ROC-RK3568-PC, Axloader loads the uncompressed AArch64 kernel image over
HTTP. Once StarryOS starts its shell from the eMMC root partition, it uses
its own network driver to download the current helper from the board pool.
This profile sets `BLOCK_RW_BENCH_REQUIRE_SESSION=1` so a failed download
fails the run even if a helper from a previous session is available.
The `axfs.root_only` option prevents automatic mounts of other partitions.
Before running the workload, the StarryOS benchmark checks `/proc/mounts` and
fails if `/boot` or `/userdata` is mounted. This check does not apply to Linux.

```bash
cargo xtask starry app board -t benchmark/block-rw-bench \
  --board-config board-roc-rk3568-pc.toml
```

Check the serial log for `helper=session-http` and
`root_device=PARTLABEL=rootfs`. The benchmark writes files under
`/root/block-rw-bench/` on eMMC. Check the boundary and concurrent I/O
results and look for the final `RK3568_BLOCK_RW_BENCH_PASSED` marker.

Use an Axloader build that restores the MAC address after resetting the
DWMAC controller during handoff. If the device tree supplies no address,
StarryOS reads it from the controller before starting DHCP.

Axbuild cross-compiles the static helper from `rust/`, uploads it as an ostool
session file, and expands `${sessionFile:usr/bin/block-rw-bench}` to the
board-visible HTTP URL. Other standalone profiles may fall back to the
staged Linux helper when the session download is unavailable. The wrapper
does not call `ip` to guess readiness. If no eligible helper succeeds, the
wrapper emits only the failure marker.

Use `--linux-stage` only for manual diagnostics. Paired runs require both
systems to download the helper built for the current session.

For a board whose Starry image has no network
driver, the diagnostic helper upload flow can still connect to the board's
default Linux without first booting Starry:

```bash
cargo xtask starry app board -t benchmark/block-rw-bench \
  --board-config board-visionfive2.toml \
  -b VisionFive2 \
  --linux-stage
```

The command keeps one board lease, uploads the helper through the ostool
session-file API, prints its board-visible `session_file` HTTP URL, and opens
the Linux serial console. In Linux, download that URL and run the helper once
for the comparison row, using the Linux root mount source and a Linux-specific
marker. Then install the exact same file at the persistent handoff path:

```bash
url='<printed session_file URL>'
curl -fsSL "$url" -o /tmp/block-rw-bench
chmod +x /tmp/block-rw-bench
root_device="$(findmnt -n -o SOURCE /)"
BLOCK_RW_BENCH_ROOT_DEVICE="$root_device" \
BLOCK_RW_BENCH_CONTROLLER='<Linux controller name>' \
BLOCK_RW_BENCH_SUCCESS_MARKER='<BOARD>_LINUX_BLOCK_RW_BENCH_PASSED' \
BLOCK_RW_BENCH_MAX_TRANSFER_BYTES='<same limit as board TOML>' \
BLOCK_RW_BENCH_REQUEST_BYTES='<optional per-syscall limit>' \
BLOCK_RW_BENCH_WORKDIR=/root/block-rw-bench-linux \
  /tmp/block-rw-bench
install -D -m 0755 /tmp/block-rw-bench /usr/local/libexec/block-rw-bench
sha256sum /tmp/block-rw-bench /usr/local/libexec/block-rw-bench
sync
```

Exit `board connect` to release the lease, then run the ordinary Starry command
shown above without `--linux-stage`. `init.sh` prefers the Linux-staged helper
and otherwise uses bounded session HTTP retries. Both paths execute the same
Rust binary and require that binary itself to emit the configured success
marker; there is no shell benchmark fallback.

The legacy shared AArch64 kernel build TOML remains available for existing
direct invocations. New board runs should pass an explicit board profile:
axbuild resolves `board-<name>.toml` to the matching Rust preset in
`tools/axbuild/src/starry/config/presets/`, so boards with the same Rust target do
not accidentally inherit each other's SoC features. The available profiles
cover OrangePi 5 Plus, LicheeRV Nano SG2002, AKA-00 SG2002, VisionFive2,
PhytiumPi, ROC-RK3568-PC DWCMSHC eMMC, Rock 4D RK3576 DWCMSHC eMMC, and
JL-LSGD2K10 AHCI.

Each board profile uses its `shell_cmd` as a parameter prelude with the
expected root device, controller, hardware transfer limit, and unique success
marker. Axbuild injects that prelude before the shared `init.sh`;
the guest does not guess a board from `/proc/device-tree`. The helper verifies
that `/` is mounted from `BLOCK_RW_BENCH_ROOT_DEVICE` and reports
`BLOCK_RW_BENCH_CONTROLLER`. It then runs 512-byte, 4-KiB, hardware
maximum-transfer, forced planner-split, and multi-task concurrent cases. Setting
`BLOCK_RW_BENCH_SKIP_BOUNDARY_CASES` to true keeps the sector, page, and
multi-task cases but drops the hardware-max and planner-split boundary cases;
the helper then logs `boundary_coverage=partial`, so a skipped run must not be
read as a full boundary pass. Every case writes files under
`/root/block-rw-bench/`, optionally calls `sync_all` when fsync is enabled,
reads the data back, and verifies a deterministic pattern. Only a fully
successful run prints the unique marker in `BLOCK_RW_BENCH_SUCCESS_MARKER`
(default `BLOCK_RW_BENCH_PASSED`). Sizes, worker count, fsync, boundary-case
skipping, and checksum scenario are configurable with
`BLOCK_RW_BENCH_SEQUENTIAL_BYTES`, `BLOCK_RW_BENCH_MULTITASK_BYTES_PER_WORKER`,
`BLOCK_RW_BENCH_MULTITASK_WORKERS`, `BLOCK_RW_BENCH_FSYNC`,
`BLOCK_RW_BENCH_SKIP_BOUNDARY_CASES`, and `BLOCK_RW_BENCH_CHECKSUM_SCENARIO`.

Linux/Starry comparisons must use the same helper hash, root medium, sequential
and worker byte counts, fsync setting, checksum scenario, maximum-transfer
value, and boundary-case switch. Record CPU count, mount source,
controller/driver, helper SHA-256, and all per-case output; do not compare
measurements gathered from different workloads.

`BLOCK_RW_BENCH_MAX_TRANSFER_BYTES` and the optional
`BLOCK_RW_BENCH_REQUEST_BYTES` must be nonzero 512-byte multiples. The latter
caps each read/write syscall while preserving the logical case size, which is
useful for controllers that reject large requests.
`BLOCK_RW_BENCH_SKIP_BOUNDARY_CASES` accepts `1`/`true`/`yes` or
`0`/`false`/`no`, defaults to `false`, and is meant for boards whose device
cannot survive the full sequential boundary set; `board-orangepi-5-plus.toml`
enables it for the OrangePi Starry eMMC. The only supported checksum
scenario is `pattern`; unknown values fail instead of silently running a
different workload.

Each sequential case transfers 8 MiB. The eight concurrent workers transfer
2 MiB each; these sizes keep the depth-one hardware queue validation bounded
while still exercising thousands of 512-byte submissions and every required
ADMA2 split boundary.

## Measurement boundary

This benchmark measures the **full file-I/O stack** of the running Starry
image: VFS, ext4, page cache and syscalls. Reported per-operation read
latencies are file-interface timings and may be served **entirely by the page
cache**: reads follow a `sync_all` write of the same file, and syncing does
not evict cache lines, so a sample can complete without any request reaching
the block runtime or the hardware controller. Unless
`BLOCK_RW_BENCH_DROP_CACHES` is enabled, the read percentiles must not be
read as device latency.

With `BLOCK_RW_BENCH_DROP_CACHES` enabled, check the per-phase `diskstats`
delta lines printed for each case (`phase=read`): a nonzero `reads=` delta
confirms that the phase reached the device path, and only such a verified run
supports claims about the hardware controller. The startup line reports the
measurement boundary as `boundary=full-file-stack-not-raw-request-latency`.
When saving an individual `case=` or `result case=` line for a Linux/Starry
comparison, preserve that startup line with the case output so the latency
boundary remains explicit.

The CI report keeps the historical metric names for the default profile
(`fsync=true`, full boundary coverage, and no per-request cap). A run with a
non-default profile appends `fsync`, boundary coverage, request size, and
maximum transfer values to each `block-rw` metric name. This keeps the
OrangePi profile with disabled per-file fsync and skipped boundary cases out
of the comparable default series while retaining its measurements in the
dashboard.

The latencies are **not** raw block-request latencies under any
configuration, and the numbers must not be read as a sync-versus-async block
submission comparison.

Raw request-level correctness (registration consistency, completion of two
independent asynchronous reads with separate DMA ownership, contiguous and
multi-descriptor write-read integrity, scratch-region restore) is covered by the kernel's
`block_runtime_axtest` regressions. The standard CI `axtest_kernel` entry
discovers and runs that suite, but a board environment without a configured
scratch region makes the write cases self-skip
(`BLOCK_WRITE_TESTS_SKIPPED`): only the read cases execute under plain CI.
The write-read coverage therefore depends on running the suite on hardware
whose kernel command line declares the scratch region
(`axtest.block_scratch=<start_lba>:<blocks>`).
