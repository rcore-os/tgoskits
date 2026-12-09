# StarryOS Claude Code Example

这个目录提供在 StarryOS `x86_64` QEMU 中运行 Claude Code（`@anthropic-ai/claude-code-linux-x64-musl`）的应用示例。它不是 `test-suit/starryos` 用例，也不会默认进入 CI；下载二进制与注入 rootfs overlay 仅在显式运行本应用时发生。

## 工作方式

`prebuild.sh` 会按固定版本下载 `@anthropic-ai/claude-code-linux-x64-musl@2.1.337`（原生 musl 动态链接 ELF，仅依赖 `libc.musl-x86_64.so.1`），校验 SHA-256 后缓存到 `target/claude-code/assets/claude`（不提交至仓库），并注入客机 `/usr/local/bin/claude` 与离线检查脚本 `/usr/bin/claude-offline-smoke.sh`。

如需指定 npm 镜像，可通过环境变量 `NPM_REGISTRY` 覆盖，例如：

```bash
NPM_REGISTRY=https://registry.npmmirror.com cargo xtask starry app qemu -t claude-code --arch x86_64
```

## 离线启动检查

```bash
cargo xtask starry app qemu -t claude-code --arch x86_64
```

离线脚本验证 `claude --version` 与 `claude --help` 在 StarryOS `x86_64` 客机中正常输出且无崩溃，期望输出包含：

```text
2.1.337 (Claude Code)
Usage: claude [options] [command] [prompt]
STARRY_CLAUDE_OFFLINE_PASSED
```

## 当前边界

当前仅覆盖 `x86_64` QEMU 下的离线启动与命令行帮助检查（`--version` / `--help`），不涉及在线模型请求、非交互工具调用或交互式 TUI 会话，这些场景将在后续阶段逐步补充。
