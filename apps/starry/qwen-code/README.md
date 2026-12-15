# StarryOS Qwen Code 应用

本目录提供在 StarryOS `x86_64` QEMU 中运行 `@qwen-code/qwen-code@0.29.7` 的应用配置，以及在 Linux 宿主机与 StarryOS 客户机上共用的本地模拟 API 功能测试。测试借助本地 `127.0.0.1` 模拟服务端验证 CLI 启动、OpenAI 兼容 HTTP 与 SSE 交互、HTTP 429 重试以及 `read_file`、`edit`、`run_shell_command` 工具调用，不访问外部模型服务。

## 1. 运行依赖与构建

应用通过预构建脚本把客机所需的 Node.js 运行时、Alpine 工具和固定版本的 `qwen-code` 归档注入 rootfs overlay，再由 `build-x86_64-unknown-none.toml` 与 `qemu-x86_64.toml` 描述 StarryOS 的构建特性和启动参数。理解这条准备链路可以判断本地运行与持续集成中依赖缺失、归档损坏或镜像容量不足的来源。

### 1.1 锁定包与完整性校验

应用使用纯 JavaScript 包 `@qwen-code/qwen-code@0.29.7`，其源码归档地址与校验值在 `prebuild.sh` 和 `run-linux.sh` 中固定。归档地址为 `https://registry.npmjs.org/@qwen-code/qwen-code/-/qwen-code-0.29.7.tgz`，SHA-256 校验和为 `b88af82c858d6adc0f60da7e57a621e30f18a32fb59185812e77498e6dba2af1`，SHA-512 SRI 为 `sha512-DDGKbMM8DPhER1RGEDnKWs81uprS4jLR2wwvkg3Melz/FlT4Xp6Qj3F2ZZCn+K14JqfSNO0dB6AY5pKAEGkmOA==`。两个入口在复用已有归档前都会重新计算 SHA-256，并在不匹配时中止构建，避免把被篡改或下载不完整的归档带入客机镜像。

### 1.2 客机运行时注入

`prebuild.sh` 在 Linux 宿主上通过暂存的 Alpine apk 归档准备客机运行时，安装 `nodejs`（要求版本不低于 22，主版本可由 `QWEN_NODE_MAJOR=22|24` 选择）、`icu-data-full`、`bash`、`ripgrep`、`curl` 和 `ca-certificates`。脚本随后读取 `/usr/bin/node` 的 `PT_INTERP` 解释器路径，把共享动态库、对应的 musl 加载器和 `icudt*.dat` ICU 数据表复制进 overlay，使客机中的 `/usr/bin/node`、`qwen-code` 归档与 `/usr/bin/qwen-code-harness.mjs` 可以脱离宿主库独立运行。

客机镜像的容量准备同样由 `prebuild.sh` 完成。当根镜像可用字节不足以容纳 overlay 预留空间时，脚本调用 `resize2fs` 扩展 ext4 镜像；当空闲 inode 数量低于预留需求时也会继续扩容并重复检查，直到字节与 inode 两项条件都满足。环境变量 `TGOSKITS_PREBUILT_CONTAINER=1` 用于声明处于预构建容器环境，此时脚本直接依赖已安装的宿主工具，任何缺失依赖都会报错退出，而不会调用 `apt-get` 或 `curl` 修改容器状态。

### 1.3 构建配置与启动参数

`build-x86_64-unknown-none.toml` 将 StarryOS 目标固定为 `x86_64-unknown-none`，并启用 `ax-driver/nvme`、`ax-driver/virtio-net`、`ax-driver/virtio-gpu`、`ax-driver/virtio-input` 和 `ax-driver/virtio-socket` 特性，覆盖 QEMU 中 NVMe 根盘与 virtio 网络设备所需的驱动。`qemu-x86_64.toml` 使用 `q35` 机型、`Haswell` CPU、`4G` 内存与 UEFI 启动，把每次运行生成的 `rootfs-x86_64-alpine.img` 作为 NVMe 磁盘挂载，并通过 `-netdev user,id=net0,restrict=on` 限制网络出口。

启动配置中的 `shell_check_steps` 在串口出现 `root@starry:` 提示符后执行 `/usr/bin/qwen-code-guest-runner.sh`，并以 `ALL_TESTS_DONE` 作为成功标记；`fail_regex` 同时监听内核 panic、页错误、段错误、非法指令以及 `QWEN_CODE_L1_FAILED`、`QWEN_CODE_L2_FAILED`、`ALL_TESTS_FAILED` 等失败标记。外层 `timeout` 设为 900 秒，覆盖 Case 2A 的 270 秒、Case 2B 的 450 秒以及启动和离线检查开销。

## 2. 测试流程与隔离

测试流程由共享脚本 [`harness/qwen-code-harness.mjs`](harness/qwen-code-harness.mjs) 承担，Linux 与 StarryOS 两端只在启动方式和网络隔离手段上不同。脚本仅使用 Node.js 内置模块，所有模型请求都发往本地临时端口上的模拟服务端，测试密钥固定为 `sk-mock-local-only`，模型名固定为 `mock-qwen-model`。

### 2.1 网络与环境隔离

共享脚本 [`harness/qwen-code-harness.mjs`](harness/qwen-code-harness.mjs) 在每个用例开始前创建独立临时工作根目录，并通过 `buildIsolatedEnv()` 生成清洁环境，仅保留最小 `PATH` 和指向临时目录的 `HOME`、`TMPDIR`、`XDG_*` 变量。Linux 端的 `run-linux.sh` 通过 `unshare --user --map-root-user --net` 创建仅含 `lo` 回环接口的网络命名空间，再用 `env -i` 清除宿主代理、凭据与用户目录影响，并用固定 SHA-256 校验后的 `qwen-code` 运行时启动共享脚本。

StarryOS 端的隔离由 `qemu-x86_64.toml` 与 `harness/qwen-code-guest-runner.sh` 共同完成。前者在 QEMU 用户态网络中启用 `-netdev user,id=net0,restrict=on`，阻断外部互联网连接但保留 virtio-net 初始化与 `127.0.0.1` 回环通信；后者在客机内创建私有临时目录，以 `env -i` 清空环境变量后使用 `/usr/bin/node` 运行 `/usr/bin/qwen-code-harness.mjs`，并传入 `--require-rg` 要求客机具备可用的 `rg`。

### 2.2 离线检查与模拟接口用例

`harness/qwen-code-harness.mjs` 的主流程依次调用 `runLevel1()`、`runCase2A_Http429Retry()` 和 `runCase2B_FileAndShellWorkflow()`，每个函数对应一个独立的验证阶段；辅助函数 `validateReadToolResult()`、`validateEditToolResult()`、`validateShellToolResult()` 和 `validateJsonOutput()` 负责对工具结果与 JSON 协议做结构化断言。

| 函数 | 验证职责 |
| --- | --- |
| `runLevel1()` | 检查 Node.js 版本不低于 22、完整 ICU 数据、`qwen --version` 与 `qwen --help`、`bash`、`git`、`curl`、`rg` 以及 `127.0.0.1` 回环端口绑定能力 |
| `runCase2A_Http429Retry()` | 模拟服务端首次返回带 `Retry-After: 1` 的 HTTP 429，随后验证重试请求与首次请求载荷完全一致、重试间隔不小于 750 毫秒且最终响应包含随机 nonce |
| `runCase2B_FileAndShellWorkflow()` | 执行 4 轮交互，依次驱动 `read_file`、`edit`、`run_shell_command` 三个工具，并在服务端与磁盘两侧独立校验文件内容、命令输出、哨兵文件 nonce 和 JSON 统计 |

`runLevel1()` 在全部离线检查通过后打印 `QWEN_CODE_L1_PASSED`，任何检查失败都会打印 `QWEN_CODE_L1_FAILED` 并抛出错误。`runCase2A_Http429Retry()` 使用随机生成的 prompt nonce 和 response nonce 防止响应回放，同时断言重试期间模拟服务端没有并发请求，且最终 `-o json` 输出为合法事件数组、工具调用统计为 0。

`runCase2B_FileAndShellWorkflow()` 先写入内容为 `echo hello` 的 `greeting.sh`，通过模拟服务端在 4 轮请求中依次下发 `read_file`、`edit` 和 `run_shell_command` 工具调用，并在每轮校验消息历史中的 `tool_call_id` 与工具名顺序。测试在 `edit` 返回后直接读取磁盘确认 UTF-8 内容变为 `echo 你好`，在 shell 工具返回后核对 `Exit Code: 0`、`Signal: (none)`、输出文本 `你好` 以及独立哨兵文件中写入的 nonce，最后检查 `-o json` 的 `system/init` 版本、`result` 事件和 `stats.tools` 的 3/3 成功计数，通过后打印 `QWEN_CODE_L2_PASSED`，主流程结束时打印 `ALL_TESTS_DONE`。

### 2.3 预构建与负向单元测试

`tests/test_prebuild.py` 包含 6 个标准库单元测试，覆盖预构建脚本的依赖约束、归档校验、镜像容量和外部目录保护，以及测试框架自身的负向断言。测试通过伪造 `PATH` 中的 `apt-get`、`curl` 并检查调用日志，确认预构建容器缺少依赖时立即失败且不修改环境。

这 6 个测试分别验证：预构建容器缺少依赖时的失败行为、损坏 tarball 被 SHA-256 校验拒绝且不进入 overlay、外部 `STARRY_STAGING_ROOT` 内容被保留、根镜像字节不足时容量扩展保持幂等、inode 不足时触发扩容，以及调用 `--self-test-fault-injection` 运行 9 个负向用例。最后一项直接执行 `node harness/qwen-code-harness.mjs --self-test-fault-injection`，要求 9 个故障注入场景全部被断言拦截并输出 `FAULT_INJECTION_SELF_TEST_PASSED`。

持续集成中的 `.github/ci/checks/static.toml` 定义了检查项 `test-qwen-code-prebuild`，在运行测试前强制要求宿主存在 `node`、`mkfs.ext4`、`dumpe2fs`、`resize2fs` 和 `e2fsck`，随后通过 `unittest.defaultTestLoader.discover()` 加载 `apps/starry/qwen-code/tests` 下的 `test_prebuild.py`。该检查显式拒绝未发现任何测试、出现 `result.skipped` 或测试失败的情况，避免因缺少 e2fsprogs 或 Node.js 被静默跳过而得到虚假的通过结果。

## 3. 运行方式

应用提供宿主机 Linux 运行、StarryOS QEMU 运行和单元测试三种入口，分别对应共享测试脚本的不同启动上下文。三个入口共用同一套用例与通过标记，因此可以用相同输出判断结果。

### 3.1 宿主机运行

在 Linux 宿主机中执行 `run-linux.sh`，脚本会校验或下载固定版本的 `qwen-code` 归档、准备隔离工作目录并在独立网络命名空间中运行 L1 与 L2 全部用例。

```bash
bash apps/starry/qwen-code/run-linux.sh --require-rg
```

参数 `--require-rg` 会把 `ripgrep` 从可选检查改为强制检查，宿主机缺少 `rg` 时 `runLevel1()` 直接失败而不是记录跳过。端到端全部通过时，输出依次包含 `QWEN_CODE_L1_PASSED`、`QWEN_CODE_L2_PASSED` 和 `ALL_TESTS_DONE`，进程以 0 退出。

### 3.2 StarryOS 运行

通过项目任务工具启动 StarryOS 应用时，`cargo xtask starry app qemu -t qwen-code --arch x86_64` 负责编译内核、把预构建 overlay 注入本次运行的 NVMe rootfs 镜像、启动 StarryOS QEMU 虚拟机，并在串口提示符出现后自动执行 `/usr/bin/qwen-code-guest-runner.sh`。

```bash
cargo xtask starry app qemu -t qwen-code --arch x86_64
```

客机内的 `harness/qwen-code-guest-runner.sh` 在 `env -i` 与私有临时目录中启动共享测试脚本，测试内容与宿主机一致，通过时同样打印 `QWEN_CODE_L1_PASSED`、`QWEN_CODE_L2_PASSED` 和 `ALL_TESTS_DONE`，同时由 `qemu-x86_64.toml` 的 `fail_regex` 捕获运行期崩溃标记。

### 3.3 单元测试执行

不启动 QEMU 时，可以直接在仓库根目录运行 Python 单元测试套件，校验预构建脚本的容量计算、容器依赖约束、外部 staging 目录保护以及故障注入自检。

```bash
python3 -m unittest apps/starry/qwen-code/tests/test_prebuild.py -v
```

测试使用标准库 `unittest` 发现 `tests/test_prebuild.py` 中的 6 个用例，全部执行完毕后输出 `Ran 6 tests ... OK` 并以 0 退出；若宿主缺少 `mkfs.ext4`、`dumpe2fs`、`resize2fs` 或 `node`，相关用例会显示为 skipped，因此持续集成检查会额外拒绝任何 skipped 结果。

## 4. 验证结果与范围

共享测试套件已在 Linux 宿主机与 StarryOS QEMU 的 TCG、KVM 两种后端上完成实测，下面记录三次通过的运行结果，并说明当前平台配置与测试覆盖边界。

### 4.1 实测记录

三次测试运行均覆盖 `runLevel1()`、`runCase2A_Http429Retry()` 和 `runCase2B_FileAndShellWorkflow()`，并都输出了完整的 L1、2A 重试与 2B 三工具通过标记。记录表对比了各环境的 Node.js 版本、网络隔离方式、验证结果和运行耗时。

| 运行环境 | Node.js 版本 | 网络隔离 | 验证结果 | 用时与退出码 |
| --- | --- | --- | --- | --- |
| Ubuntu 24.04 `x86_64` 宿主机 | `Node v26.15.0` | `unshare --net` | `L1 + 2A(retryDelay≈1006ms) + 2B(3/3)` | exit 0 |
| StarryOS `x86_64` QEMU TCG（未启用 KVM） | `Node v24.24.0` | `restrict=on` | `L1 + 2A(retryDelay≈3446ms) + 2B(3/3)` | `89.46s`，exit 0 |
| StarryOS `x86_64` KVM QEMU | `Node v24.24.0` | `restrict=on` | `L1 + 2A(retryDelay≈1015ms) + 2B(3/3)` | `19.44s`，exit 0 |

上述记录表明，在 Ubuntu 24.04 `x86_64` 宿主机的 `unshare --net` 隔离下，以及在 StarryOS `x86_64` QEMU 的 TCG 与 KVM 两种运行方式下，`retryDelay` 均满足不小于 750 毫秒的重试间隔要求，2B 工作流的 3 个工具调用全部成功，三次运行均以 exit 0 结束。

### 4.2 约束与覆盖边界

当前应用只支持 `x86_64` 架构，`prebuild.sh` 会拒绝其它架构输入，`qemu-x86_64.toml` 固定使用 UEFI 启动、`q35` 机型、`-cpu Haswell` 和 `-m 4G` 内存配置。测试期间会同时运行 harness 与 `qwen-code` 0.29.7 两个 Node.js 进程，在 `-m 2G` 内存下会因内存不足而失败，因此 4G 内存是当前配置的必要下限。

本测试套件只覆盖本地模拟服务端驱动的 CLI 离线检查、HTTP 429 重试和文件与命令工具工作流，不覆盖在线模型 API 的真实网络调用，也不覆盖交互式 TUI 界面；任何依赖外部模型服务或终端交互的行为都需要在该套件之外单独验证。
