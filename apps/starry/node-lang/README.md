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
back to a documented pre-fetched apk cache
(`download/nodejs-apks/<arch>-node<major>/`; Node 22 also accepts the legacy
`<arch>/` directory; overridable via `NODE_APK_CACHE`) and installs the same
closure offline.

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
    run_node_carpet.sh         # on-target gate: runs node-carpet.js, prints TEST PASSED iff it printed NODE_CARPET_OK
    node-carpet.js             # language + stdlib carpet (the on-target gate; 367 checks on node v24.22.3 — a few are version-gated for newer majors; prints NODE_CARPET_OK)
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
major. It is **host-validated** on the build machine and staged into the rootfs
for inspection, and is NOT part of the StarryOS on-target gate. Specifically, the
three test surfaces in this app have distinct scopes:

- **Full CLI option check (`node-cli-carpet.sh`)**: validates the complete 184-check
  `node` CLI option and `NODE_*` env-var surface on the host build machine rather
  than gating it inside QEMU (its `--watch` check only runs a bounded single-shot
  script printing `WATCHRUN` and exiting).
- **Default on-target suite (`run_node_carpet.sh` via `qemu-<arch>.toml`)**: runs
  the default language and stdlib gate (`node-carpet.js`, 367 checks) across the
  four architectures and does not invoke `node-watch-service-restart.sh` or
  `qemu-x86_64-watch-service.toml`.
- **Opt-in x86_64 persistent-service `--watch` restart test
  (`qemu-x86_64-watch-service.toml` + `node/node-watch-service-restart.sh` +
  `node/watch-service-target.cjs`)**: an independent, opt-in StarryOS x86_64 QEMU
  scenario (validated on Node.js 22 via `NODE_LANG_NODE_MAJOR=22`) that verifies a
  listening HTTP service restarts under `node --watch` and serves the new version
  on the same port; it is neither part of the default on-target gate nor part of
  the full host-side `node-cli-carpet.sh` suite (see
  [常驻服务重启测试（按需运行，独立入口）](#常驻服务重启测试按需运行独立入口)).

按需运行的常驻服务重启场景另包含以下配置与脚本（独立于上面的默认目录树，`prebuild.sh`
在 `populate_overlay` 内通过独立的 `stage_watch_service_scenario` helper 将脚本装入 `/usr/bin`，
不接入默认门禁）：

```text
apps/starry/node-lang/
  qemu-x86_64-watch-service.toml  # opt-in x86_64 QEMU config for persistent-service --watch restart (not default gate)
  node/
    node-bounded-run.sh          # shared POSIX sh bounded-command helpers (run/runrc/run_split backed by timeout)
    node-watch-service-restart.sh # POSIX sh driver for Linux host and StarryOS guest (not called by run_node_carpet.sh)
    watch-service-target.cjs      # watched 127.0.0.1 HTTP target replying <MARKER>:<pid>:<runid>:<port>
```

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

### 常驻服务重启测试命令（按需运行，独立入口，不纳入默认门禁）

以下命令是常驻 HTTP 服务在 `node --watch` 下重启的独立定向场景，不纳入上面的默认
on-target 门禁（`node-watch-service-restart.sh` 不被 `run_node_carpet.sh` 调用，默认套件的
行为、超时与判定标记均未改动）。前置条件、可选环境变量与完整判定细节见文末
[常驻服务重启测试（按需运行，独立入口）](#常驻服务重启测试按需运行独立入口)。

- **Linux 宿主**（在仓库根目录执行，确认 `node` 指向待测的 Node.js 22；默认
  `START_TIMEOUT=90`、`RESTART_TIMEOUT=90`）：

```bash
node --version
app=apps/starry/node-lang
NODE="$(command -v node)" TARGET_SOURCE="$PWD/$app/node/watch-service-target.cjs" \
  sh "$app/node/node-watch-service-restart.sh"
```

- **StarryOS x86_64 QEMU**（在项目开发容器的仓库根目录执行，需联网准备 Alpine v3.22
  Node 22 闭包，或用 `NODE_APK_CACHE` 指向离线包缓存；无 KVM 场景下专用 toml 将
  `START_TIMEOUT=240`、`RESTART_TIMEOUT=240`，整体 `timeout = 1800`）：

```bash
NODE_LANG_NODE_MAJOR=22 cargo xtask starry app qemu -t node-lang --arch x86_64 \
  --qemu-config apps/starry/node-lang/qemu-x86_64-watch-service.toml
```

判定标记：成功时输出 `WATCHSRV RESULT_SUMMARY control=PASS formal=PASS` 且末行打印
`TEST PASSED`（`success_regex = ['(?m)^TEST PASSED\s*$']`）；失败时打印 `WATCHSRV FAIL [...]`
或 `WATCHSRV CLEANUP_FAIL survivors=[...]` 与 `TEST FAILED`（`fail_regex` 匹配
`(?m)^TEST FAILED\s*$`，绝不打印 `TEST PASSED`）。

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

## 常驻服务重启测试（按需运行，独立入口）

本节说明本应用新增的文件，以及如何复现常驻 HTTP 服务在 `node --watch` 下重启的
测试。它与上面的默认套件是**两个独立入口**，互不影响。

### 三个入口的区分

| 入口 | 驱动脚本 | QEMU 配置 | 是否默认执行 | 用途 |
| --- | --- | --- | --- | --- |
| 默认套件（语言 + stdlib carpet） | `run_node_carpet.sh` → `node-carpet.js` | `qemu-<arch>.toml`（4 架构） | 是，`cargo xtask starry app qemu -t node-lang --arch <arch>` | 默认 on-target 门禁，367 项语言/标准库检查 |
| 宿主 CLI 检查 | `node-cli-carpet.sh` | 无（在构建宿主上运行） | 否 | 184 项 `node` 命令行选项面，宿主侧验证，仅随镜像装入供检查 |
| 常驻服务重启测试 | `node-watch-service-restart.sh` + `node-bounded-run.sh` + `watch-service-target.cjs` | `qemu-x86_64-watch-service.toml`（仅 x86_64） | 否，**按需运行** | 验证同一 watcher 下服务进程更换后能否继续在原地址提供新版本响应 |

`node-watch-service-restart.sh` 不在 `run_node_carpet.sh` 里被调用，默认套件的行为、
超时和判定标记都没有改动。本节场景只通过自己那份 QEMU 配置运行。

### 新增文件的用途

| 文件 | 用途 |
| --- | --- |
| `node/node-bounded-run.sh` | 从 `node-cli-carpet.sh` 拆出的轻量共享 POSIX sh helper，仅提供基于 `timeout -k 2` 的 `run`/`runrc`/`run_split` 与工具存在性检查，不安装 trap、不创建目录、不启动测试。 |
| `node/watch-service-target.cjs` | 被监听的入口。在 `127.0.0.1:$WATCH_SERVICE_PORT` 起一个 HTTP 服务，每次响应 `<MARKER>:<pid>:<runid>:<port>`。端口来自环境变量，响应回显实际绑定端口，便于驱动断言。 |
| `node/node-watch-service-restart.sh` | 驱动脚本，POSIX sh / busybox 兼容，在 Linux 宿主与 StarryOS 客机里原样运行。跑两组：对照组不改文件，实验组在服务监听时原地把标记 `V1` 改成 `V2`；使用 `setsid` 独立进程组与唯一工作目录/环境变量标识跟踪本轮进程并做有界清理。 |
| `qemu-x86_64-watch-service.toml` | 本场景专用的 x86_64 QEMU 配置（UEFI，512M）。`shell_cmd` 直接调用 `/usr/bin/node-watch-service-restart.sh`，并为客机抬高等待预算。 |

三个脚本由 `prebuild.sh` 在 `populate_overlay` 内分别经 `stage_carpet_suite` 与
`stage_watch_service_scenario` 装入镜像的 `/usr/bin/`，不在主流程末尾二次装配。

### 场景做了什么

1. 启动一次 `node --watch`（经 `setsid` 放入独立会话与进程组），通过真实连接证明服务存活且稳定（`V1`，同一子进程 pid，同一端口）；
2. 在服务监听时**原地**把入口文件标记 `V1` 改成 `V2`——不手工杀旧子进程，不起第二个 watcher；对**同一地址端口**的新连接必须由**不同的子进程 pid** 返回 `V2`，并且独占绑定（第二次绑定必须得到 `EADDRINUSE`）；
3. 旧子进程 pid 必须真正退出——这是一条独立观察，有自己的证据（端口复用与进程退出是两件事）。

对照组执行相同步骤但**不修改文件**，必须永远观察不到 `V2`，用来防止误判为通过。每组使用
独立的临时目录与 `WATCHSRV_OWNER_TOKEN`，从启动起跟踪本轮进程；清理时先保存归属证据并停止
watcher，再对全部经身份核验的本轮子进程执行 `SIGTERM` → 有界等待 → 必要时 `SIGKILL` 与直接
子进程 `wait`，最后以带外层超时的真实绑定探测确认端口已释放（`FREE`）且无活动/未知本轮进程
后才删除临时目录、进入下一组或判通过。异常时先输出并保留诊断与工作目录，绝不掩盖
`CLEANUP_FAIL` 或在清理失败后启动下一组。

### Linux 前置条件与命令

前置条件：Node.js 22（确认 `node` 指向待测的 Node 22）、POSIX `sh`、可读 `/proc`，以及
`timeout`、`setsid`、`kill`、`grep`、`sed`、`cut`、`tr`、`date`、`mktemp`、`sleep`。在**仓库根目录**
执行的命令统一见上方 [Run](#run) 的「常驻服务重启测试命令」段。

可选环境变量：`WORK_ROOT`（临时目录父目录，默认 `/tmp`）、`LOG_DIR`（留空则不留原始
watcher 输出）、`START_TIMEOUT`、`RESTART_TIMEOUT`、`QUIET_SECS`（默认 8）、
`OLD_PID_TIMEOUT`（默认 30）、`REAP_TIMEOUT`（默认 15）、`KILL_GRACE_TIMEOUT`（默认 4）、
`CLEANUP_TIMEOUT`（默认 30）、`REQ_TIMEOUT`（默认 8）、`BIND_TIMEOUT`（默认 8）、
`WATCHER_TERM_WAIT`（默认 5）、`NODE_VER_TIMEOUT`（Node 版本自检预算，Linux 默认 10）。

### StarryOS 命令

在项目开发容器的仓库根目录执行，需能联网装 Node 22 闭包，或用 `NODE_APK_CACHE` 指向已
预取的离线包缓存；具体命令统一见上方 [Run](#run) 的「常驻服务重启测试命令」段。

`NODE_LANG_NODE_MAJOR=22` 让 `prebuild.sh` 走 Alpine v3.22 的 Node 22 闭包。默认套件
仍用 Node 24，本场景不改变这一默认值。

### 超时与判定标记

每条 HTTP 请求（`REQ_TIMEOUT=8`）、每次端口绑定探测（`BIND_TIMEOUT=8`）以及 Node 版本自检
（`NODE_VER_TIMEOUT=10`）均由 `node-bounded-run.sh` 通过外层 `timeout -k 2` 施加进程级硬超时，
并检查退出码与输出；启动与重启轮询以秒计期限并在请求前与返回后均检查，超期到达的有效响应
判为 `deadline_exceeded_<N>s_late_response_<M>s` 而非成功。

`CLEANUP_TIMEOUT`（默认 30）的机制**不同**：它不是由 `timeout -k 2` 施加的进程级硬超时，
而是**整组清理阶段的总截止时间**。清理内的每个等待阶段（`WATCHER_TERM_WAIT`、
`REAP_TIMEOUT/2`、`KILL_GRACE_TIMEOUT`）各自有独立预算并被夹到该截止时间之内，因此其总和
仍可能超过 `CLEANUP_TIMEOUT`。超期时驱动**判清理失败**（记录 `cleanup_deadline_exceeded`、
`cleanup_deadline_exceeded_after_probe` 或 `port_probe_skipped_past_deadline` 并输出
`CLEANUP_FAIL`、退出非零），**不会强制中止**正在进行的清理；也不会在已过截止时仍报告
`verified_clean`。若需要真正的强制停止，须由更外层的 `timeout` 或 QEMU 的整体
`timeout = 1800` 负责。

| 环境 | 启动等待 | 重启等待 | 其他 |
| --- | --- | --- | --- |
| Linux 宿主 | `START_TIMEOUT=90` | `RESTART_TIMEOUT=90` | 驱动默认值 |
| StarryOS x86_64 QEMU（无 KVM） | `START_TIMEOUT=240` | `RESTART_TIMEOUT=240` | 由专用 toml 的 `shell_cmd` 传入；toml 整体 `timeout = 1800` |

无 KVM 的 QEMU 启动与重启明显慢于 Linux 宿主，因此客机预算抬到 240s；Linux 运行仍用 90s
默认值（具体实测耗时与日志见 PR 描述）。

判定标记：

- **成功**：输出 `WATCHSRV RESULTS: PASS=<n> FAIL=0 SKIP=0 TOTAL=<n>`、`WATCHSRV RESULT_SUMMARY control=PASS formal=PASS`，末行输出 `TEST PASSED`。
  专用 toml 的 `success_regex = ['(?m)^TEST PASSED\s*$']`。
- **失败**：输出 `WATCHSRV FAIL [...]` 或 `WATCHSRV CLEANUP_FAIL ...`、`WATCHSRV RESULTS: ... FAIL=<m>`、`WATCHSRV RESULT_SUMMARY ...` 与末行 `TEST FAILED`（绝不打印 `TEST PASSED`；若清理失败则保留诊断与工作目录，也不启动下一组）。
  专用 toml 的 `fail_regex = ['(?i)\bpanic(?:ked)?\b', '(?m)^TEST FAILED\s*$']`。

### 已验证范围

本场景**只在 Node.js v22.24.0 上验证过**，Linux 与 StarryOS 双端执行同一份脚本并均返回
`TEST PASSED`（具体 PID、端口与实测日志见 PR 描述）。

已验证范围与未验证项：

- **已验证**：Node 22（`v22.24.0`）、`x86_64`、Linux 宿主与 StarryOS（QEMU UEFI，无 KVM）
  双端、原地写回（truncate+write，inode 保持不变）。对照组不修改文件时不发生重启；实验组
  原地修改文件后，原 watcher 保持存活，新子进程在原端口连续返回 `V2`，二次独占绑定返回
  `EADDRINUSE`，且旧子进程退出。
- **未验证**：Node 24 本场景未运行——Node 24 是**建议项**，不是已验证结论；其他架构
  （aarch64/riscv64/loongarch64）未运行；默认 367 项套件本轮未重跑，本场景使用定向入口。
- 早期实验里用 `sed -i` 替换文件曾在 StarryOS 超时，本轮**未复测**该保存方式，因此不写入
  结论。
- 未修改内核。
