# 在 StarryOS 上运行 oh-my-pi

本应用在 x86_64 QEMU 客户机中运行 oh-my-pi 的 `omp` 命令，提供无需模型凭据的离线冒烟检查，以及带网络的手动交互入口。离线检查验证 CLI 和本地会话能否启动，不验证模型请求或终端交互。

## 1. 启动准备

在仓库根目录执行 `cargo xtask starry app qemu`，由任务工具准备内核、Alpine 根文件系统和应用文件。请先配置 [仓库开发环境](../../../docs/docs/quickstart/overview.md)；应用预构建还会使用 `bash`、`sha256sum` 和 `install`，首次下载或缓存校验失败时需要 `curl` 和宿主机网络。

### 1.1 发布包与缓存

[`prebuild.sh`](prebuild.sh) 使用上游 `v19.4.9` 的 `omp-linux-musl-x64` 发布包，不从源码构建 `omp`。脚本用固定的 SHA-256 校验下载产物和本地缓存；校验通过的二进制保存在 `target/oh-my-pi/omp-v19.4.9-linux-musl-x64`。随后，脚本通过 `$STARRY_OVERLAY_DIR` 将 `omp`、检查脚本和版本文件注入本次运行的根文件系统。

### 1.2 客户机配置

[`build-x86_64-unknown-none.toml`](build-x86_64-unknown-none.toml) 启用 NVMe 和 VirtIO 网络驱动。两套 QEMU 配置均以 UEFI 启动，使用 NVMe 上的 Alpine 根文件系统、2 GiB 内存和串口终端。`-cpu max` 用于满足上游二进制的 x86-64-v2 指令要求。

## 2. 运行方式

默认配置自动运行离线检查；手动交互必须显式选择另一套 QEMU 配置。本应用列在 [`apps/.ignore`](../../.ignore) 中，不会出现在 `app list` 或 `app qemu --all` 的选择结果里，但仍可通过 `-t oh-my-pi` 单独运行。

### 2.1 离线冒烟检查

[`qemu-x86_64.toml`](qemu-x86_64.toml) 禁用客户机网络，在出现 `root@starry:` 提示符后运行 `/usr/bin/omp-offline-smoke`，超时为 180 秒。这里的离线指客户机不联网；宿主机仍可能需要下载发布包或基础镜像。

```bash
cargo xtask starry app qemu -t oh-my-pi --arch x86_64
```

[`offline-smoke.sh`](offline-smoke.sh) 使用临时 `HOME`，检查 `omp --version` 是否输出 `omp/19.4.9`，再验证 `omp --help`、`omp grep` 对样本文件的匹配结果，以及 RPC 的 `get_session_stats` 是否成功返回 `sessionId`。RPC 启动需要指定模型，但读取本地会话统计不调用服务商，也不需要凭据。通过时输出 `STARRY_OMP_SMOKE_PASSED`；脚本检查失败时输出 `STARRY_OMP_SMOKE_FAILED`。

### 2.2 手动交互

[`qemu-x86_64-interactive.toml`](qemu-x86_64-interactive.toml) 使用 VirtIO 网卡和 QEMU 用户态网络，不自动执行冒烟检查，并将运行超时设为 `0`，便于在串口中操作。

```bash
cargo xtask starry app qemu -t oh-my-pi --arch x86_64 \
  --qemu-config qemu-x86_64-interactive.toml
```

进入 `root@starry:` 后，可先用 `omp --help` 确认命令可用，再启动交互界面：

```sh
export TERM=xterm-256color
omp
```

如需发起模型请求，请在客户机内按所选服务商的要求配置认证，并确认网络可达。交互配置只提供网络，不注入凭据，也不自动验证模型请求。
