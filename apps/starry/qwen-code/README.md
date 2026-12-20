# StarryOS Qwen Code App

本目录提供在 StarryOS `x86_64` QEMU 中运行 `@qwen-code/qwen-code@0.30.6` 的应用配置，以及一套在 Linux 宿主机与 StarryOS 客户机之间共用的功能测试。测试只使用本地 `127.0.0.1` 上的模拟 OpenAI 兼容服务，不访问外部模型服务，也不需要任何模型凭据。

## 1. 版本与依赖

应用运行在基础 Alpine rootfs 之上，prebuild 阶段补齐 Node 运行时与 CLI 依赖。版本与来源固定如下。

- `@qwen-code/qwen-code`：`0.30.6`，来自 npm 官方 tarball，SHA-256 在 `prebuild.sh` 中固定校验
- Node.js：Alpine `v3.23` 仓库的 `nodejs`，要求主版本 ≥ 22
- 其余运行时依赖：`icu-data-full`（`Intl` 完整数据）、`bash`、`ripgrep`、`curl`、`ca-certificates`

`prebuild.sh` 复用与 `node-lang`、`llvm22` 相同的模式：把基础 rootfs 解到暂存树，通过 `qemu-user-static` 让 apk 解析依赖，再把本次事务新装的包所拥有的文件复制进 overlay。

## 2. 测试内容

harness 只使用 Node.js 内置模块，因此 Linux 与 StarryOS 两端执行的是同一份脚本、同一组断言。

### 2.1 L1 离线检查

L1 不发起任何模型请求，只验证运行环境本身是否完整，通过后打印 `QWEN_CODE_L1_PASSED`。检查项如下。

- Node.js 主版本 ≥ 22，且 `Intl` 能正确格式化中文月份（证明 ICU 数据到位）
- `qwen --version` 输出 `0.30.6`
- `qwen --help` 包含 `--auth-type`、`--openai-base-url`、`--approval-mode`、`--output-format`
- `bash`、`git`、`curl`、`ripgrep` 可用
- `127.0.0.1` 回环地址可以绑定

### 2.2 L2 模拟 API 测试

L2 在进程内起一个本地 OpenAI 兼容服务，模型侧的全部响应由它给出，通过后打印 `QWEN_CODE_L2_PASSED`。覆盖两个场景。

- **Case A（429 重试）**：首个请求返回 HTTP 429 与 `Retry-After: 1`，客户端在 ≥ 700 ms 后重发同一请求并成功；断言总请求数恰为 2，最终 `result` 文本与预期一致。
- **Case B（4 轮工具调用）**：依次驱动 `read_file` 读 `greeting.sh`、`edit` 把 `echo hello` 改为 `echo 你好`、`run_shell_command` 执行脚本并写哨兵文件，最后返回汇总；每轮都校验工具消息、工具调用 ID 与独立磁盘副作用（文件内容、哨兵文件），并断言 `stats.tools` 为 3/3 成功。

两个场景都通过后打印 `ALL_TESTS_DONE`，这是 QEMU 侧的 `success_regex` 锚点。

## 3. 运行方式

### 3.1 Linux 对照

Linux 侧在与客户机同源的 Alpine 用户态里运行同一份 harness，得到参照结果。

```bash
node apps/starry/qwen-code/harness/qwen-code-harness.mjs --platform linux --require-rg
```

### 3.2 StarryOS

在 StarryOS 上通过项目统一入口运行，prebuild 会自动准备 Node 与 qwen-code。

```bash
cargo xtask starry app qemu -t qwen-code --arch x86_64
```

期望在输出中看到 `QWEN_CODE_L1_PASSED`、`QWEN_CODE_L2_PASSED`、`ALL_TESTS_DONE`。

## 4. 验证记录

本节记录当前版本在两端实际跑出的结果。

两端都使用 Node.js v24.24.0 与 qwen-code 0.30.6，下面记录 2026-12-18 的实际运行结果。

| 环境 | 结果 | 备注 |
|:--|:--|:--|
| Linux（Alpine v3.23 用户态，真内核） | `QWEN_CODE_L1_PASSED`、`QWEN_CODE_L2_PASSED`、`ALL_TESTS_DONE` | 同一份 harness，退出码 0 |
| StarryOS x86_64（QEMU/TCG） | `QWEN_CODE_L1_PASSED`、`QWEN_CODE_L2_PASSED`、`ALL_TESTS_DONE` | QEMU 运行 234.79 秒，退出码 0 |

运行期间内核会打印两条 `failed to prepare page fault` 告警（`prepare_cow_fault` 在
`mapping_refs() == 0` 时返回 `BadState`）。该告警出现在无锁缺页的陈旧快照重试路径上，
外层会以 `FaultResult::Retry` 重试并正常恢复，进程不退出；本应用两次运行的 `L1`/`L2`
测试均继续通过。因此 `qemu-x86_64.toml` 的 `fail_regex` 不包含 `page fault`
（与已合入的 `web-browser-firefox` 修复 #3230 做法一致），只匹配 `panic`、
`segmentation fault` 与测试自身的失败标记。内核侧的告警抑制由 issue #3216 与 PR #3350 跟进。

## 5. 已知限制

以下范围不在当前实现之内，使用前请留意。

- 只配置并验证了 `x86_64` 目标；`aarch64`、`riscv64`、`loongarch64` 与实体板卡未覆盖
- 只覆盖离线与非交互路径，交互式 TUI 会话未验证
- 无 KVM 的 TCG 环境下 Node/V8 负载会触发陈旧缺页告警（见第 4 节），告警本身不阻断测试
- 不连接外部模型服务，也不提交任何真实凭据
