# StarryOS 多终端代理复用应用

本目录在 StarryOS `x86_64` 与 `aarch64` QEMU 客户机中集成上游未修改的 `cmux-tui` 终端复用器（来自 `manaflow-ai/cmux` 仓库下的跨平台 Rust 与 `libghostty-vt` 终端子项目 `cmux-tui/`，官方提供 `cmux-tui-linux-x64` 与 `cmux-tui-linux-arm64` 静态 `musl` 发行包，独立于该仓库根目录的 macOS 桌面应用）以及 Node.js 24 LTS、`dropbear` SSH 等客户机工具；在 `x86_64` 目标上同时复用仓库现有的 Claude Code 与 Codex CLI 产物。默认入口执行零外网依赖的五阶段离线验收，同时提供交互式端口转发配置，支持宿主机或局域网机器通过原生 `cmux remote` WebSocket 与 SSH 跨终端、跨机器协同。

## 1. 组件构成

本应用仅使用上游官方发布的静态或原生 `musl` 二进制产物与本地静态编译的伪终端测试探针，既不修改上游源码，也不向仓库提交二进制文件。由于上游 `cmux-tui` 官方预编译静态 `musl` 包覆盖 `x86_64` 与 `aarch64`，而仓库现有的 `apps/starry/claude-code` 与 `apps/starry/codex-cli` 仅提供 `x86_64` 架构产物，本应用在 `x86_64` 与 `aarch64` 上均提供完整的 `cmux-tui` 多终端与远程桥接能力，并在 `x86_64` 上额外打包验证 `claude` 与 `codex`。

### 1.1 资产与叠加层

`prebuild.sh` 在准备 `$STARRY_OVERLAY_DIR` 叠加层时对外部二进制执行固定版本与 SHA-256 摘要校验，在 `x86_64` 上直接复用 `apps/starry/claude-code` 与 `apps/starry/codex-cli` 位于 `target/` 下的缓存目录，并从对应架构的基础 Alpine `v3.23` 镜像暂存提取 `bash`、`curl`、`dropbear` SSH 组件、`nodejs`（含 `icu-data-full` 与按需解包的 `npm.tar.gz`）以及 `aarch64` 所需的 `ripgrep`。叠加层中各组件的版本、目标路径与来源如下：

| 组件名称 | 锁定版本与适用架构 | 客户机目标路径 | 宿主机缓存与构建来源 |
| --- | --- | --- | --- |
| `cmux-tui` 与 `cmux-tui-hook` | `0.13.4` (`x86_64`、`aarch64`) | `/usr/local/bin/cmux-tui`、`/usr/local/bin/cmux`、`/usr/local/bin/cmux-tui-hook` | `target/cmux-tui/assets/0.13.4-<arch>/` |
| `claude` | `2.1.331` (仅 `x86_64`) | `/usr/local/bin/claude` | `target/claude-code/assets/2.1.331/` |
| `codex` 与内置 `rg` | `0.115.0-linux-x64` / `15.1.0` (仅 `x86_64`) | `/usr/local/bin/codex`、`/usr/local/bin/rg` | `target/codex/assets/` |
| `bash`、`curl`、`dropbear` 与 `rg` | Alpine `v3.23` (`x86_64`、`aarch64`，其中 Alpine `rg` 在 `aarch64` 注入) | `/bin/bash`、`/usr/bin/curl`、`/usr/sbin/dropbear`、`/usr/bin/dbclient`、`/usr/bin/rg` 及依赖库 | `target/cmux-tui/guest-tools/<arch>/` |
| `node`、`npm` 与 `npx` | Alpine `v3.23` Node 24 LTS (`x86_64`、`aarch64`) | `/usr/bin/node`、`/usr/bin/nodejs`、`/usr/local/bin/npm`、`/usr/local/bin/npx`、`/usr/share/icu/` | `target/cmux-tui/guest-tools/<arch>/`（附带待内核 PR `#3357` 合入后移除的 `fix-proctitle.js` 防护） |
| `pty-attach-probe` | 本地源码静态编译 (`x86_64`、`aarch64`) | `/usr/libexec/cmux-tui/pty-attach-probe` | 由 `tests/pty_attach_probe.c` 经 `musl-gcc` 或 `clang` 配合 Alpine sysroot 静态编译 |
| `cmux-tui-smoke.sh` | 离线测试脚本 (`x86_64`、`aarch64`) | `/usr/bin/cmux-tui-smoke.sh` | 由 `tests/cmux-tui-smoke.sh` 注入 |

`axbuild` 在每次运行前复制独立的临时 Alpine `ext4` 根文件系统镜像，按 `min_free_mib` 预留磁盘空间并通过 `debugfs` 注入叠加层，运行结束后的临时状态不会回写基础镜像 `rootfs-<arch>-alpine.img`。

### 1.2 进程协同拓扑

客户机启动 `cmux-tui server start` 后，会话守护进程同时监听本地 Unix 域套接字 `CMUX_TUI_SOCKET`（通过 `SO_PEERCRED` 校验同行 UID）与可选的 `--remote-ws` WebSocket 端点，并经 `/proc/self/exe` 为每个终端槽位派生独立的 `__terminal-host` 进程与伪终端。多终端与跨机器客户端通过 `CMUX_TUI_HOOK` 与控制套接字协同的时序关系如下：

```mermaid
sequenceDiagram
    participant Runner as "测试脚本或远程客户端"
    participant Server as "cmux-tui server (--remote-ws)"
    participant Left as "左侧伪终端"
    participant Right as "右侧伪终端"

    Runner->>Server: "server start / workspace create / pane split"
    Server->>Left: "注入 CMUX_TUI_SOCKET 与 CMUX_TUI_TERMINAL_ID"
    Server->>Right: "注入 CMUX_TUI_SOCKET 与 CMUX_TUI_TERMINAL_ID"
    Right->>Server: "cmux-tui-hook codex SessionStart (state=idle)"
    Left->>Server: "cmux-tui-hook claude SessionStart & agent list 发现对端"
    Left->>Server: "terminal <right> write + keys enter 下发检索任务"
    Right->>Server: "UserPromptSubmit (state=working) -> rg 检索 -> notification create"
    Right->>Server: "terminal <left> write + keys enter 回传结果"
    Runner->>Server: "pty-attach-probe 附加分离 / SSH 查询 / remote connect 映射套接字"
```

由于 `cmux-tui-hook` 提交状态帧后立即返回以免阻塞主循环，`tests/cmux-tui-smoke.sh` 通过读取 `agent list` 条件状态确认 `working` 与 `idle` 迁移；同时 `libghostty-vt` 在服务端统一解析终端控制序列，使 `screen read` 与跨机客户端均可获取剥离转义码后的屏幕文本。

### 1.3 宿主依赖

在 `x86_64` 目标上，由于原生 `linux-x64-musl` 版 Claude Code 依赖 AVX/AVX2 指令集，`qemu-x86_64.toml` 与 `qemu-x86_64-interactive.toml` 将客户机处理器型号设为 `Haswell` 并通过 UEFI 启动；在 `aarch64` 目标上，`qemu-aarch64.toml` 与 `qemu-aarch64-interactive.toml` 采用 `-cpu cortex-a72` 走动态平台裸二进制启动路径。宿主机需具备对应目标内核构建所需的 `x86_64-linux-musl-gcc` 或 `aarch64-linux-musl-gcc`（跨架构暂存 Alpine `aarch64` 软件包时还需 `qemu-aarch64-static` 或 `qemu-aarch64`；若无外部交叉 GCC，`pty-attach-probe` 亦可由宿主 `clang` 与 `ld.lld` 配合基础镜像 sysroot 编译），以及 `curl`、`tar`、`sha256sum`、`readelf`、`fakeroot`、`debugfs`、`e2fsck` 和 `resize2fs`。

## 2. 运行与交互

默认入口执行零外网依赖的确定性五阶段离线验收，手动体验或多机器联调则显式指定 `qemu-<arch>-interactive.toml`。

### 2.1 离线冒烟验收

通过仓库统一任务入口分别构建 `x86_64` 或 `aarch64` StarryOS 内核、准备叠加层并在 QEMU 中启动自动验收：

```bash
cargo xtask starry app qemu -t cmux-tui --arch x86_64
cargo xtask starry app qemu -t cmux-tui --arch aarch64
```

`qemu-x86_64.toml` 与 `qemu-aarch64.toml` 在客户机登录提示符出现后自动运行 `/usr/bin/cmux-tui-smoke.sh`。脚本依次验证五项行为，任一断言失败均输出诊断日志与 `STARRY_CMUX_TUI_FAILED` 并令外层命令返回非零退出码：

1. 校验 `cmux-tui`、`rg`、`git`、`bash`、`curl`、`node`（含 `Intl` ICU 格式化）、`npm` 与 `npx` 版本（在 `x86_64` 上同时校验 `claude` 与 `codex` 版本），执行 `cmux-tui agent hook install claude codex` 确认生命周期钩子就绪。
2. 启动带 `--remote --remote-ws 127.0.0.1:7789` 的 `cmux-tui server start` 守护进程，创建 `agents` 工作区并拆分为左右两个独立伪终端。
3. 在两个伪终端内并发执行真实子进程负载（`x86_64` 执行 `claude` 与 `codex` 二进制，`aarch64` 执行 `node` 与 `rg`/`git`）及带 SGR 颜色序列的状态输出，通过 `screen wait` 与 `screen read` 验证 `libghostty-vt` 正确剥离 ANSI 转义码。
4. 运行双终端双向协同闭环：两侧通过 `cmux-tui-hook` 上报生命周期；左侧终端经 `agent list` 发现右侧终端并下发 Git 仓库检索任务；右侧终端切换至 `working`、调用 `rg` 计算行号与 SHA-256、写入会话通知并反向回传结果，最终两侧均回到 `idle`。
5. 运行 `pty-attach-probe` 验证整会话与 `--terminal <id>` 单终端附加分离，启动 `dropbear` 通过真实 SSH 会话校验终端列表，并通过 `cmux-tui remote connect ws://127.0.0.1:7789/v1/link --carrier --headless --local-socket` 验证跨网络套接字映射及通知回传，最后执行 `server stop` 并打印 `STARRY_CMUX_TUI_PASSED`。

所有阶段完成后，`ostool` 匹配到 `(?m)^STARRY_CMUX_TUI_PASSED\s*$` 并正常结束 QEMU 会话。

### 2.2 手动与跨机器交互

交互配置 `qemu-x86_64-interactive.toml` 与 `qemu-aarch64-interactive.toml` 将宿主机 `:2222` 转发至客户机 SSH `:22`、将 `:7788` 转发至客户机 `cmux-tui` 远程 WebSocket 端口（进入客户机终端后可按需自行配置环境变量或凭据文件）：

```bash
# 启动 x86_64 交互式会话（含 claude 与 codex）
cargo xtask starry app qemu \
  -t cmux-tui \
  --arch x86_64 \
  --qemu-config qemu-x86_64-interactive.toml

# 或启动 aarch64 交互式会话
cargo xtask starry app qemu \
  -t cmux-tui \
  --arch aarch64 \
  --qemu-config qemu-aarch64-interactive.toml
```

进入客户机 `root@starry:~#` 后，可直接使用上游原生 `cmux` 命令启动带远程监听的持久会话（或启动 `dropbear` 开放 SSH 挂载）：

```sh
cmux agent hook install claude codex
cmux server start --session starry \
  --remote --remote-ws 0.0.0.0:7788 \
  --remote-ws-insecure-bind --remote-ws-trusted-carrier \
  --remote-state-dir /root/.local/state/cmux-remote &
```

随后在宿主机或局域网另一台机器上，可直接使用原生 `cmux remote connect` 接入同一会话或将其映射为本地控制套接字跨机调度：

```bash
# 直接通过远程 WebSocket 挂载完整交互式 cmux-tui 界面
cmux remote connect ws://<host-ip>:7788/v1/link --carrier

# 或映射为本地套接字供宿主机侧脚本与其他代理直接调用 agent list / terminal write / screen read
cmux remote connect ws://<host-ip>:7788/v1/link --carrier --headless --local-socket ~/.local/state/cmux-starry.sock
```

若启用了 `dropbear` SSH 服务，也可从外部多个终端窗口通过 `ssh -tt -p 2222 root@<host-ip> "cmux attach --session starry --terminal <term_id>"` 分别无边框全屏挂载单个终端槽位。
