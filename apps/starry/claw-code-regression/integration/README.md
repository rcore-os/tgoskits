# Claw 功能工作流：Linux / StarryOS 对比

复用固定 revision 的 `claw-code` 和 `mock-anthropic`，让真实工具执行文件和命令操作。
模拟接口只返回固定的模型响应，不替代文件系统、shell 或工具本身，不需要真实模型账号。
这里的 Claw 是 `MuZhao2333/claw-code`，不是官方 Claude Code。

## 场景与判定

保留现有文本回复、HTTP 429 恢复、shell、创建文件、编译运行 C 程序的测试。
新增的文件工作流与这些场景在同一个进程、同一次 QEMU 启动中运行：

1. 准备 `greeting.sh`，内容为输出 `hello` 的 shell 程序。
2. 模拟接口要求 Claw 调用 `read_file`；核对真实工具回传的原文后，才允许下一步。
3. 调用 `edit_file`，将 `hello` 改为 `你好`。
4. 调用 `bash` 执行 `sh greeting.sh`，要求工具返回成功、命令退出码为 0、输出恰为 `你好\n`。命令成功后写入本次运行的完成凭据，测试独立核对凭据内容，避免该版本 Claw 将信号终止编码为正常退出时产生假阳性；准备阶段会清除旧凭据。
5. 同时检查最终文件完整内容。自然语言回复或 Harness 自身退出码为 0 均不能单独判定成功。

工具回传按调用 id 和顺序匹配；任何工具错误都会拒绝工作流。
成功打印 `HARNESS_FILE_WORKFLOW_PASSED`，整组结束才打印 `ALL_TESTS_DONE`。
失败经 `ALL_TESTS_FAILED` 和非零退出码传递给外层运行器。

## 代码搜索

在模拟模式下，Claw 调用 `grep_search` 搜索包含匹配文件和干扰文件的示例目录。测试直接核对工具回传的唯一文件、行号和原文。验证通过后输出 `HARNESS_CODE_SEARCH_PASSED`，并与原有场景共用一次集成测试运行。

## Git 操作

在模拟模式下，Claw 在临时仓库中查看 `notes.txt` 的差异、暂存并提交该文件。测试独立核对提交的父节点、文件列表与内容，并确认另一份未暂存的修改仍留在工作区。通过后输出 `HARNESS_GIT_WORKFLOW_PASSED`。

## Linux

在仓库根目录执行：

```bash
bash apps/starry/claw-code-regression/integration/run-linux.sh
```

需要项目 Rust 工具链、`x86_64-unknown-linux-musl` 标准库和 musl C 编译器，以及
`git`、`gcc`、`timeout`、`unshare`。Claw 由共享 `build-claw.sh` 按固定 revision 构建并校验缓存。
独立应用没有项目任务工具的 Linux 运行入口，因此此脚本按相同 musl 目标构建，再在 Linux 上直接运行。
它使用 user/mount namespace 中的独立 `/tmp`，并把运行时 HOME、XDG、Claw/Claude 配置和缓存目录重定向到其中，避免影响宿主文件或读取个人配置；不支持此隔离的环境会明确失败。仓库及构建输出应位于 `/tmp` 之外，否则覆盖挂载后无法访问测试程序。

## StarryOS x86_64

```bash
cargo xtask starry app qemu -t claw-code-regression/integration --arch x86_64
```

任务工具构建相同的测试源码、目标和固定 Claw，注入应用根文件系统后执行整组测试。
不新增独立启动，也不改变原有测试成功条件。

## 本次验证结果

| 环境 | 原有场景和新增工作流 | 整组退出码 |
| --- | --- | --- |
| WSL Ubuntu 22.04 Linux（私有临时目录及配置目录） | 通过 | 0 |
| StarryOS x86_64，QEMU 8.2.2，原始应用配置 | 通过 | 0 |

两边均输出 `HARNESS_FILE_WORKFLOW_PASSED`、`HARNESS_CODE_SEARCH_PASSED`、`HARNESS_GIT_WORKFLOW_PASSED` 和 `ALL_TESTS_DONE`。另外通过临时故障注入确认：文件未修改、命令输出正确但退出非零、输出正确但被信号终止，均不能冒充成功。故障注入结束后恢复正常源码。

本地 QEMU 6.2 在当前固件启动阶段挂起，尚未进入操作系统；QEMU 8.2.2 下使用上述原始命令与配置已通过，没有把诊断用 CPU 或调试参数提交到配置中。本次未验证与官方 CI 容器完全相同的模拟器版本。

## 范围

这组用例涵盖文件工作流、代码搜索和 Git 操作，不等于整个阶段三已验收。
模拟模式证明工具调用、文件操作、子进程和回传链路，不证明模型智能、真实模型服务或交互 TUI。
Linux 脚本会清除 `CLAW_API_*` 覆盖项，确保使用模拟接口；手工设置这些变量的既有外部 API 模式不属于本次确定性对比证据。
其他 Harness、更多网络场景及其他架构不在本次新增验证范围内。
