# StarryOS 多终端代理复用应用

本目录在 StarryOS `x86_64` 与 `aarch64` QEMU 客户机中集成上游未修改的 `cmux-tui` 终端复用器（来自 `manaflow-ai/cmux` 仓库下的跨平台 Rust 与 `libghostty-vt` 终端子项目 `cmux-tui/`，官方提供 `cmux-tui-linux-x64` 与 `cmux-tui-linux-arm64` 静态 `musl` 发行包，独立于该仓库根目录的 macOS 桌面应用）以及 Node.js 24 LTS、`dropbear` SSH 等客户机工具；在 `x86_64` 目标上同时复用仓库现有的 Claude Code 与 Codex CLI 产物。默认入口执行零外网依赖的五阶段离线验收，同时提供交互式端口转发配置，支持宿主机或局域网机器通过原生 `cmux remote` WebSocket 与 SSH 跨终端、跨机器协同。

## 1. 组件构成

本应用仅使用上游官方发布的静态或原生 `musl` 二进制产物与本地静态编译的伪终端测试探针，既不修改上游源码，也不向仓库提交二进制文件。由于上游 `cmux-tui` 官方预编译静态 `musl` 包覆盖 `x86_64` 与 `aarch64`，而仓库现有的 `apps/starry/claude-code` 与 `apps/starry/codex-cli` 仅提供 `x86_64` 架构产物，本应用在 `x86_64` 与 `aarch64` 上均提供完整的 `cmux-tui` 多终端与远程桥接能力，并在 `x86_64` 上额外打包验证 `claude` 与 `codex`。

### 1.1 资产与叠加层

`prebuild.sh` 在准备 `$STARRY_OVERLAY_DIR` 叠加层时对外部二进制执行固定版本与 SHA-256 摘要校验，在 `x86_64` 上直接复用 `apps/starry/claude-code` 与 `apps/starry/codex-cli` 位于 `target/` 下的缓存目录；对于 Alpine `v3.23` 客户机运行工具，脚本先由宿主机原生 `curl` 经 HTTPS 拉取 `APKINDEX.tar.gz` 与所需 `.apk` 包至本地缓存仓库，再调用暂存根目录内的 `/sbin/apk add --no-network` 配合 `--keys-dir` 完成离线公钥签名校验与解包，提取 `bash`、`curl`、`dropbear` SSH 组件、`nodejs`（含 `icu-data-full` 与按需解包的 `npm.tar.gz`）以及 `aarch64` 所需的 `ripgrep`。叠加层中各组件的版本、目标路径与来源如下：

| 组件名称 | 锁定版本与适用架构 | 客户机目标路径 | 宿主机缓存与构建来源 |
| --- | --- | --- | --- |
| `cmux-tui` 与 `cmux-tui-hook` | `0.13.4` (`x86_64`、`aarch64`) | `/usr/local/bin/cmux-tui`、`/usr/local/bin/cmux`、`/usr/local/bin/cmux-tui-hook` | `target/cmux-tui/assets/0.13.4-<arch>/` |
| `claude` | `2.1.331` (仅 `x86_64`) | `/usr/local/bin/claude` | `target/claude-code/assets/2.1.331/` |
| `codex` 与内置 `rg` | `0.115.0-linux-x64` / `15.1.0` (仅 `x86_64`) | `/usr/local/bin/codex`、`/usr/local/bin/rg` | `target/codex/assets/` |
| `bash`、`curl`、`dropbear` 与 `rg` | Alpine `v3.23` (`x86_64`、`aarch64`，其中 Alpine `rg` 在 `aarch64` 注入) | `/bin/bash`、`/usr/bin/curl`、`/usr/sbin/dropbear`、`/usr/bin/dbclient`、`/usr/bin/rg` 及依赖库 | `target/cmux-tui/guest-tools/<arch>/` |
| `node`、`npm` 与 `npx` | Alpine `v3.23` Node 24 LTS (`x86_64`、`aarch64`) | `/usr/bin/node`、`/usr/bin/nodejs`、`/usr/local/bin/npm`、`/usr/local/bin/npx`、`/usr/share/icu/` | `target/cmux-tui/guest-tools/<arch>/`（附带用户态 `fix-proctitle.js` 标题保护） |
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
    Left->>Server: "terminal <right> write (--bytes-base64 含回车) 下发检索任务"
    Right->>Server: "UserPromptSubmit (state=working) -> rg 检索 -> notification create"
    Right->>Server: "terminal <left> write (--bytes-base64 含回车) 回传结果"
    Runner->>Server: "pty-attach-probe 附加分离 / SSH 查询 / remote connect 映射套接字"
```

由于 `cmux-tui-hook` 提交状态帧后立即返回以免阻塞主循环，`tests/cmux-tui-smoke.sh` 通过读取 `agent list` 条件状态确认 `working` 与 `idle` 迁移；同时 `libghostty-vt` 在服务端统一解析终端控制序列，使 `screen read` 与跨机客户端均可获取剥离转义码后的屏幕文本。

### 1.3 宿主依赖

在 `x86_64` 目标上，由于原生 `linux-x64-musl` 版 Claude Code 依赖 AVX/AVX2 指令集，离线门禁配置 `qemu-x86_64.toml` 将客户机处理器型号设为 `Haswell` 以兼容无 KVM 的持续集成环境，本地交互配置 `qemu-x86_64-interactive.toml` 则启用宿主机硬件虚拟化加速（`-enable-kvm -cpu host -smp 4 -m 8G`，运行用户需具备宿主机 `/dev/kvm` 读写权限），两者均通过 UEFI 启动；在 `aarch64` 目标上，`qemu-aarch64.toml` 与 `qemu-aarch64-interactive.toml` 采用 `-cpu cortex-a72` 走动态平台裸二进制启动路径。宿主机需具备对应目标内核构建所需的 `x86_64-linux-musl-gcc` 或 `aarch64-linux-musl-gcc`（跨架构暂存 Alpine `aarch64` 软件包时还需 `qemu-aarch64-static` 或 `qemu-aarch64`；若无外部交叉 GCC，`pty-attach-probe` 亦可由宿主 `clang` 与 `ld.lld` 配合基础镜像 sysroot 编译），以及 `curl`、`tar`、`sha256sum`、`readelf`、`fakeroot`、`debugfs`、`e2fsck` 和 `resize2fs`。

## 2. 运行与交互

默认入口执行零外网依赖的确定性五阶段离线验收，手动体验或多机器联调则显式指定 `qemu-<arch>-interactive.toml`。

### 2.1 离线冒烟验收

通过仓库统一任务入口分别构建 `x86_64` 或 `aarch64` StarryOS 内核、准备叠加层并在 QEMU 中启动自动验收：

```bash
cargo xtask starry app qemu -t cmux-tui --arch x86_64
cargo xtask starry app qemu -t cmux-tui --arch aarch64
```

`qemu-x86_64.toml` 与 `qemu-aarch64.toml` 在客户机登录提示符出现后自动运行 `/usr/bin/cmux-tui-smoke.sh`。脚本依次验证五项行为，任一断言失败均输出诊断日志与 `STARRY_CMUX_TUI_FAILED` 并令外层命令返回非零退出码：

1. 校验 `cmux-tui`、`rg`、`git`、`bash`、`curl`、`node`（含 `Intl` ICU 格式化）版本以及预置 `npm`、`npx` 归档完整性（在 `x86_64` 上同时校验 `claude` 与 `codex` 版本），执行 `cmux-tui agent hook install claude codex` 确认生命周期钩子就绪。
2. 启动带 `--remote --remote-ws 127.0.0.1:7789` 的 `cmux-tui server start` 守护进程，创建 `agents` 工作区并拆分为左右两个独立伪终端。
3. 在两个伪终端内并发执行真实子进程负载（`x86_64` 执行 `claude` 与 `codex` 二进制，`aarch64` 执行 `node` 与 `rg`/`git`）及带 SGR 颜色序列的状态输出，通过 `screen wait` 与 `screen read` 验证 `libghostty-vt` 正确剥离 ANSI 转义码。
4. 运行双终端双向协同闭环：两侧通过 `cmux-tui-hook` 上报生命周期；左侧终端经 `agent list` 发现右侧终端并下发 Git 仓库检索任务；右侧终端切换至 `working`、调用 `rg` 计算行号与 SHA-256、写入会话通知并反向回传结果，最终两侧均回到 `idle`。
5. 运行 `pty-attach-probe` 验证整会话与 `--terminal <id>` 单终端附加分离，启动 `dropbear` 通过真实 SSH 会话校验终端列表，并通过 `cmux-tui remote connect ws://127.0.0.1:7789/v1/link --carrier --headless --local-socket` 验证跨网络套接字映射及通知回传，最后执行 `server stop` 并打印 `STARRY_CMUX_TUI_PASSED`。

所有阶段完成后，`ostool` 匹配到 `(?m)^STARRY_CMUX_TUI_PASSED\s*$` 并正常结束 QEMU 会话。

### 2.2 手动与跨机器交互

交互配置 `qemu-x86_64-interactive.toml` 与 `qemu-aarch64-interactive.toml` 默认仅在宿主机本地回环地址 `127.0.0.1` 上将 `:2222` 转发至客户机 SSH `:22`、将 `:7788` 转发至客户机 `7788` 端口，避免默认向外部网络裸露控制端口（进入客户机终端后可按需自行配置环境变量或凭据文件）：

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

进入客户机 `root@starry:~#` 后，先在 `/root/.ssh/authorized_keys` 中配置允许接入的公钥并启动 `dropbear`，随后将 `--remote-ws` 仅绑定在客户机回环地址 `127.0.0.1:7788` 上，并通过 `cmux remote enroll create` 生成受权限保护的单次设备配对邀请码：

```sh
mkdir -p /root/.ssh /root/.local/state/cmux-remote
chmod og-w / 2>/dev/null || true
chmod 0700 /root /root/.ssh /root/.local /root/.local/state /root/.local/state/cmux-remote
dropbearkey -t ed25519 -f /root/.ssh/dropbear_ed25519_host_key
dropbear -r /root/.ssh/dropbear_ed25519_host_key -p 22

cmux agent hook install claude codex
cmux server start --session starry \
  --remote --remote-ws 127.0.0.1:7788 \
  --remote-state-dir /root/.local/state/cmux-remote &
until cmux --session starry server status >/dev/null 2>&1; do sleep 1; done
(
  umask 077
  cmux remote enroll create --session starry \
    --state-dir /root/.local/state/cmux-remote > /root/cmux.invite
)
```

在宿主机本地（直接访问 `127.0.0.1:2222`）或局域网另一台机器（通过宿主机 SSH 跳板 `-J <host-user>@<qemu-host>` 访问宿主机回环上的 `127.0.0.1:2222`）上，先通过已认证的客户机 SSH 会话建立本地回环端口转发并取回单次配对邀请文件，再凭邀请文件完成设备配对并挂载交互界面或导出本地控制套接字：

```bash
# 本机直连示例（跨机器联调时在 ssh 命令中增加 -J <host-user>@<qemu-host> 跳板）
mkdir -p -m 0700 ~/.local/state
(umask 077 && ssh -p 2222 root@127.0.0.1 "cat /root/cmux.invite" > ~/.local/state/cmux-starry.invite)
ssh -N -L 127.0.0.1:7788:127.0.0.1:7788 -p 2222 root@127.0.0.1 &

# 凭邀请文件发起首次认证配对（如服务端处于审批模式，可在客户机执行 cmux remote enroll pending 与 approve <id> 确认）
cmux remote connect ws://127.0.0.1:7788/v1/link \
  --invite-file ~/.local/state/cmux-starry.invite \
  --headless --local-socket ~/.local/state/cmux-starry.sock

# 也可无需 WebSocket 端口，直接走已认证的 SSH 通道映射本地控制套接字或进入交互界面
cmux remote ssh root@127.0.0.1:2222 \
  --no-install --remote-binary /usr/local/bin/cmux-tui \
  --session starry --headless --local-socket ~/.local/state/cmux-starry.sock
```

除 WebSocket 配对隧道外，外部多个终端窗口也可通过已认证的 SSH 会话执行 `ssh -tt -p 2222 root@127.0.0.1 "cmux attach --session starry --terminal <term_id>"`（跨机器同样配合 `-J` 跳板）分别全屏挂载单个终端槽位。`--remote-ws-trusted-carrier` 会跳过设备配对并向所有可达连接直接授予终端写入与会话控制权限（`tests/cmux-tui-smoke.sh` 仅在客户机内部 `127.0.0.1:7789` 自环离线测试中使用该标志），跨机器联调时不得将其与 `0.0.0.0` 或 `--remote-ws-insecure-bind` 组合暴露在共享网络上。
