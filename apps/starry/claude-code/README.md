# StarryOS Claude Code App（Level 1–4 六大功能维度离线验证套件）

本目录在 StarryOS `x86_64` QEMU（无 KVM）上提供 Claude Code 原生 `linux-x64-musl` 的离线运行与全功能自动化测试套件，覆盖 **Level 1 离线启动**、**Level 2 非交互单次任务**、**Level 3 交互式 PTY TUI 多轮对话** 与 **Level 4 六大功能维度跨平台自动化测试套件**。

## 实现方式

- **锁定版本**：`claude-code` `2.1.331` 原生 `linux-x64-musl` 二进制（SHA-256 校验，仅依赖系统 `libc.musl-x86_64.so.1`，无 `patchelf` / stub 补丁）。
- **QEMU 配置**：使用 UEFI 引导，显式传入 `-cpu Haswell`（满足 AVX/AVX2 指令要求）与 `-m 2G`。
- **纯 `std` 零外部依赖驱动（`runner/`）**：独立 crate `claude-code-runner` 编译为静态 `x86_64-unknown-linux-musl` 二进制注入 `/usr/local/bin/claude-code-runner`，支持 `l2`、`l3`、`l4` 三个子命令；默认离线烟测运行 Level 1 工具链校验 + `l4` 六大功能维度套件并输出结构化对比矩阵：
  1. **`D1_FS`（文件读写与编辑）**：`Write` → `Read` → `Edit` → `Read` + 磁盘逐字节一致校验；
  2. **`D2_SHELL`（Shell 执行与编译运行）**：复用 Level 2（`Write hello.c` → `Bash` `gcc -Wall -Wextra -Werror` 编译执行 + 独立产物校验）；
  3. **`D3_SEARCH`（代码搜索）**：多目录样本树上依次驱动 `Glob`、`Grep` 与 `Bash` `rg -n` 交叉验证命中与排除集；
  4. **`D4_GIT`（`git` 操作）**：`Write` → `git init/add/commit` → `Read` → `Edit` → `git diff/commit/log/status` + 外部仓库双提交与洁净状态校验；
  5. **`D5_NET`（Loopback HTTP 联网）**：客机内启动纯 `std` HTTP/1.1 本地服务（`127.0.0.1:0`，`GET /health` + `POST /echo` 自定义请求头校验），由 `Bash` 驱动 `curl -fsS` 完成请求并核对服务端实测命中计数。（注：`claude 2.1.331` 内置 `WebFetch` 在离线环境下会因无法连接 `claude.ai` 执行域名安全校验而返回错误，离线确定性门禁由 `Bash + curl` 真实验证客机 loopback HTTP 栈，`WebFetch` 归入可选在线外部大模型验证。）
  6. **`D6_TUI`（真 PTY TUI 显示与交互）**：复用 Level 3 真 `/dev/ptmx` PTY 驱动（纯内核 `TIOCSWINSZ` 投递 `SIGWINCH`、`120x40 → 100x30` 精确 100 列重绘、2 轮多轮上下文、`Ctrl-C` 清草稿保活与 `/exit` 干净退出）。
- **缓存、隔离与扩容**：`prebuild.sh` 将二进制与按架构及 Alpine 分支隔离的 `apk` 缓存持久化于 `target/claude-code/`；测试环境禁用自动更新与遥测并通过独占 `WorkdirGuard` 隔离 `HOME` 与工作目录（拒绝覆盖已有目录）；仅在 per-run `$STARRY_ROOTFS` 剩余空间不足时执行幂等 grow-only 扩容。

## 本地运行验证

`prebuild.sh` 需在 **Linux 宿主**（`x86_64` 原生或非 `x86_64` Linux 通过 `qemu-x86_64-static` / `qemu-x86_64`）执行；在 macOS 等非 Linux 宿主运行将在预构建阶段立即报错退出。

```bash
cargo xtask starry app qemu -t claude-code --arch x86_64
```

预期依次输出 `STARRY_CLAUDE_CODE_L1_PASSED`、6 维矩阵 `L4_MATRIX_ROW: D1_FS..D6_TUI`、`L4_SUMMARY: passed=6/6 failed=0 ...` 与 `STARRY_CLAUDE_CODE_L4_PASSED`。

默认离线脚本执行 L1 与 `claude-code-runner l4`；其中 `D2_SHELL` 与 `D6_TUI` 直接调用 `run_l2_checked` / `run_l3_checked`，完整保留原有 L2、L3 的全部断言（含 `ESC[?u`、`ESC[c` 终端能力查询回写校验），同时保留独立的 `l2`、`l3` 子命令供单独复现。
