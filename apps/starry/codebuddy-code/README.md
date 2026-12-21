# Starry CodeBuddy Code App

本应用把腾讯 CodeBuddy Code CLI 固定到 2.191.3，运行在 StarryOS x86_64
QEMU 客体中。客体运行时使用 Alpine musl 版 Node.js 24.24.0，CLI 本身来自
npm 包 `@tencent-ai/codebuddy-code@2.191.3`。测试通过本地 mock Chat
Completions API 完成，不依赖真实账号或 API key。

## 目录

| 文件 | 作用 |
|------|------|
| `prebuild.sh` | 将 Node.js 24、ICU 数据、CodeBuddy CLI 和测试脚本注入 rootfs overlay |
| `prepare_codebuddy_assets.sh` | 在宿主机准备固定版本的 CodeBuddy 安装树（`target/codebuddy/install`） |
| `build-x86_64-unknown-none.toml` | StarryOS x86_64 构建配置 |
| `qemu-x86_64.toml` | Level 1 离线启动测试的 QEMU 配置 |
| `qemu-x86_64-regression.toml` | Level 2 非交互工具调用测试的 QEMU 配置 |
| `qemu-x86_64-tui.toml` | Level 3 交互 TUI 测试的 QEMU 配置 |
| `tests/mock_api.py` | 本地 OpenAI Chat Completions mock 服务，支持 `tool` / `tui` 场景 |
| `tests/noninteractive.sh` | 客体内 Level 2 非交互流程和断言 |
| `tests/tui.c` | 可在 Linux 和 StarryOS 编译的 PTY 驱动 |
| `tests/tui.sh` | 客体内 Level 3 TUI 流程和断言 |
| `tests/run_linux.sh` | Linux 宿主机 Level 1/2/3 总入口 |
| `tests/run_linux_offline.sh` | Linux 宿主机离线启动测试 |
| `tests/run_linux_noninteractive.sh` | Linux 宿主机非交互工具调用测试 |
| `tests/run_linux_tui.sh` | Linux 宿主机 TUI 测试 |

## 宿主机准备

需要：

- Node.js 24 和 npm（宿主机执行 `prepare_codebuddy_assets.sh`）
- Rust nightly 和仓库正常构建依赖
- e2fsprogs 的 `debugfs`
- x86_64 QEMU 和 qemu-user-static
- 可用于编译 `tests/tui.c` 的 `x86_64-linux-musl-gcc`

准备 CodeBuddy 固定版本安装树：

```bash
export PATH=/path/to/node-v24/bin:$PATH
CODEBUDDY_PACKAGE_TGZ=/path/to/codebuddy-code-2.191.3.tgz \
  bash apps/starry/codebuddy-code/prepare_codebuddy_assets.sh
```

不设置 `CODEBUDDY_PACKAGE_TGZ` 时，脚本会从 npm 拉取固定版本并校验
SHA-256。安装树没有顶层 `package.json` 也可以正常使用，`prebuild.sh`
只复制 `node_modules`。

`prebuild.sh` 优先使用 `download/nodejs-apks/x86_64/` 下的离线 Node APK
缓存；没有缓存时回退到 Alpine 网络安装。

## Level 1：离线启动

```bash
cargo xtask starry app qemu -t codebuddy-code --arch x86_64
```

成功标志：

```text
STARRY_CODEBUDDY_NODE_OK
STARRY_CODEBUDDY_VERSION_OK
STARRY_CODEBUDDY_HELP_OK
STARRY_CODEBUDDY_OFFLINE_PASSED
```

客体中的 `CODEBUDDY_BASE_URL` 和 HTTP 代理都指向不可达地址，因此这一步
不会依赖外部模型服务或登录状态。

## Level 2：非交互工具调用

先在宿主机启动 `tool` 模式的 mock 服务，再启动客体：

```bash
CODEBUDDY_MOCK_PORT=18080 CODEBUDDY_MOCK_MODE=tool \
  CODEBUDDY_MOCK_LOG=/tmp/codebuddy-mock-requests.jsonl \
  python3 apps/starry/codebuddy-code/tests/mock_api.py &

CODEBUDDY_TEST_API_BASE=http://10.0.2.2:18080/v1/chat/completions \
  cargo xtask starry app qemu -t codebuddy-code --arch x86_64 \
  --qemu-config apps/starry/codebuddy-code/qemu-x86_64-regression.toml
```

mock 服务驱动真实 CLI 依次调用：

1. `Read README.md`（内容包含 `MOCK_README_TOKEN`）
2. `Write result.txt`（内容为 `MOCK_FILE_OK`）
3. `Bash` 运行 `sh -c 'test "$(cat result.txt)" = MOCK_FILE_OK && echo SHELL_CHECK_OK'`
4. 返回最终文本 `MOCK_TASK_COMPLETE`

成功标志：

```text
CODEBUDDY_RC=0
CODEBUDDY_FILE_OK
CODEBUDDY_SHELL_OK
CODEBUDDY_REGRESSION_PASSED
```

## Level 3：交互 TUI

```bash
CODEBUDDY_MOCK_PORT=18080 CODEBUDDY_MOCK_MODE=tui \
  CODEBUDDY_MOCK_LOG=/tmp/codebuddy-tui-requests.jsonl \
  python3 apps/starry/codebuddy-code/tests/mock_api.py &

CODEBUDDY_TEST_API_BASE=http://10.0.2.2:18080/v1/chat/completions \
CODEBUDDY_TEST_TUI=1 \
  cargo xtask starry app qemu -t codebuddy-code --arch x86_64 \
  --qemu-config apps/starry/codebuddy-code/qemu-x86_64-tui.toml
```

PTY 驱动会：

- 处理首次目录信任提示；
- 用 `CODEBUDDY_API_KEY=test-key` 占位值和 `models.json` 自定义模型绕过登录页；
- 发送两轮 `TUI_FIRST_PROMPT`、`TUI_SECOND_PROMPT`；
- mock 服务检查第二轮请求中包含第一轮用户消息和 `MOCK_TUI_REPLY_ONE`；
- 在第二轮结束后发送 `/exit`；
- 断言进程退出码为 0、终端属性恢复、子进程回收。

成功标志：

```text
TUI_TERMIOS during icanon=0 echo=0 isig=0 iexten=0 vmin=1 vtime=0
TUI_EXIT_METHOD=slash-exit
CODEBUDDY_TUI_DRIVER_OK termios_restored=1 children_reaped=1
CODEBUDDY_TUI_RC=0
CODEBUDDY_TUI_MARKERS_OK
CODEBUDDY_TUI_PASSED
```

StarryOS TCG 下 Ctrl+D 双击退出的时序不稳定，因此测试使用 CodeBuddy
文档支持的 `/exit` 斜杠命令作为正常退出路径；驱动仍保留 Ctrl+D 重试作为
fallback。该路径不依赖内核修改。

## Linux 宿主机对照

Linux 宿主机使用同一版本 CLI、同一个 `tests/mock_api.py`、同一个
`tests/tui.c`，但 CLI 由宿主机 Node 运行。先安装/准备固定版本 CLI，并确保
宿主机 `node`、`python3`、`gcc`、`timeout` 可用，然后运行：

```bash
bash apps/starry/codebuddy-code/tests/run_linux.sh
```

总入口会依次执行离线启动、非交互工具调用、两轮 TUI 与历史检查；所有步骤
成功时输出 `CODEBUDDY_LINUX_SUITE_PASSED`，任何一步失败都会返回非零退出码。
脚本会在临时目录中创建隔离的 `HOME`、`models.json` 和工作区，不需要真实
API key，也不会改动仓库或用户配置。

## 已知限制

- TUI 测试当前只支持 x86_64，因为 `prebuild.sh` 使用
  `x86_64-linux-musl-gcc` 编译 PTY 驱动。
- 没有安装 npm 可选依赖 `@lydell/node-pty`；当前非交互和 TUI 路径可工作，
  但未覆盖依赖该原生模块的场景。
- mock 只实现 OpenAI Chat Completions 的文本和固定工具调用响应，不模拟真实模型。
- 暂未覆盖真实模型 API、真实账号登录或完整的 git/search 工具矩阵。
