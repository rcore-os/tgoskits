# StarryOS Cursor CLI Example

这个目录提供在 StarryOS x86_64 QEMU 中运行 Cursor CLI 的 opt-in 示例，同时保留在 Linux 上执行同一套驱动脚本的入口。固定版本为 `2026.12.23-045d656`，验证范围包括离线 `cursor-agent --version`/`--help`、非交互 Agent 的 shell 工具调用、交互 TUI 的两轮对话，以及覆盖文件、shell、搜索、git 和网络的功能测试套件。`apps/.ignore` 将本目录排除在默认 `cargo xtask starry app qemu --all` 之外，只能显式使用 `-t cursor-cli` 选择。

## 1. 固定版本与运行材料

`prepare_cursor_assets.sh` 从 Cursor Linux x64 release 下载 `agent-cli-package.tar.gz`，校验 SHA-256 后解压到 `target/cursor-cli/assets/package-2026.12.23-045d656/`。`prebuild.sh` 只读取这个缓存目录，不把 Cursor 二进制或 rootfs 提交进仓库；升级版本时需要同时复核 `tests/mock_api.py` 中依赖字段号的协议实现。

### 1.1 资产与校验

`prepare_cursor_assets.sh` 固定版本 `2026.12.23-045d656`，下载地址为 `https://downloads.cursor.com/lab/2026.12.23-045d656/linux/x64/agent-cli-package.tar.gz`，期望 SHA-256 为 `a3e30342107d18925ec8f0caaddfdaea187ea05b7d8498259c34e3bbb5635094`。重复调用会校验已有缓存而不是重新下载。

### 1.2 glibc 运行时与原生扩展

release 包自带 glibc 链接的 Node.js 24、`index.js` 和 `merkle-tree-napi`/`file_service` 等原生扩展。`prebuild.sh` 将包安装到 guest 的 `/opt/cursor-agent`，并补齐 loader、`libc.so.6`、`libm.so.6`、`libstdc++.so.6`、`libgcc_s.so.1`、`libdl.so.2`、`libpthread.so.0` 和 `libutil.so.1`。

包中没有发布 musl 版本的 `merkle-tree-napi` 与 `file_service`，而 Cursor 会根据 `/usr/bin/ldd` 的文本判断 libc。`prebuild.sh` 保留真实 ldd 行为，但把 musl loader 名称拆开写入文件，使 Cursor 选择 release 包中的 `linux-x64-gnu` 扩展；同时复制出 musl 名的扩展作为兼容回退。guest 没有 bash，因此 `/usr/local/bin/cursor-agent` 是由 prebuild 安装的 POSIX sh wrapper，它把参数转交给包内 node，而不是直接依赖官方 bash 脚本。

### 1.3 测试文件注入

`prebuild.sh` 在 `CURSOR_CLI_TEST_TOKEN` 存在时，将 `tests/setup.sh`、`tests/task.sh`、`tests/suite.sh` 和 `tests/tui.sh` 安装到 `/usr/libexec/cursor-cli/`，并生成 `/etc/cursor-cli-test-env`，内容包含 root、endpoint、token、可选 prompt 和 guest 内绝对路径的 `CURSOR_CLI_TEST_AGENT`。TUI 模式下，它还用 `x86_64-linux-musl-gcc -static` 编译 `tests/tui.c` 为 `/usr/libexec/cursor-cli/cursor-tui-drive`。Linux 运行不经过 prebuild，直接编译同一份 `tests/tui.c`。

## 2. 离线启动检查

`qemu-x86_64.toml` 在临时 `HOME` 下执行 `/usr/bin/cursor-cli-offline-smoke.sh`，检查 `--version` 输出包含 `2026.12.23-045d656`，并检查 `--help` 包含 `Usage: agent` 和 `--print`。检查成功时输出 `STARRY_CURSOR_CLI_OFFLINE_PASSED`。

```bash
cargo xtask starry app qemu -t cursor-cli --arch x86_64
```

`qemu-x86_64.toml` 的 success regex 只匹配完整行 `STARRY_CURSOR_CLI_OFFLINE_PASSED`，fail regex 覆盖 panic、page fault、SIGILL、exec format error 和同名的 FAILED 标记，因此失败不会被外层运行器当成成功。

## 3. 非交互 Agent 与模拟接口

`tests/mock_api.py` 在宿主 Python 进程中实现 Cursor CLI 的私有 Connect/protobuf API。固定的 CLI 版本把 agent 流放在 `agent.v1.AgentService/RunSSE`，客户端通过 `aiserver.v1.BidiService/BidiAppend` 发送 prompt 和工具结果；模拟器先校验 prompt 和模型列表，再按 `_shell_message()` 下发 shell 工具动作，并用 `_shell_result()` 解出真实退出码、stdout 和 stderr。

### 3.1 单任务流程

`tests/run.py --case task` 生成唯一 token，启动 `tests/task.sh`。脚本在 `setup.sh` 提供的临时 HOME 中写入强制 HTTP/1.1 agent 流的 `cli-config.json`，以 `--disable-auto-update --print --trust --force --output-format text` 运行 `cursor-agent`，再由模拟器驱动三个 shell 动作：写并执行 `hello.sh`、用 `sed` 编辑 `note.txt` 并把输出写到 `result.txt`、最后读回文件。`TaskScenario` 在宿主端逐个校验三个工具结果的退出码，脚本另外检查磁盘产物和最终 `TASK_DONE_<token>` 文本。

### 3.2 协议模拟的边界

模拟器返回 `{}` 或空的 protobuf 来覆盖模型列表、配置和遥测请求，令牌是本地签名的假 JWT；它不访问真实 Cursor 服务，也不需要真实凭据。流在每一轮回复后通过 Connect end envelope 结束，`TaskScenario`、`SuiteScenario` 和 `TuiScenario` 只接受自己预期的 prompt。字段号只对应固定 CLI 版本，修改版本后必须重新对照真实连接抓包。

## 4. 交互 TUI 多轮验证

`tests/tui.c` 是 Linux 和 StarryOS 共用的 PTY 驱动，`tests/tui.sh` 负责建立与任务相同的临时 HOME 和接口配置。它启动不带 `--print` 的 `cursor-agent`，在同一进程内完成两轮对话并以 `/exit` 退出，而不是启动两个独立请求来冒充多轮。

### 4.1 终端驱动

驱动用 `openpty` 创建 `40x120` 终端，通过 `login_tty` 启动 `cursor-agent --disable-auto-update --trust --force`，并设置 `PR_SET_CHILD_SUBREAPER` 回收可能留下的后代。它等待 `Cursor Agent` 和 `ESC[?2004h`（bracketed paste 开启）确认输入界面就绪，然后发送第一段 prompt，等待回显后才单独发送回车；第二轮重复同样步骤，最后发送 `/exit` 并检查进程退出码为 0、原始终端属性已恢复。

### 4.2 会话判定

`TuiScenario` 按顺序接收 `CURSOR_TUI_FIRST_PROMPT` 和 `CURSOR_TUI_SECOND_PROMPT`，分别返回不同的最终文本；驱动在去除 OSC 的文本视图中等待两段 reply 出现。`tests/tui.sh` 仅在驱动成功且终端恢复检查通过后打印 `STARRY_CURSOR_CLI_TUI_PASSED`，否则打印 `STARRY_CURSOR_CLI_TUI_FAILED` 并以非零状态退出。TUI transcript 写到 `tui.log`，失败时还会把转义后的前 8KiB 输出到 stderr。

## 5. 功能测试套件

`tests/scenarios.py` 中的 `SuiteScenario` 用一个非交互 `cursor-agent --print` 会话下发 20 个 shell 动作，每个动作把真实退出码和 stdout 回传给模拟器，由 `mock_api.py` 的 `_shell_result()` 解析后判定所属维度。所有步骤使用唯一 token 和隔离的临时工作目录，结果只依赖命令实际产生的退出码和输出，不依赖模型自述。

### 5.1 维度与判定

| 维度 | 动作数 | 实际验证 |
| --- | ---: | --- |
| `D1_FS` | 4 | 创建文件、读回、`sed` 原地编辑、追加和删除，逐项比较文件内容与可删除状态 |
| `D2_SHELL` | 6 | 管道、工作目录、环境变量、重定向、脚本可执行位，以及非零退出码 7 的真实传播 |
| `D3_SEARCH` | 5 | 递归 `grep`、`find`、命中计数，要求在诱饵文件存在时只命中目标 |
| `D4_GIT` | 4 | `git init`、两次提交、`git diff --name-only` 和干净工作树 |
| `D5_NET` | 1 | guest 通过 `wget` 访问宿主模拟服务的 `/fixture/<token>`，并核对服务端 GET 计数 |
| `D6_TUI` | 2 轮 | `tests/tui.c` 驱动的两轮 PTY 会话，作为独立 `--case tui` 运行后映射到矩阵 |

前五个维度共 20 个 shell 动作，`SuiteScenario.passed()` 只有在全部动作都有结果、退出码与 stdout 都符合预期、`net_hits >= 1` 且每题维度通过时才为真。`D6_TUI` 不混入非交互动作序列，由 `tests/compare.py` 把 `--case tui` 的 `passed` 合并到同一张矩阵。

### 5.2 同源运行与结果

`tests/run.py` 的 `--case` 选择 `task`、`suite` 或 `tui`，`--platform` 选择 `linux` 或 `starry`。Linux 直接调用当前工作区里的 `tests/*.sh`；Starry 通过 `cargo xtask starry app qemu` 使用 `qemu-x86_64-task.toml`、`qemu-x86_64-suite.toml` 或 `qemu-x86_64-tui.toml`，并自动在 `ghcr.io/rcore-os/tgoskits-container:starry-x86_64-dev` 容器内执行。每次运行都在 `target/cursor-cli/test-results/<platform>/<uuid>/` 写入 `run.log` 和 `result.json`，suite 结果还包含按维度拆分的 `dimensions`。

## 6. 验证入口

Linux 上可以直接运行三种用例，Starry 上使用同一个 `run.py`，普通宿主机缺少 Cargo/QEMU 时会自动进入容器（可用 `--container-image` 覆盖）。`--output-dir` 指定结果根目录，目录内仍是每次运行唯一命名的子目录。

### 6.1 单项运行

```bash
python3 apps/starry/cursor-cli/tests/run.py --platform linux --case task
python3 apps/starry/cursor-cli/tests/run.py --platform linux --case suite
python3 apps/starry/cursor-cli/tests/run.py --platform linux --case tui

python3 apps/starry/cursor-cli/tests/run.py --platform starry --case task
python3 apps/starry/cursor-cli/tests/run.py --platform starry --case suite
python3 apps/starry/cursor-cli/tests/run.py --platform starry --case tui
```

成功输出结尾分别为 `CURSOR_CLI_TASK_PASSED`、`CURSOR_CLI_SUITE_PASSED`、`CURSOR_CLI_TUI_PASSED` 和 `platform=...`；失败时 `result.json` 会列出 `errors`、每个维度的错误或 TUI 轮次状态。

### 6.2 平台矩阵

`tests/compare.py` 对选中的平台依次运行 suite 和 tui，读取各自的 `result.json` 后写出 `matrix.json`，并在标准输出打印同列为 Linux/Starry 的 D1--D6 表。它不改变单项用例的判定，只是把同一套脚本的结果汇集到同一处以便对比。

```bash
python3 apps/starry/cursor-cli/tests/compare.py --platforms linux starry
```

矩阵成功时打印 `CURSOR_CLI_MATRIX_PASSED`，任一平台、任一维度或 TUI 失败都会打印 `CURSOR_CLI_MATRIX_FAILED` 并返回非零状态。也可以只传入 `--platforms linux` 或 `--kinds suite` 做局部对比。

## 7. 平台边界与维护约束

当前只支持 x86_64 QEMU：两个测试配置文件共享 q35、Haswell、2G、nvme 和 user-mode 网络，Linux 与 Starry 的相同脚本分别在本机进程和 `10.0.2.2` 网络对端上运行。模拟 API 不覆盖真实 Cursor 云模型、真实登录或其它架构，TUI 验证也不声称覆盖完整终端重绘。

`apps/starry/README.md` 的 Harness contributions 目前只维护 DeepSeek Harness、Claude Code 和 Codex CLI，并不接受新的 harness；Cursor CLI 因而不是默认 CI 的应用，`apps/.ignore` 保持它只供显式 `-t cursor-cli` 运行。如果 Cursor 在 StarryOS 上暴露通用内核缺陷，应把缺陷和最小回归测试单独提取出来；本次离线、非交互、套件和 TUI 运行没有发现需要修改内核的问题。
