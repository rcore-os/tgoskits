# Qoder CLI 在 StarryOS 上的 Level 1–2 验收

本用例在无网卡的 x86_64 StarryOS 客机中执行 Qoder CLI 的帮助、版本命令，以及一次
非交互单次任务。它沿用 `codex-cli` 和 `claude-code` 的应用 prebuild、临时根文件
系统 overlay 及 QEMU 串口检查入口。

- Level 1（离线运行）：`qodercli --help`、`qodercli --version` 正常输出并退出。
- Level 2（非交互）：`qodercli -p` 接收单次任务，通过本机回环模拟的大模型 API
  完成 `Write hello.c`、`Bash gcc 编译并运行` 两次工具调用，最后输出最终回答。

## 固定资产

- Qoder CLI `1.2.1`，平台为 Linux `amd64-musl`，归档中的命令为 `qodercli`。
- 官方发布清单列出 Linux x64 和 arm64 的 glibc 与 musl 构建。
  [官方安装说明](https://docs.qoder.com/cli/installation) ·
  [1.2.1 发布清单](https://qoder-ide.oss-accelerate.aliyuncs.com/qodercli/channels/1.2.1/manifest.json)
- `qodercli` 是自带运行时的动态链接 x86-64 ELF。解释器是
  `/lib/ld-musl-x86_64.so.1`，直接依赖 `libstdc++.so.6` 和
  `libc.musl-x86_64.so.1`，另有间接依赖 `libgcc_s.so.1`。
  这些库由 TGOSKits 的 Alpine 基础 rootfs 提供。客机直接执行
  `/usr/local/bin/qodercli`，使用临时 `HOME`、标准 `PATH` 和 `LC_ALL=C`。
- `qoder-cli-runner` 是 `runner/` 下纯 `std` 的静态 `x86_64-unknown-linux-musl`
  程序，由 `prebuild.sh` 编译后放进 `/usr/local/bin/qoder-cli-runner`。

## 准备和运行

从仓库根目录在 Linux 构建环境运行。首次准备归档和基础镜像需要宿主网络。
QEMU 使用 `-nic none`，并用 Haswell CPU 模型提供所需的 x86 指令集。
独立的根盘 ID `qoder-root` 让 axbuild 保留自定义磁盘接线，避免补上默认用户网络。

```bash
mkdir -p target/qoder-cli/assets
curl --fail --show-error --location \
  https://qoder-ide.oss-accelerate.aliyuncs.com/qodercli/releases/1.2.1/qodercli-linux-x64-musl.tar.gz \
  -o target/qoder-cli/assets/qodercli-linux-x64-musl.tar.gz
cargo xtask starry app qemu -t qoder-cli --arch x86_64
```

`prebuild.sh` 在解包前校验官方归档的 SHA-256，将二进制、验收脚本和 runner 放进
本次启动的 overlay。构建 runner 需要已安装 `x86_64-unknown-linux-musl` Rust
标准库目标；链接优先使用 rustc 自带的 `rust-lld`，否则使用
`x86_64-linux-musl-gcc`。构建环境还需要 `curl`（下载归档）、`tar`、`sha256sum`
以及仓库准备好的 Rust、QEMU 和 UEFI 工具。若使用容器，在容器内执行同一个 xtask
命令，并挂载含归档的工作树。

## Level 2 实现方式

Qoder CLI 的 `-p/--print` 非交互模式默认要求登录；没有交互确认时，需要授权的
工具调用也会被拒绝。离线测试不依赖真实账号和模型配额，也不给客机接网卡，而是由
客机内的 `qoder-cli-runner l2` 做三件事：

1. 在客机回环地址 `127.0.0.1:0` 启动模拟 Qoder 后端，提供 token 交换
   （`POST /api/v1/jobToken/exchange`）、用户信息（`GET /api/v1/userinfo`）、
   模型目录（`GET /algo/api/v2/model/list`，只返回 `qoder-l2-mock-model`）和
   SSE 对话流（`POST /algo/api/v2/service/pro/sse/agent_chat_generation`）。
2. 用隔离的环境变量启动 `qodercli --model qoder-l2-mock-model --yolo
   --no-session-persistence -p "<任务>"`。认证使用固定测试令牌
   `QODER_PERSONAL_ACCESS_TOKEN=test-token`；`QODER_ENDPOINT_MAP` 将
   `center`、`inference`、`fastinference`、`securityinference`、`openapi`、
   `websearch`、`base` 七类端点全部指向回环地址，`QODER_CONFIG_SERVICE_URL`
   也指向同一地址，自身不访问外部网络。令牌交换响应带 2099 年到期的
   `expires_at` 与 `refresh_token_expires_at`，让整轮只交换一次令牌，避免后台
   遥测刷新在慢速 TCG 环境下和技能配置刷新竞争认证 epoch。`--yolo` 等价于
   `--permission-mode bypass_permissions`，只在这个隔离临时目录里使用。
3. 模拟对话流按固定顺序返回三轮 OpenAI 风格 SSE chunk：
   - 第 1 轮：`tool_calls` 调用 `Write`，写入临时工作目录下的 `hello.c`；
   - 第 2 轮：先断言 `hello.c` 内容与预期逐字节一致，再以 `tool_calls` 调用
     `Bash`，执行 `gcc -Wall -Wextra -Werror hello.c -o hello && ./hello`；
   - 第 3 轮：先断言 `hello` 可执行文件存在、独立运行输出
     `QODER_L2_HELLO_OK`，再返回最终文本 `QODER_L2_TASK_DONE`。

`qodercli` 退出后 runner 再核对进程退出码、标准输出包含最终文本、`hello.c`
内容、`hello` 可执行文件及其输出、模拟服务的请求计数（token 交换、用户信息
各 1 次，模型目录至少 1 次，对话流恰好 3 次）以及没有协议错误。全部满足时打印
`L2_MOCK_STATS: ...` 和 `STARRY_QODER_L2_PASSED`。

该测试覆盖 Qoder CLI 非交互模式的启动、认证流程、模型目录读取、SSE 流式解析、
工具调用分发、`Write`/`Bash` 工具执行、多轮工具结果回传和最终输出。模拟响应
固定，不验证真实模型回答质量；真实模型调用会消耗账号额度，不放进自动测试。

## 判定

客机脚本 `/usr/bin/qoder-level2.sh` 先执行 Level 1 脚本，再执行
`/usr/local/bin/qoder-cli-runner l2`。Level 1 每条命令超时 180 秒（无 KVM 的
TCG 环境下 Bun 运行时首次启动较慢），QEMU 整体超时 900 秒。任意一步失败会打印
`STARRY_QODER_L1_FAILED` 或 `STARRY_QODER_L2_FAILED`。全部通过时串口日志依次
包含 `STARRY_QODER_L1_PASSED`、`L2_MOCK_STATS: ...` 和
`STARRY_QODER_L2_PASSED`，xtask 返回 0。失败标记、内核 panic 或 QEMU 超时都会使
xtask 返回非零。

## Level 3 交互会话

使用与 Level 1–2 相同的根文件系统和固定 Qoder 归档。在仓库根目录运行：

```bash
cargo xtask starry app qemu -t qoder-cli --arch x86_64 \
  --qemu-config qemu-x86_64-interactive.toml
```

此配置先执行 Level 1–2，再由 `qoder-cli-runner l3` 在 40×120 的客机 PTY
启动 Qoder。宿主侧可以从缓存准备资产。客机无网卡，mock 仅监听客机的
`127.0.0.1`，使用测试 token、临时 HOME 和新建的空工作目录。runner 只对这个
目录确认信任提示。

验收检查清屏、光标隐藏与恢复、ANSI 真彩色序列，以及两轮输入各自的回复。
同一 JSONL 会话必须按顺序保存两轮用户和助手消息。mock 分别统计两次会话模型
请求，独立处理轻量标题请求。会话内容通过本地 JSONL 核验。runner 会等到两轮
助手回复都写入 JSONL 后再发送 `/exit`，避免慢速 TCG 下退出抢先于落盘；Qoder
正常退出后打印 `STARRY_QODER_L3_PASSED`。本场景的 Qoder 1.2.1 使用主屏
绘制，日志将报告 `alternate_screen=false`。如果应用发出备用屏切换序列，runner
也检查它是否恢复主屏。
