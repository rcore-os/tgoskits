# nodecode

> StarryOS x86_64 QEMU 中的 Nodecode 编程 Harness 适配

本应用在 StarryOS 客户机内运行上游 Nodecode v0.1.22 发布物，让它在真实工作树上完成读写、搜索、shell 和 Git 操作，并验证前台 gateway、RPC 会话回放及离线 CLI。自动化测试只把模型端点替换为 loopback fixture；Nodecode、文件系统、子进程和 Git 都在被测系统上真实执行。

## 架构矩阵

| 架构 | 状态 | 说明 |
|------|------|------|
| x86_64 | 支持 | 上游只发布 `x86_64-linux` 制品 |
| aarch64 / riscv64 / loongarch64 | 不支持 | 上游没有对应发布物，也不在 guest 内自编译 SBCL |

## 固定制品

`prebuild.sh` 在下载后校验 SHA-256，校验失败不会展开或注入任何归档。共享缓存中的每个归档先写入同目录的唯一临时文件，校验成功后再原子替换目标，因此并发工作树不会删除或读到另一进程写了一半的归档。

| 制品 | 版本 | SHA-256 |
|------|------|---------|
| `nodecode-e25449a46-x86_64-linux.tar.gz` | v0.1.22 | `7ef4f0f58df859d4c22e84277511a3d06b68a631352b461f22e36c6df4ae71d1` |
| Debian `libc6` | 2.36-9+deb12u10 | `5dc83256f10ca4d0f2a53dd6583ffd0d0e319af30074ea6c82fb0ae77bd16365` |
| Debian `libsqlite3-0` | 3.40.1-2+deb12u1 | `f152f8a4c4c78bf5762e324bcdabd18a7211944a928435ff270ad337a27aaa5f` |
| Debian `libssl3` | 3.0.16-1~deb12u1 | `eaa2bab2130820f09361dc8186ddeb11d2a18ec5e5e3806f24414d5d8065a57a` |
| Alpine `python3` | 3.12.16-r0 | `0f107d0a2179138115b2c41537f381f642c1181d1f004d9e90898adcfb475d57` |

Nodecode 发布物的 `PT_INTERP` 是 `/lib64/ld-linux-x86-64.so.2`，直接 `DT_NEEDED` 只有 `libm.so.6` 和 `libc.so.6`；`libsqlite3.so.0`、`libssl.so.3`、`libcrypto.so.3` 由运行时的 `dlopen` 打开。预构建脚本用 `readelf` 从真实制品读取并打印这些值。

## 运行时装配

- 发布包完整解压到 `/opt/nodecode/`，保留 `src/src/`、`src/cells/`、`src/fasl/` 和 `src/nodecode.asd` 的相对布局；`/usr/local/bin/nodecode` 只是 `exec /opt/nodecode/nodecode "$@"` 的入口。
- glibc loader 和共享库来自固定 Debian 快照，loader 放到 `/lib64/ld-linux-x86-64.so.2`，其余库放到 `/lib/x86_64-linux-gnu/`。该 multiarch 目录在 glibc 默认搜索顺序中先于 `/usr/lib`，因此不会误加载基础镜像里同名的 musl `libssl.so.3` / `libcrypto.so.3`，也不设置全局 `LD_LIBRARY_PATH`。
- 基础镜像的 `/lib/ld-musl-x86_64.so.1`、`/usr/lib/libssl.so.3` 等保持原样；既有 musl 程序不受影响。
- `/etc/ssl/certs/ca-certificates.crt` 由基础 Alpine 镜像提供。
- 自动化驱动需要 Python。`prebuild.sh` 从 Alpine v3.23 的固定 `python3` APK 中只取解释器、`libpython3.12.so.1.0` 和标准库，放到 `/usr/bin`、`/usr/lib`；它不参与 Nodecode 自身的 glibc 运行时。
- Nodecode 的 shell 助手以 `setsid -w` 包装 `eval` 子进程，而基础镜像的 BusyBox `setsid` 没有 `-w`/`-f`。`programs/setsid.c` 编译为静态 musl 入口放到 `/usr/local/bin/setsid`，保留上游调用方式并返回真实子进程退出状态。Nodecode 的 `posix_spawn` 已把子进程放进独立进程组；shim 在 `setsid(2)` 返回 `EPERM`（已经是组长）时，对非 session leader 先通过 `/dev/tty` + `TIOCNOTTY` 脱离控制终端（`ENXIO` 表示已脱离），再原地 `exec`，使被跟踪 PID 保持进程组组长，`kill-tree(-pid)` 能覆盖 shell 及其子进程，同时保留 `session-argv` 的 `/dev/tty` 隔离。
- `build-x86_64-unknown-none.toml` 保持 `log = "Warn"`，让 QEMU 用例实际执行内核的用户态 fault 日志。SBCL 启动时会触发大量已处理的 NULL `SIGSEGV`（Linux 上相同）；该日志只记录 `pid`，避免逐条格式化完整 `Process` 取 PI mutex，也避免数百条长行拖慢串口。真实失败仍由应用断言、QEMU `fail_regex` 和内核 panic 捕获。

## 自动化入口

```bash
cargo xtask starry app qemu -t nodecode --arch x86_64
```

QEMU 配置：`qemu-x86_64.toml`。成功标记是最后一行 `TEST PASSED`；任何断言失败、任务未完成或超时都会输出 `TEST FAILED` 并返回非零。

`harness/nodecode_harness.py` 同一条脚本可在 Linux 和 StarryOS 上运行。Linux 基线：

```bash
python3 apps/starry/nodecode/harness/nodecode_harness.py \
    --binary /path/to/nodecode-e25449a46-x86_64-linux/nodecode \
    --root /tmp/nodecode-harness
```

`--root` 是父目录，不是本次运行目录：脚本在其下创建唯一的 `run-*` 目录，绝不删除调用方已有的目录。省略 `--root` 时使用系统临时目录下的新目录。

### 覆盖的行为

1. `--version` 包含 `0.1.22+e25449a46`，`--help` 包含 `serve [--store PATH]`。
2. 以独立 `HOME`、`NODECODE_HOME` 和 `history.db` 启动 `nodecode serve`；等待该进程写入 `history.db.owner`，核对 owner PID 与本次进程一致，再请求其 loopback `/healthz`。RPC 握手后以及停止 gateway 前都复核原进程仍存活、owner PID 与端口未变。
3. 用 `nodecode rpc` 发起一轮任务。fixture 返回一个 `eval` 工具调用，真实执行：
   - 读取并追加 `tracked.txt`；
   - `edit` 修改已跟踪文件；
   - `write-file` 创建 `created.txt`；
   - `grep -n needle tracked.txt`；
   - `sh -c 'printf shell-ok; exit 7'`；
   - `git diff -- tracked.txt`；
   - `sh -c 'sleep 600 & echo $! > nodecode-timeout-child.pid; wait'`，`:timeout 1`；PID 文件在本次 workspace 内，读取后删除，`verify_workspace` 确认未残留。
4. 断言工具结果包含搜索命中、shell 输出、`[exit 7]`、预期 diff 和超时行；独立读取磁盘并运行 `git diff` / `git status` 复核，不以 fixture 文本代替。fixture 只有在第二轮请求同时包含匹配的 `assistant.tool_calls` 和 `tool_call_id=call-eval-1` 的真实工具结果后才返回最终答复。超时后读取 `/proc/<child>/stat`，要求状态为 `gone` 或 `Z`，证明真实子命令已退出；同时断言 `TTY: TTY-CLOSED`，证明 eval 子进程已脱离控制终端。
5. 停止 gateway，保留同一 home 和 `history.db`，重新启动后以原 `session_id` 订阅；只从 `accumulated_frames` 回放中按原 `turn_id`、持久化 `event_id` 和完整 `result` 内容断言原 `turn.completed` 与 `eval` 工具结果，并等到该会话的 `replay_chunk_final` 才判定，不把新客户端实时帧或早期分片当作恢复证据；工作树结果仍在。
6. 停止后确认原端口不再响应。

## 手动终端与真实 HTTPS

```bash
cargo xtask starry app qemu -t nodecode --arch x86_64 \
    --qemu-config qemu-x86_64-manual.toml
```

启动后进入 StarryOS shell：

```sh
export HOME=/root
export NODECODE_HOME=/root/.nodecode
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
nodecode setup          # 或直接编辑 /root/.nodecode/config.jsonc
nodecode
```

手动检查项：

- 在 guest PTY 中进行两轮对话；
- 中途改变终端窗口尺寸，确认界面按新尺寸重绘、后续输入可用；
- 正常退出后确认回到 shell，`stty -a` / `reset` 显示终端模式已恢复；
- 临时配置一个真实 HTTPS provider（`providers.<id>.base_url`、`api_key` 和 `general.default_model`），发起一轮请求并确认证书校验成功。

真实密钥只放在临时 home 或临时配置中，不写入 `apps/`、rootfs、fixture、日志或提交记录。自动化测试不访问外网，也不读取真实模型凭据。

## 验证记录

| 入口 | 命令 | 结果 |
|------|------|------|
| Linux 基线 | `python3 harness/nodecode_harness.py --binary <release>/nodecode --root /tmp/nc-harness` | `TEST PASSED`，退出 0；gateway 1/2、owner 复核、`/healthz`、RPC、eval 和按 `event_id` 的重启回放均通过 |
| StarryOS QEMU | `cargo xtask starry app qemu -t nodecode --arch x86_64` | `TEST PASSED`；`log = "Warn"` 下实际执行 pid-only fault 日志，并验收超时子进程退出 |
| 手动入口 | `cargo xtask starry app qemu -t nodecode --arch x86_64 --qemu-config qemu-x86_64-manual.toml` | 启动到 `root@starry:~#`；TUI 窗口缩放和真实 HTTPS 待人工验收 |
| 负向 | 只返回工具调用、不返回最终回答的 fixture，第二轮未携带 `call-eval-1` 工具结果，或超时子进程仍存活 | 输出 `TEST FAILED`，退出码 1 |

guest 侧首个失败边界是内核在逐条记录 SBCL 正常启动的 NULL `SIGSEGV` 时，`Process::fmt` 取 PI mutex 可能触发 scheduler safe point panic；旧实现还会把完整 `Process` 写进串口，数百条长行显著拖慢启动。故障日志改为只记录 `pid` 后，`build-x86_64-unknown-none.toml` 保持 `log = "Warn"`，QEMU 用例实际执行该行并通过；`MAP_32BIT` 被裁剪仅留下 `unknown mmap flags: 16482`，未形成确定性 ABI 缺口。Nodecode 的 `setsid -w` 由静态 musl shim 补齐；shim 在 `posix_spawn` 已设置进程组时保持被跟踪 PID 为组长，QEMU 用例用 `sleep 600` 验证超时后子进程为 `gone`/`Z`。旧 fork 路径在同一用例中让 eval 挂起并输出 `TEST FAILED`；EPERM 原地 exec 但未脱离 tty 时探针为 `TTY-OPEN` 并 `TEST FAILED`；加入 `TIOCNOTTY` 后为 `TTY-CLOSED`，`TEST PASSED`。

## 范围与限制

- 只验证上游发布的 x86_64 Linux 制品；不移植独立 SBCL、不扩展其他架构或板卡、不接入自动更新或 systemd。
- 自动化使用 `--pristine` 运行，不加载 layer、cells 或后台服务；这不改变发布包的 `src/` 布局或 ELF 解释器。
- 真实 HTTPS 和 TUI 的窗口缩放/终端恢复属于手动验收，不在 QEMU 自动化中伪造。
- 如果 guest 出现与 Linux 不同的 ABI 行为，先提取最小复现，再按 Linux 语义在 `test-suit/starryos` 的对应分类中修复；不在应用里吞错误或预设内核改动。
