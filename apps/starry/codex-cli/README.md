# StarryOS Codex CLI Example

这个目录提供 StarryOS x86_64 QEMU 中运行 Codex CLI 的 app。默认配置执行离线 smoke，供 nightly 使用；在线模型请求和模拟 API 功能回归使用各自的显式入口，真实 API 请求不放入 nightly。

## 准备 Codex Rootfs

先在 host 侧准备本地 rootfs。脚本会按固定版本下载 `@openai/codex@0.115.0-linux-x64`，提取 `codex` 和 `rg` 到 `target/codex/assets/`，然后把它们注入到本地 rootfs 镜像中。

离线 help 示例不需要认证：

```bash
apps/starry/codex-cli/prepare_codex_rootfs.sh
```

在线示例需要把 host 侧的 Codex 登录文件注入 guest。常见准备方式如下，代理地址请替换成当前 host 可被 QEMU guest 访问的地址；QEMU user network 下通常可以用 `10.0.2.2` 指向 host。

```bash
apps/starry/codex-cli/prepare_codex_rootfs.sh \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-alpine.img \
  --auth-json target/auth.json \
  --proxy http://10.0.2.2:7890
```

`target/auth.json`、`target/codex/assets/`、`target/axbuild/rootfs/rootfs-x86_64-codex*.img` 都是本地资产，不提交到仓库。

## 离线启动检查

离线配置只验证 Codex CLI、`rg`、`git` 和本地 workspace 命令能在 StarryOS guest 中运行，不会请求模型。

```bash
cargo xtask starry qemu \
  --arch x86_64 \
  --qemu-config apps/starry/codex-cli/qemu-x86_64.toml \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-alpine.img
```

期望输出包含：

```text
STARRY_CODEX_STAGE_G_CODEX_HELP_PASSED
```

## 非交互功能回归

`tests/run.py` 启动本地模拟 Responses API，再运行真实的 Codex 0.115.0。
模型依次要求 Codex 读取和搜索文件、通过 `apply_patch` 编辑文件并创建脚本、
执行脚本和检查 diff、git 提交、请求本地 HTTP 资源。模拟服务核对每次工具结果，
`tests/noninteractive.sh` 再检查真实文件、脚本输出和 git 历史。
模型只回复“已完成”不能使测试通过。

### Linux 基线

先使用前面的资产准备脚本取得固定版本的 `codex` 和 `rg`，再运行共同测试。
Python 3 只用于宿主机上的模拟服务，不需要在客机里安装。
两端都需要 `git`、`rg`、`timeout` 和 `curl` 或 `wget`。

```bash
python3 apps/starry/codex-cli/tests/run.py \
  --platform linux \
  --codex target/codex/assets/codex \
  --output-dir target/codex/test-results/linux
```

### StarryOS 对比

同一个 shell 测试经 `prebuild.sh` 注入客机。驱动程序启动模拟服务，
再通过现有 `cargo xtask starry app qemu` 入口选择
`qemu-x86_64-noninteractive.toml`，只启动一次 QEMU。
客机使用 `10.0.2.2` 访问宿主机服务，因此测试驱动和 QEMU 应在同一宿主环境中运行。

```bash
python3 apps/starry/codex-cli/tests/run.py \
  --platform starry \
  --output-dir target/codex/test-results/starry
```

两边都要求六次模型请求、五次工具调用、HTTP 资源实际被请求以及客机或宿主脚本的
全部后置条件成功，最终输出 `CODEX_NONINTERACTIVE_SUITE_PASSED platform=...`。
每次运行在输出目录下创建独立子目录。失败时可以对照这些文件：

- `requests.jsonl` 保存模型请求，包含 Codex 已回传的工具结果。
- `responses.jsonl` 按响应和工具调用 ID 记录模拟服务的写入起止、请求校验错误和 I/O 错误。`send_finished` 表示宿主写入 socket 完成，客机是否处理了响应要看 Codex 事件。
- `run.log` 实时保存 Codex 的 JSON 事件。用 `item.started`、`item.completed` 和 `exit_code` 查看命令的执行情况。客机脚本失败时会立即通知 QEMU 停止等待。
- `result.json` 汇总退出状态、模拟服务错误或 QEMU 超时。只有完整流程和后置条件都通过时，`passed` 才是 `true`。

模拟 SSE 流空闲 30 秒时由 Codex 报错，`exec` 进程另有 120 秒总时限。
如果客机没有发出成功或失败信号，QEMU 仍以 420 秒为上限。发生超时时，
可对照最后一条模型请求、响应写入记录和最后一个 Codex 事件，判断停在哪一步。

测试使用独立 `CODEX_HOME` 和临时 git 仓库，不需要真实 API 或登录文件。
它沿用现有在线示例的 `--dangerously-bypass-approvals-and-sandbox`，
验证结果不代表默认 Linux sandbox 已适配。

## 交互终端回归

`--tui` 用同一个模拟服务验证交互模式。`tests/tui.c` 在伪终端中启动 Codex，
等界面就绪后送入两轮文本，检查两次回复确实出现在终端输出里。
第二轮要求保留第一轮对话上下文，并实际执行一条写文件的 shell 命令。
用 `/exit` 退出后，驱动对比启动前后的终端属性，测试脚本核对命令写出的文件内容。

```bash
python3 apps/starry/codex-cli/tests/run.py --platform linux --tui \
  --codex target/codex/assets/codex --output-dir target/codex/test-results/linux-tui
python3 apps/starry/codex-cli/tests/run.py --platform starry --tui \
  --output-dir target/codex/test-results/starry-tui
```

Linux 使用系统 C 编译器，StarryOS 使用开发容器中的 `x86_64-linux-musl-gcc`。
两端使用相同的终端驱动。模拟服务须收到三次请求，最后输出
`CODEX_TUI_SUITE_PASSED platform=...`。这里检查基本交互、命令执行和退出恢复，
终端缩放、Ctrl+C 中断和默认沙箱仍待单独验证。

## 在线仓库 Demo

在线配置会在 StarryOS guest 中直接 clone TGOSKits 仓库，然后让 Codex CLI 在真实仓库里寻找一个小的 syscall/内核语义差异，并尽量给出最小修复或验证计划。这个流程会访问 GitHub 和 OpenAI 服务，耗时和结果都依赖本地网络、认证、代理和模型状态。

```bash
cargo xtask starry qemu \
  --arch x86_64 \
  --qemu-config apps/starry/codex-cli/qemu-x86_64-codex-syscall-hunt.toml \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-alpine.img
```

QEMU 内部会执行的核心动作包括：

```sh
git clone --depth 1 --branch dev https://github.com/rcore-os/tgoskits.git repo
cd repo
codex exec \
  --dangerously-bypass-approvals-and-sandbox \
  --color never \
  -C /tmp/tgoskits-syscall-hunt/repo \
  --output-last-message /tmp/codex-tgoskits-syscall-hunt.txt \
  "$(cat /tmp/tgoskits-syscall-hunt-prompt.txt)"
```

期望输出包含：

```text
STARRY_TGOSKITS_SYSCALL_HUNT_DONE
STARRY_TGOSKITS_SYSCALL_HUNT_PASSED
```

## 手动交互

如果希望自己逐步输入命令，可以只用准备好的 online rootfs 启动 QEMU：

```bash
cargo xtask starry qemu \
  --arch x86_64 \
  --rootfs target/axbuild/rootfs/rootfs-x86_64-alpine.img
```

进入 `root@starry` 后：

```sh
export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=xterm-256color
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
export CODEX_HOME=/root/.codex
export SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
[ -f "$CODEX_HOME/starry-online-env" ] && . "$CODEX_HOME/starry-online-env"

mkdir -p /tmp/tgoskits-demo
cd /tmp/tgoskits-demo
git clone --depth 1 --branch dev https://github.com/rcore-os/tgoskits.git repo
cd repo
codex exec \
  -m gpt-5.4 \
  --dangerously-bypass-approvals-and-sandbox \
  -C /tmp/tgoskits-demo/repo \
  'Please read this repository and briefly describe its StarryOS syscall test structure. Answer in Simplified Chinese.'
```

## 边界

当前提供 x86_64 QEMU 离线 smoke、显式执行的模拟 API 非交互和 TUI 回归，以及手动在线 demo。
默认 Linux sandbox、CI 真实模型请求和其他架构上的 Codex CLI 仍未覆盖。

初次验证时有一次运行触发了 420 秒 QEMU 超时。第三次模型请求带回了成功的
`apply_patch` 结果，随后没有收到执行 `sh hello.sh` 和 `git diff` 的工具结果。
当时的日志没有记录第三次响应的写入状态，Codex JSON 也只留在了临时客机镜像里。
现有记录还不足以判断当时卡在响应传输、命令执行还是结果回传。
