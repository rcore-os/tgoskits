# OpenSSH 应用测试

在 StarryOS 的 Alpine musl 根文件系统中验证 OpenSSH 服务端（`sshd`）与客户端（`ssh`、`scp`、`sftp`、`ssh-agent`、`ssh-keygen`）的常用能力，覆盖 `x86_64`、`aarch64`、`riscv64` 与 `loongarch64` 四个架构。该应用目前位于 `apps/.ignore` 中，不会进入默认批量发现，需要通过 `-t openssh` 显式运行。

## 1. 运行方式

本应用同时支持在 StarryOS QEMU 客户机内执行和在宿主机 Linux 上直接运行对照，两条路径共用同一份测试脚本 `openssh-test.sh`。

### 1.1 客户机运行

通过 `cargo xtask starry app qemu` 显式选择 `-t openssh` 与目标架构，构建对应目标的 StarryOS 内核并引导 Alpine 根文件系统执行自动化验收。

```bash
cargo xtask starry app qemu -t openssh --arch x86_64
cargo xtask starry app qemu -t openssh --arch aarch64
cargo xtask starry app qemu -t openssh --arch riscv64
cargo xtask starry app qemu -t openssh --arch loongarch64
```

客户机启动后若环境中尚未安装 `sshd`，`openssh-test.sh` 会自动执行 `apk add --no-cache openssh` 安装当前 Alpine 分支提供的 OpenSSH 软件包，因此运行依赖 QEMU user-mode 网络可访问 Alpine 镜像源。

### 1.2 宿主机对照

`openssh-test.sh` 保持 POSIX `/bin/sh` 兼容，所有密钥、临时配置、数据与日志均放置在独立目录 `/tmp/openssh-test-$$`，并通过 `allocate_ports` 动态选取 3 个空闲本地 TCP 端口、`trap cleanup EXIT INT TERM` 在退出时回收后台进程和临时目录，因此不会改写系统 `/etc/ssh/sshd_config` 或 `~/.ssh`，可直接在宿主机 Linux 上作为行为基准运行。

```bash
sh apps/starry/openssh/openssh-test.sh
```

宿主机运行要求系统已安装 `openssh-client` 与 `openssh-server`；当宿主环境存在 `python3` 时，`allocate_ports` 通过临时绑定 `127.0.0.1:0` 后立即关闭套接字的方式选取空闲端口，在无 `python3` 的客户机内则回退为扫描 `/proc/net/tcp` 与 `/proc/net/tcp6`。由于选取端口与后续 `sshd` 或转发监听建立之间仍存在 TOCTOU 窗口，该机制仅避免静态端口冲突而不保证多实例并发隔离，建议按单次串行方式运行。

## 2. 运行机制

整个测试由宿主侧预构建脚本注入测试入口，再按目标架构对应的构建配置与 QEMU 配置完成引导，最后由串口正则门禁判定通过或失败。

### 2.1 启动链路

宿主预构建阶段仅向 overlay 注入测试脚本，不预打包 OpenSSH 二进制；客户机进入 shell 提示符后自动执行 `shell_cmd`，完成软件包安装、隔离 `sshd` 启动与 14 项场景断言。

```mermaid
flowchart LR
    A["prebuild.sh"] --> B["overlay 注入 /usr/bin/openssh-test.sh"]
    B --> C["QEMU 引导 StarryOS Alpine"]
    C --> D["openssh-test.sh 安装并启动隔离 sshd"]
    D --> E["run_case 执行 14 项场景"]
    E --> F["success_regex 与 fail_regex 门禁判定"]
```

四个架构中，`x86_64` 与 `loongarch64` 使用动态平台 UEFI 引导，`qemu-x86_64.toml` 与 `qemu-loongarch64.toml` 均配置 `uefi = true` 和 `to_bin = true`，其中 `loongarch64` 配套在 `build-loongarch64-unknown-none-softfloat.toml` 中开启 `axplat-dyn/efi`；`aarch64` 与 `riscv64` 则以 `uefi = false` 和 `to_bin = true` 直接加载转换后的二进制内核镜像。

### 2.2 文件配置

目录内按“脚本入口 + 四架构内核构建配置 + 四架构 QEMU 运行配置”组织，每个文件分别承担 overlay 注入、内核特性选择和 QEMU 引导参数定义。

| 文件 | 关键配置或符号 | 职责 |
| --- | --- | --- |
| `prebuild.sh` | `STARRY_OVERLAY_DIR` | 以 `0755` 权限将 `openssh-test.sh` 安装到 overlay 的 `/usr/bin/openssh-test.sh` |
| `openssh-test.sh` | `allocate_ports`、`run_case`、`cleanup` | 生成隔离密钥与 `sshd_config`，顺序运行 14 项场景并统计 `PASS` / `FAIL` |
| `build-x86_64-unknown-none.toml` | `ax-driver/nvme`、`ax-driver/virtio-net` | 定义 x86_64 目标三元组、日志级别与驱动特性 |
| `build-aarch64-unknown-none-softfloat.toml` | `ax-runtime/display`、`ax-driver/virtio-net` | 定义 aarch64 目标与显示、块设备、网络驱动特性 |
| `build-riscv64gc-unknown-none-elf.toml` | `ax-driver/serial`、`ax-runtime/rtc` | 定义 riscv64 目标与串口、时钟及 VirtIO 驱动特性 |
| `build-loongarch64-unknown-none-softfloat.toml` | `axplat-dyn/efi`、`ax-driver/virtio-net` | 定义 loongarch64 目标并启用动态平台 UEFI 交接特性 |
| `qemu-x86_64.toml` | `uefi = true`、`to_bin = true`、`timeout = 600` | 通过 OVMF 引导 x86_64 客户机并触发 `/usr/bin/openssh-test.sh` |
| `qemu-loongarch64.toml` | `uefi = true`、`to_bin = true`、`timeout = 600` | 通过 OVMF 引导 loongarch64 客户机并触发 `/usr/bin/openssh-test.sh` |
| `qemu-aarch64.toml`、`qemu-riscv64.toml` | `uefi = false`、`to_bin = true`、`timeout = 600` | 直接引导 aarch64 与 riscv64 客户机并触发 `/usr/bin/openssh-test.sh` |

四套 QEMU 配置统一分配 `512M` 内存、挂载按架构匹配的 `rootfs-<arch>-alpine.img` NVMe 磁盘，并配置 `virtio-net-pci` 用户态网络以支持 `apk` 安装与本地回环通信。

### 2.3 判定门禁

四个 `qemu-*.toml` 共享一致的 `[[shell_check_steps]]` 与失败匹配规则，等待 `root@starry:` 提示符后发送 `/usr/bin/openssh-test.sh`，并根据串口输出决定任务结果。

| 判定项 | 配置规则 | 行为说明 |
| --- | --- | --- |
| 通过标记 | `success_regex = ["(?m)^OPENSSH_TEST_PASSED\\s*$"]` | 全部 14 项场景返回成功（`FAIL=0`）后输出并判定通过 |
| 失败标记 | `fail_regex` 含 `(?m)^OPENSSH_TEST_FAILED\s*$` | 端口分配、`sshd` 启动或任一场景失败时打印 `sshd.log` 并退出非零 |
| 内核异常 | `fail_regex` 含 `(?i)\bpanic(?:ked)?\b` | 串口日志出现内核 panic 时立即中止并判定失败 |
| 超时阈值 | `timeout = 600` | 600 秒内未匹配到通过标记则判定超时失败 |

`openssh-test.sh` 启动 `sshd` 后会轮询检查 `kill -0 "$SSHD_PID"` 与本地 SSH 连通性，若服务端提前退出则立即打印 `sshd.log` 并输出 `OPENSSH_TEST_FAILED`，避免无意义空等至超时。

## 3. 测试覆盖

`openssh-test.sh` 针对本地回环 `127.0.0.1` 上的隔离 `sshd` 实例组织了 14 个独立场景函数，涵盖远程执行、文件传输、端口转发、多路复用、保活超时、认证、伪终端与跳板代理等核心路径。

### 3.1 场景明细

每个场景通过 `run_case` 调用对应的 `case_*` 函数，失败不会阻断后续场景执行，脚本末尾统一打印 `SUMMARY: PASS=<n> FAIL=<m>`。

| 场景名 | 脚本函数 | 验证内容 |
| --- | --- | --- |
| `basic_and_pipes` | `case_basic_and_pipes` | 基础命令执行、非零退出码回传（`exit 42`）与 stdin/stdout 管道往返 |
| `large_stream` | `case_large_stream` | 1 MB 随机二进制流经 SSH 管道回环并核对 `sha256sum` |
| `scp` | `case_scp` | 递归目录上传与下载，使用 `diff -r` 校验目录树一致 |
| `sftp` | `case_sftp` | 批处理模式执行 `mkdir`、`put`、`ls`、`rename`、`get`、`rm`、`rmdir` 并用 `cmp -s` 校验内容 |
| `local_forward` | `case_local_forward` | `-L` 本地 TCP 端口转发并经转发端口建立第二条 SSH 会话 |
| `remote_forward` | `case_remote_forward` | `-R` 远程 TCP 端口转发并经转发端口建立第二条 SSH 会话 |
| `concurrent_sessions` | `case_concurrent_sessions` | 8 路并发独立 SSH 客户端同时执行命令并校验各自输出 |
| `control_master` | `case_control_master` | `-M -S` 建立 Unix 域套接字主连接，验证 `-O check`、复用执行与 `-O exit` |
| `keepalive` | `case_keepalive` | 正向校验 3 秒空闲会话收发 `type 80`/`type 82` 保活包；负向用 `SIGSTOP` 冻结单连接服务端会话，验证 `ServerAlive` 超时退出码 `255` 及 `not responding` 日志 |
| `auth_and_keytypes` | `case_auth_and_keytypes` | RSA 2048 密钥认证登录与未授权密钥拒绝访问 |
| `pty_session` | `case_pty_session` | `ssh -tt` 分配 `/dev/pts/*` 伪终端并验证 `tty` 与 `stty -a` |
| `proxy_jump` | `case_proxy_jump` | `ssh -F` 与 `-J` 跳板机嵌套 stdio forwarding |
| `ssh_agent_forward` | `case_ssh_agent_forward` | `ssh-agent` 托管私钥并通过 `-A` 转发在远端完成 `ssh-add -l` 与第二跳登录 |
| `scp_large_and_legacy` | `case_scp_large_and_legacy` | 4 MB 大文件 `scp` 校验 `sha256sum`，并在 OpenSSH 支持 `-O` 时验证传统 RCP 传输 |

### 3.2 验证边界

当前脚本面向单机回环自测设计：服务端监听 `127.0.0.1`、使用 `Subsystem sftp internal-sftp`、关闭密码认证与 `StrictModes`（`PasswordAuthentication no`、`StrictModes no`、`UsePAM no`），并以当前用户身份运行客户端与服务端。因此本脚本不依赖外部主机端口映射，也未覆盖默认双栈 `::` 监听、非 root 用户权限分离、`scp -p` 时间戳保留或 OpenRC `sshd` 系统服务管理等扩展场景。
