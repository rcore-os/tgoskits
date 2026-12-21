# Qoder CLI 在 StarryOS 上的 Level 1 验收

本用例在无网卡的 x86_64 StarryOS 客机中执行 Qoder CLI 的帮助和版本命令。
它沿用 `codex-cli` 和 `claude-code` 的应用 prebuild、临时根文件系统 overlay
及 QEMU 串口检查入口，验证官方 Qoder 可执行文件在 StarryOS 上的加载和退出。
验收范围为离线启动。

## 固定资产

- Qoder CLI `1.2.1`，平台为 Linux `amd64-musl`，归档中的命令为 `qodercli`。
- 官方发布清单列出 Linux x64 和 arm64 的 glibc 与 musl 构建。
  [官方安装说明](https://docs.qoder.com/cli/installation) ·
  [1.2.1 发布清单](https://qoder-ide.oss-accelerate.aliyuncs.com/qodercli/channels/1.2.1/manifest.json)
- `qodercli` 是自带运行时的动态链接 x86-64 ELF。解释器是
  `/lib/ld-musl-x86_64.so.1`，直接依赖 `libstdc++.so.6` 和
  `libc.musl-x86_64.so.1`，另有间接依赖 `libgcc_s.so.1`。
  这些库由 TGOSKits 的 Alpine 基础 rootfs 提供。客机直接执行
  `/usr/local/bin/qodercli`，使用临时 `HOME`、标准 `PATH` 和 `LC_ALL=C`。

## 准备和运行

从仓库根目录在 Linux 构建环境运行。首次准备归档和基础镜像需要宿主网络。
QEMU 使用 `-nic none`，并用 Haswell CPU 模型提供所需的 x86 指令集。
独立的根盘 ID `qoder-root` 让 axbuild 保留自定义磁盘接线，避免补上默认用户网络。

```bash
mkdir -p target/qoder-cli/assets
curl --fail --show-error --location \
  https://qoder-ide.oss-accelerate.aliyuncs.com/qodercli/releases/1.2.1/qodercli-linux-x64-musl.tar.gz \
  -o target/qoder-cli/assets/qodercli-linux-x64-musl.tar.gz
cargo xtask starry app qemu -t qoder-cli --arch x86_64
```

`prebuild.sh` 在解包前校验官方归档的 SHA-256，将二进制和验收脚本放进本次
启动的 overlay。构建环境需要 `curl`（下载归档）、`tar`、`sha256sum` 以及
仓库准备好的 Rust、QEMU 和 UEFI 工具。若使用容器，在容器内执行同一个 xtask
命令，并挂载含归档的工作树。

## 判定

客机脚本依次执行 `qodercli --help` 和 `qodercli --version`，每条命令的
超时为 30 秒。串口日志包含客机架构、命令、原始输出及退出码。
两项退出码都必须为 0。帮助的标准输出须包含
`Usage: qodercli [options] [command] [query...]` 和 `Qoder CLI`，
版本标准输出须为 `1.2.1`。两项均符合时客机打印
`STARRY_QODER_L1_PASSED`，xtask 返回 0。失败标记或 QEMU 超时都会使 xtask
返回非零。
