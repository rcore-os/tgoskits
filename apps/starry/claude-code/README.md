# StarryOS Claude Code App（Level 1 + Level 2 离线验证）

本目录在 StarryOS `x86_64` QEMU（无 KVM）上提供 Claude Code 原生 `linux-x64-musl` 的离线运行与功能验证配置。当前覆盖 **Level 1 离线启动** 与 **Level 2 非交互单次任务**（后续 Level 3 交互 TUI 与 Level 4 六大维度测试套件将分阶段提交）。

## 实现方式

- **锁定版本**：`claude-code` `2.1.331` 原生 `linux-x64-musl` 二进制（SHA-256 校验，仅依赖系统 `libc.musl-x86_64.so.1`，无 `patchelf` / stub 补丁）。
- **QEMU 配置**：使用 UEFI 引导，并显式传入 `-cpu Haswell`（满足 AVX/AVX2 指令要求）与 `-m 2G`。
- **离线 Mock 驱动（`runner/`）**：纯 `std` 零外部依赖独立 crate `claude-code-runner`，编译为静态 `x86_64-unknown-linux-musl` 二进制注入 `/usr/local/bin/claude-code-runner`。`l2` 子命令在客机内启动 `127.0.0.1:0` 本地 Mock Anthropic API 服务，真实解析请求体中的 `messages`、`tools` 与 `tool_result`，经多分片 SSE 驱动 `Write`（生成 `hello.c`）→ `Bash`（`gcc` 编译并执行 `hello`）→ `end_turn` 三轮完整闭环，并校验磁盘产物与协议计数器。
- **缓存与扩容**：`prebuild.sh` 沿用基础 rootfs 的 Alpine 源配置，将二进制与按架构及 Alpine 分支隔离的 `apk` 缓存持久化于 `target/claude-code/`（命中且校验通过即复用，且 `apk` 优先离线复用本地缓存）；直接复用基础镜像自带的 `/usr/bin/gcc`，仅在 per-run 临时 `$STARRY_ROOTFS` 剩余空间不足时执行幂等 grow-only 扩容。
- **离线隔离**：测试环境显式配置 `DISABLE_AUTOUPDATER=1`、`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`、`DISABLE_TELEMETRY=1`、`DISABLE_ERROR_REPORTING=1`、`IS_SANDBOX=1`、`NO_PROXY=127.0.0.1,localhost` 并隔离 `HOME`。

## 本地运行验证

`prebuild.sh` 需在 **Linux 宿主**（`x86_64` 原生执行或非 `x86_64` Linux 通过 `qemu-x86_64-static` / `qemu-x86_64`）运行以在暂存 rootfs 内执行 Alpine `apk`；若在 macOS 等非 Linux 宿主运行将在预构建阶段立即报错退出，请在 Linux 宿主机或项目 Docker 容器中执行上述命令。

```bash
cargo xtask starry app qemu -t claude-code --arch x86_64
```

预期依次完成 Level 1 工具链就绪校验（`claude`、`bash`、`rg`、`curl`、`git`、`gcc`，输出 `STARRY_CLAUDE_CODE_L1_PASSED`）与 Level 2 非交互三轮任务（输出 `L2_MOCK_STATS: ...` 与 `STARRY_CLAUDE_CODE_L2_PASSED`）。
