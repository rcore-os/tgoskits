# StarryOS Claude Code App（Level 1 离线启动）

本目录在 StarryOS `x86_64` QEMU（无 KVM）上提供 Claude Code 原生 `linux-x64-musl` 的阶段性离线运行与功能验证配置。当前为 **Level 1 离线启动阶段**，验证运行环境、工具链注入与基本命令就绪（后续 Level 2 非交互、Level 3 交互 TUI 与 Level 4 六大维度测试套件将分阶段提交）。

## 实现方式

- **锁定版本**：`claude-code` `2.1.331` 原生 `linux-x64-musl` 二进制（SHA-256 校验，仅依赖系统 `libc.musl-x86_64.so.1`，无 `patchelf` / stub 补丁）。
- **QEMU 配置**：使用 UEFI 引导，并显式传入 `-cpu Haswell`（满足 AVX/AVX2 指令要求）与 `-m 2G`。
- **缓存与扩容**：`prebuild.sh` 沿用基础 rootfs 的 Alpine 源配置，将二进制与按架构及 Alpine 分支隔离的 `apk` 缓存持久化于 `target/claude-code/`（命中且校验通过即复用，且 `apk` 优先离线复用本地缓存）；仅在 per-run 临时 `$STARRY_ROOTFS` 剩余空间不足时执行幂等 grow-only 扩容，并通过 `$STARRY_OVERLAY_DIR` 注入 `/usr/local/bin/claude`、`/bin/bash`、`/usr/bin/rg`、`/usr/bin/curl`、新增或变更的共享库依赖与 `/usr/bin/claude-code-offline-smoke.sh`。
- **离线隔离**：测试脚本显式配置 `DISABLE_AUTOUPDATER=1`、`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`、`DISABLE_TELEMETRY=1`、`DISABLE_ERROR_REPORTING=1` 并隔离 `HOME`。

## 本地运行验证

`prebuild.sh` 需在 **Linux 宿主**（`x86_64` 原生执行或非 `x86_64` Linux 通过 `qemu-x86_64-static` / `qemu-x86_64`）运行以在暂存 rootfs 内执行 Alpine `apk`；若在 macOS 等非 Linux 宿主运行将在预构建阶段立即报错退出，请在 Linux 宿主机或项目 Docker 容器中执行上述命令。

```bash
cargo xtask starry app qemu -t claude-code --arch x86_64
```

预期依次验证 `claude --version`（`2.1.331 (Claude Code)`）、`claude --help`、`bash`、`rg`、`curl` 与 `git` 就绪，并输出 `STARRY_CLAUDE_CODE_L1_PASSED`。
