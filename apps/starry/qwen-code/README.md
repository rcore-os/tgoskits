# StarryOS Qwen Code App

这个目录提供在 StarryOS `x86_64` QEMU 中运行 `@qwen-code/qwen-code@0.29.7` 的应用配置，以及一套在 Linux 宿主机和 StarryOS 客户机上共用的本地模拟 API 功能测试。测试不访问外部模型服务，只通过本地 `127.0.0.1` 模拟服务端验证 CLI 启动、OpenAI 兼容 HTTP/SSE 交互、HTTP 429 重试以及 `read_file`、`edit`、`run_shell_command` 工具调用。

## 版本与依赖

- Qwen Code：固定使用 `@qwen-code/qwen-code@0.29.7`（`dependencies: {}` 纯 JS 包）
  - Tarball：`https://registry.npmjs.org/@qwen-code/qwen-code/-/qwen-code-0.29.7.tgz`
  - SHA-256：`b88af82c858d6adc0f60da7e57a621e30f18a32fb59185812e77498e6dba2af1`
  - SHA-512 SRI：`sha512-DDGKbMM8DPhER1RGEDnKWs81uprS4jLR2wwvkg3Melz/FlT4Xp6Qj3F2ZZCn+K14JqfSNO0dB6AY5pKAEGkmOA==`
- 运行时闭包：`prebuild.sh` 按基础 rootfs 对应的 Alpine 分支安装 `nodejs`（`>=22`，可通过 `QWEN_NODE_MAJOR=22|24` 指定）、`icu-data-full`、`bash`、`ripgrep`、`curl` 和 `ca-certificates`，并复制所需动态库、`PT_INTERP` musl 加载器与 ICU 数据表到 overlay。

## 测试内容

共享测试脚本 [harness/qwen-code-harness.mjs](harness/qwen-code-harness.mjs) 仅使用 Node.js 内置模块，在两端执行相同用例：

1. 网络与环境隔离：Linux 端通过 `unshare --user --map-root-user --net` 切到仅含 `lo` 的网络命名空间，并以 `env -i` 清空宿主代理、凭据与 `HOME`/`XDG_*` 变量。StarryOS 端在 `qemu-x86_64.toml` 中启用 `-netdev user,id=net0,restrict=on` 阻断外网出口，保留 `127.0.0.1` 回环；客户机脚本同样用 `env -i` 和独立临时目录运行。
2. L1 离线检查（`QWEN_CODE_L1_PASSED`）：检查 Node.js 版本（`>=22`）、完整 ICU 数据（`zh-CN` 月份格式化）、`qwen --version`（`0.29.7`）、`qwen --help`（含 `--bare`、`--auth-type`、`--openai-base-url`），以及 `bash`、`git`、`curl`、`rg` 和本地回环端口绑定。
3. L2 本地模拟 API 工作流（`QWEN_CODE_L2_PASSED`）：在 `127.0.0.1` 临时端口启动 OpenAI 兼容 HTTP/SSE 服务（同时支持 `stream: true` 和非流式 JSON），校验请求使用测试密钥 `sk-mock-local-only` 与模型名 `mock-qwen-model`：
   - 用例 2A（HTTP 429 重试）：首次返回 `429` 和 `Retry-After: 1`，检查客户端等待后重发等价请求并返回含本次随机 nonce 的响应。
   - 用例 2B（4 轮工具调用）：准备输出 `hello` 的 `greeting.sh`，依次检查工具声明含 `read_file`、`edit`、`run_shell_command`，下发 `read_file`；核对 `tool_call_id` 与文件内容后下发 `edit` 将 `echo hello` 改为 `echo 你好`；读盘校验修改后的 UTF-8 内容并确认凭据文件不存在后，下发 `run_shell_command` 执行 `sh greeting.sh && printf '%s\n' '<nonce>' > .workflow-command-ok`；核对命令退出码 `0`、无信号、输出 `你好` 及凭据文件内容后返回最终摘要。进程退出后独立核验退出码、`-o json` 结果和 `stats.tools`（3 次调用全部成功）以及磁盘文件。
4. 故障注入自检：支持 `--self-test-fault-injection`，用于检查校验逻辑会拒绝错误 `tool_call_id`、未实际改盘的编辑、非零退出码、信号终止、缺失凭据文件或冲突输出。

## 运行方式

在 Linux 宿主机运行：

```bash
bash apps/starry/qwen-code/run-linux.sh
```

在 StarryOS `x86_64` QEMU 运行：

```bash
cargo xtask starry app qemu -t qwen-code --arch x86_64
```

运行预构建脚本与校验逻辑单元测试：

```bash
python3 -m unittest apps/starry/qwen-code/tests/test_prebuild.py -v
```

测试通过后依次输出 `QWEN_CODE_L1_PASSED`、`QWEN_CODE_L2_PASSED` 和 `ALL_TESTS_DONE`。

## 验证记录

| 运行环境 | Node.js / Qwen Code | 网络隔离 | L1 离线检查 | L2 用例 2A（429 重试） | L2 用例 2B（4 轮工具调用） | 退出码 |
| --- | --- | --- | --- | --- | --- | --- |
| Ubuntu 24.04 (`x86_64`) | `v26.15.0` / `0.29.7` | `unshare --user --map-root-user --net` | 通过（含 `rg`） | 通过（`requests=2`，`retryDelay≈1006ms`） | 通过（`turns=4`，`tools=3/3`） | `0` |
| StarryOS `x86_64` KVM QEMU (`-m 4G`) | `v24.24.0`（Alpine `v3.23`） / `0.29.7` | `-netdev user,id=net0,restrict=on` | 通过（含 `rg`） | 通过（`requests=2`，`retryDelay≈1015ms`） | 通过（`turns=4`，`tools=3/3`） | `0` |

## 已知限制

- 当前只配置了 `x86_64` 目标（UEFI、`-cpu Haswell`、`-m 4G`，两个并发 Node.js 进程在 `-m 2G` 下会耗尽内存）。
- 当前测试覆盖 CLI 启动、协议交互、重试和工具调用，不包含真实在线模型服务和交互式 TUI。
