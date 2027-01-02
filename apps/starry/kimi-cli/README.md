# Starry Kimi Code CLI 示例

在 StarryOS x86_64 QEMU 中离线运行 [Kimi Code CLI](https://github.com/MoonshotAI/kimi-code) `2.11.1`（npm 包 `@moonshot-ai/kimi-code`）。

当前只覆盖 **Level 1 离线启动**：客户机内 `kimi --version` 和 `kimi --help` 正常输出，随后打印 `KIMI_OFFLINE_PASSED`。不包含非交互模型调用、TUI 交互和真实 API 密钥。

## 运行

```bash
cargo xtask starry app qemu -t kimi-cli --arch x86_64
```

成功时串口输出 `kimi --version: 2.11.1`、`kimi --help: prompt option present` 和 `KIMI_OFFLINE_PASSED`。

## 组成

- `prebuild.sh`：复用 [`node-provision-common`](../node-provision-common/node-provision.sh) 准备 Alpine v3.23 的 Node.js 24、ICU 数据和 Bash，然后在宿主机用 npm 按 `linux-x64-musl` 目标安装 `@moonshot-ai/kimi-code@2.11.1` 到 overlay 的 `/opt/kimi-cli`。npm 锁文件按 manifest、Node 和 npm 版本缓存在 `target/kimi-cli/locks/`。
- `kimi.sh`：安装为 `/usr/bin/kimi`，用客户机 `/usr/bin/node` 运行 Kimi Code CLI。
- `kimi-smoke.sh`：离线冒烟脚本，使用临时 `HOME`，不读写客户机用户目录。
- `qemu-x86_64.toml`：NVMe 根盘、受限的用户态网络和 UEFI 启动配置；串口检查以 `KIMI_OFFLINE_PASSED` 为成功标记。

## 宿主机要求

- x86_64 Linux 宿主机、QEMU 和 x86_64 用户态模拟器（`qemu-x86_64-static`）
- Node.js 24.15 或更新版本和 npm 10.6 或更新版本（上游包的 `engines` 要求 Node >= 24.15）
- `debugfs`、`readelf`、`flock`、`sha256sum`

`prebuild.sh` 不下载预构建镜像；npm 依赖和 Node runtime 都在宿主机准备阶段进入本次 overlay，客户机不需要联网。

## 已知限制

- 只支持 x86_64。
- `@moonshot-ai/kimi-code` 自带的 `native/linux/prebuilds/linux-x64/linux-platform-x11.node` 依赖 `libxcb`，本示例不加载剪贴板相关功能；`--version`/`--help` 不受影响。
- 非交互模式（Level 2）需要把模型服务指向本地 mock API；TUI 交互（Level 3）尚未接入。
