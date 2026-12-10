# StarryOS Gemini CLI App（Level 1 离线启动）

本目录提供在 StarryOS `x86_64` QEMU 中运行 `@google/gemini-cli`（`0.73.0`）的 **Level 1 离线启动与运行时检查**配置。它不是 `test-suit/starryos` 用例，也不会默认进入 CI；下载包、准备 Node.js 运行时与注入 rootfs overlay 仅在显式运行本应用时发生。

## 1. 实现方式

预构建逻辑位于 `apps/starry/gemini-cli/prebuild.sh`，核心步骤如下：

- **锁定包与完整性校验（`ensure_gemini_asset()`）**：下载 `@google/gemini-cli@0.73.0`（纯 JS 打包入口 `bundle/gemini.js`，无必选原生依赖），校验 SHA-256 后缓存至 `target/gemini-cli/assets/google-gemini-cli-0.73.0.tgz`（不提交至仓库）。临时下载目录由 `trap cleanup EXIT INT TERM` 在成功与失败退出路径统一回收。
- **Alpine 运行时注入（`install_runtime_packages()`、`verify_node()`、`populate_overlay()`）**：在暂存 rootfs 中通过 Alpine `v3.23` 安装 `nodejs`（Node 24 LTS，满足 `>= 20` 要求）、`icu-data-full`、`bash`、`ripgrep`（`rg`）与 `curl`，并按 `LC_ALL=C readelf -d` 递归复制共享库闭包与 ICU 数据表至 `$STARRY_OVERLAY_DIR`，同时缓存 `.apk` 到 `target/gemini-cli/apk-cache/v3.23/x86_64` 以复用离线缓存。
- **入口与离线脚本（`populate_overlay()`）**：解压包内容到 `/usr/local/lib/gemini-cli`，安装启动包装脚本 `/usr/local/bin/gemini` 与离线检查脚本 `/usr/bin/gemini-cli-offline-smoke.sh`。

## 2. 本地运行验证

`prebuild.sh` 需在 **Linux 宿主**（推荐在项目 Docker 容器 `tgoskits-dev` 中）执行，以在暂存 rootfs 内运行 Alpine `apk`。以下通过 `qemu-x86_64.toml` 启动 StarryOS `x86_64` UEFI 客机（`-cpu max -m 2G`），并执行 `/usr/bin/gemini-cli-offline-smoke.sh`，依次验证 `node`、`bash`、`rg`、`curl`、`git` 就绪以及 `gemini --version`（输出 `0.73.0`）与 `gemini --help`（包含 `--prompt`），全部通过后输出后置标记 `STARRY_GEMINI_CLI_L1_PASSED`。

```bash
cargo xtask starry app qemu -t gemini-cli --arch x86_64
```

如构建环境需要指定国内镜像，可通过 `NPM_REGISTRY` 与 `ALPINE_MIRROR` 环境变量覆盖默认源再执行同一验证命令。

```bash
NPM_REGISTRY=https://registry.npmmirror.com ALPINE_MIRROR=https://mirrors.aliyun.com/alpine cargo xtask starry app qemu -t gemini-cli --arch x86_64
```

## 3. 当前边界

当前仅覆盖 `x86_64` QEMU 下的 Level 1 离线启动、CLI 版本/帮助检查以及基础客机工具环境验证，不包含在线模型请求、Level 2 非交互任务（本地 Mock API + 工具调用）或 Level 3 交互式 PTY/TUI 会话，这些能力将在后续 PR 中分阶段补充。
