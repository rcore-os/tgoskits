---
sidebar_position: 3
sidebar_label: "矩阵执行"
---

# CI 矩阵执行

`ci_plan.py` 输出的是执行计划，不是测试结果。实际覆盖需要顺着 `ci.yml` 的分组依赖、`reusable-check-matrix.yml` 的步骤日志和 `cargo xtask` 的用例汇总逐层确认。

计划和结果的公共 shell/Python 逻辑由 `.github/actions/ci-plan`、`.github/actions/ci-result` 及 `scripts/test/ci_result.py` 复用。调用者仍保留各自的 `needs`、secrets、资源队列和矩阵失败策略，因此复用不会合并不同能力边界。

## 1. 分组门禁

`_build_main_plan()` 生成静态检查，`_build_test_group_outputs()` 按 Workspace、ArceOS、Starry、AxVisor 分组生成 `*_matrix` 和 `*_required`。某组未被选择时，caller 不调用空矩阵。

### 1.1 Preflight

普通运行的 `static.toml` 包含多类前置检查。它们可以作为同一矩阵中的不同 job 调度，不能假定它们按表格顺序执行。

| 检查 | 当前命令 | 作用 |
| --- | --- | --- |
| Formatting + publish dry-run | `cargo fmt --all -- --check`，随后 `cargo publish --workspace --dry-run --no-verify` | 验证格式和打包预检，不实际发布软件包 |
| Axvisor control plane layering | `python3 scripts/test/check_axvisor_control_layers.py` | 验证 Axvisor 控制面分层，拒绝反向依赖与散落的请求路径 |
| Synchronization lint | `cargo xtask sync-lint --since "$SINCE_REF"` | 验证共享实现同步约束，并构建后续可复用的任务工具 |

`static_checks` 必须满足规划成功、`should_run=true` 且 `static_required=true`。exclusive 套件模式有意不执行此阶段，不能把这种 skipped 当成格式已经通过。

### 1.2 测试分组

四个下游 caller 都要求 `plan_ci` 成功、自己的 `*_required=true`，并接受 Preflight 成功或 skipped。它们使用 `always()` 检查依赖结果，使有意跳过 Preflight 的精确套件仍能运行，但不会放行失败的 Preflight。

| 分组 | 代表性执行链路 |
| --- | --- |
| Workspace | 增量 Clippy；std 白名单测试；同一行追加 Linux perf 下载契约、task-switch 换算和 qperf 描述符/入口回归 |
| ArceOS | 各架构 `arceos test qemu`；部分行先验证启动、SMP 或追加 task-ipi 场景 |
| Starry | 四个架构行都在 `starry test qemu` 后追加 `ktest qemu -p starry-kernel`；AArch64 的 ktest 显式复用含 RGA 与 kernel-TLS 的普通 QEMU build 配置；独立板卡行运行 `starry test board` |
| AxVisor | 按清单运行 QEMU、Intel VMX、AMD SVM 和具体板卡场景；一行可包含多个启动变体 |

完整命令以 `.github/ci/checks/*.toml` 的 `command` 为准。ArceOS、Starry 和 AxVisor 的集成测试不能用一次宿主 `cargo test` 替代，Workspace 的 std 测试也不证明内核启动或硬件行为。

AArch64 的普通 Starry QEMU wrapper 复用包含 `rga` 和 `ax-runtime/tls` 的 kernel build
identity。该行随后使用同一份 `test-suit/starryos/qemu/standard/build-aarch64-unknown-none-softfloat.toml`
运行独立的 `starry-kernel` `axtest_kernel`，因此保留约 228 个内核 axtest 注册项的失败
信号，同时不会重新引入默认无 RGA 的 kernel 构建。普通 QEMU 的 native C/LTP 结果与
内核 axtest 各自承担不同运行时断言。

### 1.3 并行与失败范围

主 CI 为各组启用 `fail_fast`，执行器默认 `max_parallel=256`。一个矩阵行失败可能取消该组剩余行，但不会通过这一设置取消其他 caller 的矩阵；等待标签匹配的行也不意味着存在 256 台机器。

已取消的兄弟行没有完成验证，不能和 success 一起计为通过。工作流级队列及取消旧 run 的机制见[事件与调度](events.md)，它们与这里的组内 fail-fast 是不同层次。

AxVisor 功能夜测关闭矩阵 fail-fast，GICv2、GICv3 压力测试以及原生 StarryOS、
AxVisor+StarryOS、AxVisor+Linux 真机器人场景各使用独立矩阵行。每行有自己的
超时、日志和结果；一个场景失败或超时不会取消其他场景。板卡服务按租约分配实体板，
资源不足时等待可用资源，不代表必须并行操作同一块板。最终 Nightly Result 仍要求
全部检查成功，失败不会被转为通过。

矩阵 fail-fast 只控制不同 job。单行命令仍由 `bash -e -o pipefail` 执行，因此独立
夜测场景应拆成不同 check；同一场景中的构建、准备和运行保持失败即停，避免使用
失败后的产物继续执行。取消整个 workflow、共享前置阶段失败或缺少可用资源仍可能
使场景无法执行，需要按实际原因报告。

## 2. 单行执行

执行器只有一个 matrix job。它在 job 级来源检查通过后，才按 `matrix.runs_on`、`matrix.container_image` 和 `matrix.timeout_minutes` 准备执行环境。

### 2.1 环境与输入

`run.steps` 的顺序决定了环境故障会出现在哪一个阶段。排障应定位第一个失败步骤，而不是只看最终红色 job。

```mermaid
flowchart TD
    checkout[Checkout code] --> preflight[自托管或容器环境检查]
    preflight --> history[增量命令按需补齐 Git 历史]
    history --> cache[按需恢复 Rust cache]
    cache --> artifact[按需下载和恢复 tg-xtask]
    artifact --> command[Run command]
    command -->|成功且为 producer| upload[打包并上传 tg-xtask artifact]
    command -->|失败| failure[打印实际命令并返回原退出码]
```

自托管预检确认 `rustc`、`cargo` 可用；KVM 行还检查 `/dev/kvm` 的读写权限。容器预检按 `container_preflight` 检查 Git、用户态 QEMU 和交叉编译器；它不等于已经执行了内核 QEMU 测试。

`fetch_depth` 来自矩阵。配置中的 `full` 会由 planner 转为托管环境的完整历史或自托管环境的浅历史策略，不能仅从单词 `full` 推断 checkout 实际参数。使用 `SINCE_REF` 的增量命令在执行前还会经过 `Prepare incremental Git history`：浅检出取回当前提交和基准的完整祖先，完整检出只补取缺失的基准，再确认二者的合并基准。准备失败会直接终止任务，避免因缺少历史而意外扩大为全量检查；这一步不改变检出的提交。

`run.env` 通过 Git 的 `GIT_CONFIG_COUNT` 配置环境把 `maintenance.auto` 设为 `false`，从 `Checkout code` 的第一次 fetch 起覆盖整个 job。Git 2.54 默认采用 geometric 维护策略，checkout 设置的 `gc.auto=0` 无法阻止该策略的后台 repack；后台进程会改写 `.git/shallow`，可能与后续取历史操作冲突。在后续步骤才禁用维护不能收回已经派生的后台进程，因此配置放在 job 环境中。这里保留原来的历史范围与错误传播，不依赖重试或忽略 fetch 错误。

### 2.2 命令与凭据

`Run command` 将 `matrix.command` 写入 runner 临时目录的脚本，用 `bash -e -o pipefail` 执行。脚本失败后打印展开后的命令并返回相同退出码，不把错误转换成绿色步骤。

`SINCE_REF`、`STARRY_APK_REGION` 等通过环境变量传入。Wi-Fi 凭据仅在 `wifi_secrets=true` 的矩阵行提供；其他行显式取消这两个变量。`CLAW_API_KEY` 由调用者按工作流配置传入。调试时不要打印凭据，也不要把是否获得 secrets 当作机器隔离的证明。

### 2.3 artifact 与缓存

`run-sync-lint` 成功后，把 `target/debug/tg-xtask` 打包成 `tg-xtask-bin` artifact。声明 `download_xtask_bin_artifact` 的后续行下载、解包并检查可执行文件；这与 `Swatinem/rust-cache` 的依赖缓存不是同一个机制。

当消费者命令是单行 `cargo xtask ...` 时，执行器可以改写为 `target/debug/tg-xtask ...`。多行命令不会自动逐行改写，因此 Starry 等清单会显式写出二进制路径。新增消费者时要同时核对 producer、job 依赖和命令形态。

exclusive 套件行禁用 artifact 依赖并直接调用 `cargo xtask`。自托管行的 `cache_key` 始终为空；只有显式非空键才启用 Rust cache，主 CI 只在 `main` 或 `dev` 的 push 下允许保存该缓存。

## 3. 从命令到用例

一个 OS 测试命令通常会继续展开测试目录、构建配置和多个用例。CI 矩阵关注平台与能力选择，任务工具负责构建和逐例运行，二者的去重边界不能混淆。

### 3.1 发现与构建

`scripts/axbuild/src/execution/qemu/discovery.rs` 的 `discover_qemu_cases()` 发现配置并查找最近的构建包装文件，`group_cases_by_build_config()` 按构建配置归组，`prepare_case_build_groups()` 为各组准备构建。共享框架尽量复用相同构建，但不同配置和独立矩阵 job 并不自动共用一次编译。

Starry、AxVisor 的资产层还会选择 `CasePipeline` 并准备 rootfs、overlay 和测试程序；ArceOS 使用自己的 feature-based runner。完整实现与系统差异见[测试基础设施](../../build/test_infra.md)、[ArceOS 测试](../../build/arceos/test.md)、[StarryOS 测试](../../build/starry/test.md)及[AxVisor 测试](../../build/axvisor/test.md)。

当前 Starry `qemu` 和 `qemu-e1000` wrapper 的 kernel build identity 都包含
`ax-runtime/tls`，因此普通 QEMU runtime 证据只覆盖 kernel-TLS profile；旧的无 kernel-TLS
（userspace-TLS）全套 QEMU lane 已从这组矩阵中移除。`check_kernel_tls_modes.py` 只检查
cpu-local/ax-cpu 的 feature 传播和 rustc cfg，不替代另一 profile 的真实 QEMU runtime
验证。

### 3.2 标准库分片

完整白名单的标准库测试由 `run_std_test_command()` 选择软件包，再由
`StdTestShard` 按已选集合的顺序分片；同一软件包的全部 feature profiles
仍由原 `run_std_tests()` 执行。未指定分片时，`cargo xtask test` 保持完整串行执行。
增量与分片组合时先应用 `--since`，因此各份必须使用相同源码与比较基准。

`cargo xtask test --shard 1/4` 选择四份中的第一份，编号从1开始。
`INDEX/TOTAL` 要求两个正整数且 `INDEX <= TOTAL`；非法参数在执行前拒绝。
第一个已选包进入第一份，之后轮流分配；原顺序在每份内保留。
合法空分片打印说明并成功退出，未运行测试的 feature profile 仍按原规则判为失败。

`.github/ci/checks/workspace.toml` 声明全部四份，每份保留60分钟 job 期限。
`scripts/test/ci_std.sh` 只准备原 sfdisk 前置条件并转交任务工具，第一份显式启用
`--with-auxiliary-checks`，独立执行原下载、cross-test、qperf 与 prebuild 检查一次。
分片不省略白名单成员、增长测试的故障切点或持久化屏障；Workspace 门禁继续要求
全部分片成功，失败或取消不能被其他份的成功代替。独立 job 需要各自构建，实际耗时
取决于调度、编译和共享 I/O；分片不承诺减少累计计算开销。

### 3.3 运行与判定

测试配置里的 `success_regex`、`fail_regex` 和 `timeout` 属于用例协议。比如 Starry 分组系统测试要求最终的 `STARRY_GROUPED_TESTS_PASSED`，并把 panic、锁依赖致命错误和 `STARRY_GROUPED_TEST_FAILED:` 作为失败信号；看到前面某个子测试打印成功，不能代替最终分组结果。

`QemuTestSummary` 记录每个用例的成功或失败，`finalize_qemu_test_run()` 在存在失败项时返回错误。这个结果继续传到任务工具、`Run command`、矩阵 job 和 workflow。板卡测试走对应板卡执行链路，需要同时考虑板卡服务、文件传输、启动和测试输出，不能直接套用 QEMU 的宿主环境假设。

### 3.3 超时层级

至少要区分矩阵 `timeout_minutes`、用例配置 `timeout` 和具体测试程序内部的等待。前者限制整个 job，后者限制一次运行；构建、镜像下载和资产准备也消耗 job 时间。

当任务被外层超时或 fail-fast 取消时，可能没有完整用例汇总。应先确定超时发生在构建、启动还是测试阶段，再考虑修复；不要通过统一增加超时、削弱失败匹配或反复重跑把真实错误掩盖掉。
