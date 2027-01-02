# Starry node-lang App — Node.js 24 language + stdlib carpet suite

This app runs an industrial, carpet-coverage **Node.js 24 (V8)** language + core
API test suite inside Starry QEMU, across `x86_64 / aarch64 / riscv64 /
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

To include Bash when running this app, set `NODE_LANG_WITH_BASH=1`. The
[shared Node provisioning script](../node-provision-common/node-provision.sh)
copies `/bin/bash` and its shared libraries into the rootfs overlay. The default
(`0`) leaves Bash out. For offline builds with Bash enabled, the target
architecture's APK cache must also contain `ncurses-terminfo-base`, `ncurses-libs`, `readline`,
and `bash`.

> **`icu-data-full` is required.** Alpine's `icu-libs` ships only a data-less stub
> `libicudata`; the real 31.8 MB `icudt76l.dat` is in the separate
> `icu-data-full` package. Without it `Intl.NumberFormat` / `Intl.DateTimeFormat`
> / `Number.toLocaleString` throw `Icu error`. The carpet exercises `Intl`, so the
> data package is provisioned and the `/usr/share/icu` tree is copied into the
> overlay.

## Layout

```text
apps/starry/node-lang/
  prebuild.sh                  # stage Node 24, ICU data, optional Bash, and carpets in the overlay
  build-<target>.toml          # Starry build config (4 targets)
  qemu-<arch>.toml             # QEMU run config (4 arches)
  node/
    run_node_carpet.sh         # on-target gate: runs node-carpet.js and node-process-watch.js, prints TEST PASSED iff both succeed
    node-carpet.js             # language + stdlib carpet (367 checks on node v24.22.3 — a few are version-gated for newer majors; prints NODE_CARPET_OK)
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
major. It is **host-validated** on the build machine and staged into the rootfs
for inspection, and is NOT part of the Starry on-target gate. Specifically, the
three test surfaces in this app have distinct scopes:

- **Full CLI option check (`node-cli-carpet.sh`)**: validates the complete 184-check
  `node` CLI option and `NODE_*` env-var surface on the host build machine rather
  than gating it inside QEMU (its `--watch` check only runs a bounded single-shot
  script printing `WATCHRUN` and exiting).
- **Default on-target suite (`run_node_carpet.sh` via `qemu-<arch>.toml`)**: runs
  the default language and stdlib gate (`node-carpet.js`, 367 checks) plus the
  process-model and watch gate (`node-process-watch.js`, 16 checks) across the
  four architectures and does not invoke `node-watch-service-restart.sh` or
  `qemu-x86_64-watch-service.toml`.
- **Opt-in x86_64 persistent-service `--watch` restart test
  (`qemu-x86_64-watch-service.toml` + `node/node-watch-service-restart.sh` +
  `node/watch-service-target.cjs`)**: an independent, opt-in Starry x86_64 QEMU
  scenario (select Node.js 22 via `NODE_LANG_NODE_MAJOR=22`) that verifies a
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
    node-bounded-run.sh           # shared POSIX sh bounded-command helpers (run/runrc/run_split backed by timeout)
    node-watch-service-restart.sh # thin POSIX sh entry: loads node-bounded-run.sh, bounded version check, runs the driver
    watch-service-driver.cjs      # scenario driver (Node 22): direct watcher handle, private service records, per-group cleanup
    watch-service-target.cjs      # watched 127.0.0.1 HTTP target replying <MARKER>:<pid>:<runid>:<port> and writing ownership records
```

## Run

```bash
cargo xtask starry app qemu -t node-lang --arch aarch64
cargo xtask starry app qemu -t node-lang --arch riscv64
cargo xtask starry app qemu -t node-lang --arch loongarch64
cargo xtask starry app qemu -t node-lang --arch x86_64
```

Success criterion: `run_node_carpet.sh` prints `TEST PASSED` on its final line iff
`node-carpet.js` printed `NODE_CARPET_OK` and `node-process-watch.js` printed
`NODE_PROCESS_WATCH_OK` with zero failures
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

- **Starry x86_64 QEMU**（在项目开发容器的仓库根目录执行，需联网准备 Alpine v3.22
  Node 22 闭包，或用 `NODE_APK_CACHE` 指向离线包缓存；无 KVM 场景下专用 toml 将
  `START_TIMEOUT=240`、`RESTART_TIMEOUT=240`，整体 `timeout = 1800`）：

```bash
NODE_LANG_NODE_MAJOR=22 cargo xtask starry app qemu -t node-lang --arch x86_64 \
  --qemu-config apps/starry/node-lang/qemu-x86_64-watch-service.toml
```

判定标记：成功时输出 `WATCHSRV RESULT_SUMMARY control=PASS formal=PASS` 且末行打印
`TEST PASSED`（`success_regex = ['(?m)^TEST PASSED\s*$']`）；失败时打印 `WATCHSRV FAIL ...`
或 `WATCHSRV CLEANUP_FAIL ...` 与 `TEST FAILED`（`fail_regex` 匹配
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

> **Known risk — Starry V8 mmap pressure (#242).** Node/V8 reserves a large
> virtual-memory "cage" at startup and is sensitive to the kernel `mmap` policy;
> Starry issue #242 tracks V8 mmap pressure that has blocked heavier Node
> workloads (npm/vite/astro). This carpet uses **no native addons and no heavy JS
> graph**, so it is the lightest possible Node workload — but the on-target boot
> is still the real test of whether plain `node` starts and runs under Starry.
> The host stage (below) validates that the staged binary + closure are correct
> and the carpet is green under qemu-user; whether V8 initializes under the
> Starry kernel mmap path is verified by the on-target run.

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
| 常驻服务重启测试 | `node-watch-service-restart.sh` + `node-bounded-run.sh` + `watch-service-driver.cjs` + `watch-service-target.cjs` | `qemu-x86_64-watch-service.toml`（仅 x86_64） | 否，**按需运行** | 验证同一 watcher 下服务进程更换后能否继续在原地址提供新版本响应 |

复现命令见 [Run](#run)。两个宿主入口都要求同目录下有 `node-bounded-run.sh`。
独立场景还需要 Node.js 22、可写的临时目录、可读取的 `/proc` 和回环网络。
入口先限时查询 Node 版本，再运行 `watch-service-driver.cjs`。

### 测试与判定

- A 组保持文件不变。首次确认 V1 后继续请求至少 8 秒，每次都应由同一 PID 响应。
- B 组先确认两次 V1，再原地写回入口并核对 inode。原 watcher 必须仍存活，
  原端口应连续两次由同一新 PID 返回 V2，重复绑定应得到 `EADDRINUSE`，
  还要独立确认旧进程已退出。每次 HTTP 响应均须完整、状态码为 200，
  正文的版本、PID、轮次和端口必须完全匹配。
- 每组独立创建工作目录和 watcher。驱动保留直接子进程句柄，并核对独立会话与进程组。
  服务监听后向本轮私有文件登记身份。驱动在首个请求前核对登记信息、父子关系与
  进程组，失败立即停止该组。HTTP 响应只用于断言。
- watcher 的身份、独立会话和本轮标记验证成功后才记录 PGID。清理保留直接子进程
  句柄及已登记 PID 的身份复核，先停止 watcher，再处理已验证的服务和登记子进程。
  对非直接子进程，每次发信号前复核启动时间、会话、进程组和本轮标记；收到 SIGINT
  或 SIGTERM 后仍执行清理，本次测试判失败。
- 既有回收和端口检查结束后，在删除工作目录及输出 `verified_clean` 前，对已验证且
  大于 1 的整数 PGID 用信号 0 做最终探测。仅 `ESRCH` 证明组已空；探测成功表示组仍
  存在，`EPERM` 或其他不确定结果也不能报空。必要时只在原清理截止内短暂复核已经
  开始的回收，不等待晚生子进程自行退出。
- 组仍存在、状态未知，或 watcher 已启动但归属未验证时，保留工作目录和
  `cleanup-diagnostics.txt`，输出 `CLEANUP_FAIL` 并非零退出；A 组失败不启动 B 组，
  也不输出该组 `verified_clean` 或 `TEST PASSED`。从未启动 watcher 不额外要求组归属。
  不向未确认身份的进程或整组发 TERM/KILL，信号 0 只做查询，不扫描全局 `/proc`、不使用
  `pkill` 或按路径清扫；未知残留交给外层隔离环境回收。若驱动被 SIGKILL，同样由外层
  环境回收。

### Linux 晚生子进程回归

以下命令只使用仓库中的四个正式脚本，在独立用户、PID、挂载和网络命名空间内创建临时
`TARGET_SOURCE`，不依赖本地日志目录或个人工具脚本，也不向正式服务加入故障开关。需要
Node.js 22.24.0 在 `PATH`，以及 `python3`、`unshare`、`mount`、`ip`、可写的 `/tmp`、可读
的 `/proc` 和回环网络。入口还使用常规 POSIX shell 工具 `sh`、`timeout`、`kill`、`grep`、
`sed`、`tr`、`date`、`sleep`、`dirname` 和 `pwd`；宿主须允许上述命名空间。不要改为普通
宿主进程裸跑。

在仓库根目录执行下列命令。入口返回 1 是该故障注入的预期结果；只有进程观察、组检查、
诊断和输出断言全部成立，命令才以 0 输出 `OUTER_VERIFICATION=PASS`。命令不向未知 PID
或进程组发送终止信号，对已验证的 A 组仅用信号 0 查询；晚生 `sleep 15` 由命名空间
退出时回收，不计作脚本清理成功。

```bash
unshare --user --map-root-user --pid --fork --mount-proc --mount --net python3 - <<'PY'
import os, re, shutil, subprocess, sys, tempfile
from pathlib import Path

def check(ok, message):
    if not ok:
        raise AssertionError(message)

run = None
try:
    check(os.getpid() == 1, 'PID 1 required')
    subprocess.run(['mount', '-t', 'tmpfs', 'tmpfs', '/var/run'], check=True)
    subprocess.run(['ip', 'link', 'set', 'lo', 'up'], check=True)
    node = shutil.which('node'); check(node, 'node missing')
    version = subprocess.check_output([node, '--version'], text=True).strip()
    check(version == 'v22.24.0', f'expected Node v22.24.0, got {version}')
    source = Path('apps/starry/node-lang/node').resolve()
    run = Path(tempfile.mkdtemp(prefix='late-regression-', dir='/tmp'))
    staged = run / 'node'; staged.mkdir()
    names = ('node-watch-service-restart.sh', 'node-bounded-run.sh',
             'watch-service-driver.cjs', 'watch-service-target.cjs')
    for name in names:
        shutil.copy2(source / name, staged / name)
    target = staged / 'watch-service-target.cjs'; original = target.read_text()
    addition = """  if (!global.child && RUN_ID.startsWith('A-')) {
    global.child = require('node:child_process').spawn('sleep', ['15'], {stdio:'ignore'});
    fs.writeFileSync(process.env.WORK_ROOT + '/late', String(global.child.pid));
  }
"""
    check(original.count('  res.writeHead(') == 1, 'injection anchor changed')
    target.write_text(original.replace('  res.writeHead(', addition + '  res.writeHead(', 1))
    work = run / 'work'
    env = dict(os.environ, NODE=node, WORK_ROOT=str(work), TARGET_SOURCE=str(target), QUIET_SECS='1')
    result = subprocess.run(['sh', str(staged / 'node-watch-service-restart.sh')], env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=90)
    log = result.stdout; print(log, end='')
    m = re.search(r'WATCHSRV run=A ownership OK watcher_pid=(\d+)', log); check(m, 'A watcher ownership missing')
    pgid = int(m.group(1)); late = int((work / 'late').read_text())
    raw = Path(f'/proc/{late}/stat').read_text(); f = raw[raw.rfind(')') + 2:].split()
    state, ppid, actual_pgid, sid = f[0], int(f[1]), int(f[2]), int(f[3])
    try:
        os.kill(-pgid, 0); present = True
    except ProcessLookupError:
        present = False
    print(f'entry_rc={result.returncode} watcher_pgid={pgid} late_pid={late} state={state} '
          f'ppid={ppid} pgid={actual_pgid} sid={sid} group_present={present}')
    check(result.returncode == 1, f'expected entry rc=1, got {result.returncode}; old driver may have misreported success')
    check(state in ('S', 'R') and ppid == 1 and actual_pgid == pgid and sid == pgid, raw)
    check(present, 'late child group unexpectedly empty')
    check(f'group_not_empty:{pgid}' in log and 'WATCHSRV CLEANUP_FAIL group=A' in log, log)
    check(log.index('WATCHSRV CLEANUP_FAIL group=A') < log.index(f'group_not_empty:{pgid}') < log.index('TEST FAILED'), log)
    check('WATCHSRV cleanup: verified_clean group=A' not in log, log)
    check('WATCHSRV run=B ' not in log and 'TEST PASSED' not in log, log)
    check(log.count('TEST FAILED') == 1, log)
    ds = list(work.glob('watchsrv-A-*/cleanup-diagnostics.txt')); check(len(ds) == 1 and f'group_not_empty:{pgid}' in ds[0].read_text(), ds)
    shutil.rmtree(run)
    print('OUTER_VERIFICATION=PASS (expected entry failure was detected)')
except Exception as error:
    detail = f'; preserved_run={run}' if run is not None else ''
    print(f'OUTER_VERIFICATION=FAIL: {error}{detail}', file=sys.stderr); sys.exit(1)
PY
```

在临时副本中仅把驱动替换为 `fcfed28b7` 版本可作旧版负对照。若旧驱动误报，同一命令应
输出 `OUTER_VERIFICATION=FAIL` 并指出旧驱动误报；该非零表示检出反例，不是测试通过。

### 时间预算

以下环境变量以秒为单位。各阶段使用单调时钟，单次等待受剩余预算约束。

| 变量 | Linux | Starry x86_64 专用配置 | 范围 |
| --- | ---: | ---: | --- |
| `NODE_VER_TIMEOUT` | 10 | 30 | 入口的 Node 版本查询 |
| `START_TIMEOUT` | 90 | 240 | 启动 watcher 前至首次确认 V1 |
| `RESTART_TIMEOUT` | 90 | 240 | 原地写回前至首次确认 V2 |
| `REQ_TIMEOUT` / `BIND_TIMEOUT` | 8 | 8 | 单次 HTTP 请求或绑定探测 |
| `OLD_PID_TIMEOUT` | 30 | 30 | 等待旧服务退出 |
| `CLEANUP_TIMEOUT` | 30 | 30 | 每组清理总预算，含端口和目录复核 |

同步文件操作返回后会复核截止时间，超时判失败。QEMU 配置另设 1800 秒整体上限。
成功示例应同时包含以下汇总和末行，且入口退出码为 0。

```text
WATCHSRV RESULTS: PASS=2 FAIL=0 SKIP=0 TOTAL=2
WATCHSRV RESULT_SUMMARY control=PASS formal=PASS
TEST PASSED
```

### 已验证范围

最终驱动已在 Linux x86_64 的 Node.js 22.24.0 与 24.15.0 上通过正常 A→B、晚生
子进程拒绝、组状态未知、非法 PGID、watcher 归属未验证、从未启动 watcher 和已登记
子进程清理场景。Starry x86_64（QEMU UEFI，无 KVM）使用 Node.js 22.24.0 在同一次
启动中先通过正常 A→B，再让晚生子进程场景以 `CLEANUP_FAIL` 返回 1；B 未启动，独立
观察确认子进程存活且属于原 PGID/SID，组探测返回 `true`。尚未验证 Starry 的 Node.js
24、其他架构、实体板卡或默认 367 项套件。
