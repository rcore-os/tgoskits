# StarryOS Claude Code Harness

`apps/starry/claude-code` 是 Claude Code 在 StarryOS 上的分阶段 harness，对标同级的 `codex-cli` 手动示例：它不是 `test-suit/starryos` 用例，只提供一个可由 `cargo xtask starry app` 发现并运行的 riscv64 QEMU 场景。Lv1 提供离线命令行骨架，Lv2 增加非交互 `run` 任务链路，Lv3 增加 ratatui 交互会话；三条路径共用同一套 mock Claude API 与内置工具，测试套件在 Linux 主机与 StarryOS guest 上运行同一批测试二进制以便对比行为。

## 1. 功能边界

三个阶段的可观察行为分别是：`--help`/`--version` 打印信息并以退出码 0 结束（Lv1）；`run` 子命令接收任务提示词，经工具循环后把最终回答打印到标准输出（Lv2）；`tui` 子命令进入全屏会话，支持流式输出、对话历史落盘与 Ctrl+C 中断（Lv3）。入口 `rust/src/main.rs` 用 clap 派生宏定义 `Cli` 与 `Command`（`run`/`tui`，无子命令时默认进入 TUI），所有错误路径以非零退出码结束且不 panic。

各模块职责如下表所示；`api` 层只负责传输，`agent` 层只负责工具循环，`tui` 层只负责终端交互，三者通过 `ClaudeApi` 与 `ToolSet` 接口解耦。

| 路径 | 职责 |
| --- | --- |
| `rust/src/main.rs` | clap 入口、API 传输选择、历史路径与子命令分发 |
| `rust/src/api/` | `ClaudeApi` trait、Messages API 协议、mock 传输、HTTP/SSE 传输 |
| `rust/src/tools/` | 文件读写、shell 执行（stdout/stderr/退出码）、git 子命令 |
| `rust/src/agent.rs` | `run_task`/`run_task_streaming` 工具循环与轮数预算 |
| `rust/src/tui.rs` | `TuiApp` 状态机、`draw` 渲染、raw 模式事件循环与 Ctrl+C 处理 |
| `rust/src/history.rs` | JSONL 对话历史追加与读取 |
| `rust/tests/` | 五个集成测试文件，Linux 与 StarryOS 运行同一批二进制 |
| `prebuild.sh` | 交叉编译主程序与测试二进制，注入叠加层与 guest 运行脚本 |
| `qemu-riscv64.toml` | QEMU 参数与三级冒烟步骤的成功标记 |

`prebuild.sh` 由应用准备流程以 `STARRY_APP_DIR`、`STARRY_WORKSPACE`、`STARRY_ARCH` 和 `STARRY_OVERLAY_DIR` 环境变量调用，实现位于 `scripts/axbuild/src/app/starry/rootfs.rs` 的 `prepare_default_qemu_app_rootfs()`；它先复制默认 rootfs，再执行本脚本并把叠加层注入副本，因此不会改写共享镜像。

## 2. 非交互任务

### 2.1 run 子命令

`claude-code run` 把提示词交给 agent 循环：模型返回工具调用时由 `agent.rs` 的 `run_inner` 依次执行并回填 `tool_result`，直到模型给出纯文本回答或触及 `--max-turns` 预算。最终回答独占标准输出，工具执行情况写到标准错误，因此脚本可以直接捕获结果：

```bash
claude-code run --mock --workdir /tmp/task 'create a status report'
claude-code run --max-turns 5 --workdir . 'summarize this repository'
```

未设置 `ANTHROPIC_API_KEY` 时自动使用离线 mock 传输并给出提示；显式 `--mock` 强制 mock 且不打印提示。两条路径互相独立，都不需要终端。

### 2.2 工具与 API 传输

内置工具由 `tools/mod.rs` 的 `ToolSet::specs()` 声明为四个 JSON Schema：`read_file`、`write_file`、`run_shell`（捕获 stdout、stderr 与退出码，非零退出码是数据而非错误）、`git`（透传子命令参数）。传输层在 `api/mod.rs` 的 `ClaudeApi` trait 下有两个实现：`mock::MockApi` 提供固定或脚本化的确定性回复，`http::HttpApi` 用标准库 TCP 实现明文 HTTP/1.1 与 SSE 解析，密钥只从 `ANTHROPIC_API_KEY` 环境变量读取，代码中不存在任何硬编码密钥。

TLS 不随 harness 打包：`https://` 基地址会被拒绝并提示改用 `--mock` 或本地明文端点（`ANTHROPIC_BASE_URL`），这是为满足“不引入多余依赖”作出的边界选择，本地回环 mock 服务足以覆盖传输层测试。

## 3. 交互会话

### 3.1 TUI 操作

`claude-code tui`（或无子命令）进入 ratatui 全屏会话：上方是带边框的对话记录，中间是输入框，底部是状态行，布局由 `tui.rs` 的 `draw()` 渲染。流式输出期间 `AgentEvent::Text` 增量追加到当前 assistant 消息并立即重绘；stdin/stdout 不是终端时启动即失败并提示改用 `run`，避免在管道或脚本里挂起。

按键语义由 `TuiApp::handle_key()` 定义：可打印字符与退格编辑输入框，`Enter` 提交，`PageUp`/`PageDown` 滚动记录，`Ctrl+C` 在空闲时退出、在响应或工具执行中触发中断。

### 3.2 中断与历史

中断是单线程协作式的：流式传输与 shell 工具等待都会发出 `AgentEvent::Tick`，`tui.rs` 的 `pump_keys()` 在每个 tick 排空终端事件，`Ctrl+C` 置位共享取消标志并向活跃 shell 作业的进程组发送 SIGINT（`tools/mod.rs` 的 `interrupt_active()`）。取消标志由传输层在下一次 tick 前检查并以 “cancelled by user” 结束循环，子进程退出码按 `128+信号` 记录，不会遗留失控作业。

对话历史以 JSONL 追加到 `$HOME/.claude-code/history.jsonl`（可用 `--history` 覆盖），用户消息与 assistant 回答各占一行；`history.rs` 的 `load()` 对缺失文件返回空表，对损坏行报出具体行号。

## 4. 测试套件

### 4.1 Linux 主机

五个集成测试文件共 63 个用例，覆盖文件读写、shell 执行、git 操作、单次任务调用、异常路径、HTTP/SSE 传输、TUI 状态机与 CLI 黑盒行为。`claude-code` 已按 `update-std-tests` 流程加入 `scripts/test/std_crates.csv`，Linux 侧用项目统一入口执行：

```bash
cargo xtask test
```

HTTP 用例只监听 127.0.0.1 回环并返回固定报文，mock 用例不打开任何套接字，因此整套测试不访问外部网络。

### 4.2 StarryOS QEMU

`prebuild.sh` 在交叉编译主程序后执行 `cargo test --no-run`，把全部测试可执行文件安装到 guest 的 `/usr/lib/claude-code-tests/`，并提供 `/usr/bin/claude-code-tests.sh` 顺序运行它们、输出 `STARRY_CLAUDE_CODE_TESTS_PASSED`。测试通过 `CLAUDE_CODE_BIN` 环境变量定位被测 CLI，其余断言与 Linux 完全相同；由于 axtest 是面向 `#![no_std]` 裸机内核的框架（其 README 要求非内核断言改用普通 `#[test]`），这里遵循仓库规定使用标准 `#[test]`，同一套测试二进制在两端执行即可对比行为。

## 5. 编译方式

### 5.1 宿主机验证

`rust/` 是根工作区成员（根 `Cargo.toml` 的 `members` 含 `apps/starry/claude-code/rust`），宿主机可直接构建并手动体验两个模式：

```bash
cargo build -p claude-code
./target/debug/claude-code --help
./target/debug/claude-code run --mock 'hello'
cargo xtask clippy --package claude-code
```

### 5.2 客户机交叉编译

guest 二进制与测试二进制都由 `prebuild.sh` 产出：按 `STARRY_ARCH` 选择 musl 三元组（riscv64 对应 `riscv64gc-unknown-linux-musl`），确认 rustup 目标存在，优先使用 `riscv64-linux-musl-cc`、缺失时回退到 `rust-lld`，以 `cargo build --release --locked` 与 `cargo test --no-run --locked` 输出到 `target/claude-code/`，再安装到叠加层。CI 预备容器已包含该 rustup 目标，脚本此时不再联网安装。

## 6. QEMU 运行

完整链路由一条命令驱动：构建 StarryOS riscv64 内核、准备默认 Alpine rootfs、执行 `prebuild.sh` 注入叠加层，然后按 `qemu-riscv64.toml` 依次执行三级冒烟。在仓库根目录运行：

```bash
cargo xtask starry app qemu -t claude-code --arch riscv64
```

三级步骤与成功标记依次是：`claude-code-offline-smoke.sh` 校验 Lv1 的 `--help`/`--version`（`STARRY_CLAUDE_CODE_STAGE_HELP_PASSED`）；`claude-code run --mock` 打印固定回答（`MOCK_CLAUDE_RESPONSE`）；`claude-code-tests.sh` 跑完整测试套件（`STARRY_CLAUDE_CODE_TESTS_PASSED`）。顶层 `fail_regex` 捕获内核 panic、page fault、segmentation fault 与套件失败标记。未显式传入 `qemu-config` 时按 `qemu-<arch>.toml` 自动选择，选择逻辑位于 `scripts/axbuild/src/app/starry/qemu.rs` 的 `resolve_qemu_config()`；本 case 未列入 `apps/.ignore`，nightly 的 `cargo xtask starry app qemu --all --arch riscv64` 会一并执行它。

## 7. 边界与后续阶段

本案例只声明 riscv64 QEMU 下的离线验证：不打包 TLS、不在 CI 请求真实模型、不覆盖 TUI 的人工交互过程（TUI 逻辑由 `TestBackend` 与合成按键在两端自动测试），也不提供其他架构的 `qemu-*.toml`。真实 API 调用需要自备 `ANTHROPIC_API_KEY` 与明文 `ANTHROPIC_BASE_URL` 端点；后续阶段可在同目录增量扩展，保持 `prebuild.sh` 注入结构与三级冒烟标记不变。
