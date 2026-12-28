---
sidebar_position: 3
sidebar_label: "矩阵执行"
---

# CI 矩阵执行

Jenkins 在主任务生成检查计划。每条检查有自己的工作区和日志，Jenkins 将结果写入 GitHub Checks。

## 1. 分组门禁

`tgoskits-ci` 使用同一份测试计划启动子任务。检查状态与子流水线状态分层汇总。

### 1.1 预检

计划选中 Preflight 时，格式、文档、同步和配置检查必须通过。失败后不启动下游任务。因精确选测未选中的检查在 `skipped-checks.json` 中记录原因。

### 1.2 测试分组

Workspace、ArceOS、StarryOS 和 AxVisor 分别汇报 JUnit 结果。某个分组失败后，在对应任务的 `target/jenkins/checks/<id>/test.log` 查看原始命令输出。未完成和取消的任务均不能作为通过证据。

## 2. 单行执行

`scripts/jenkins/pipelines/pipeline.groovy` 中的 `checkBranch()` 在指定 Linux 节点上检出提交并恢复执行记录。

### 2.1 环境与输入

`run_check.py` 选择镜像并传入命令参数。板测需要 `OSTOOL_SERVER`，普通检查无需该变量。工作区清理前归档日志、结果及性能文件。

### 2.2 构建复用

预检生成的 `tg-xtask` 可供下游使用，无法复用时执行原始 `cargo xtask` 命令。StarryOS 性能测量独立构建一次工具，随后分发到各测量工作区。

## 3. 从命令到用例

一个 OS 测试命令通常会继续展开测试目录、构建配置和多个用例。CI 矩阵关注平台与能力选择，任务工具负责构建和逐例运行，二者的去重边界不能混淆。

### 3.1 发现与构建

`tools/axbuild/src/execution/qemu/discovery.rs` 的 `discover_qemu_cases()` 发现配置并查找最近的构建包装文件，`group_cases_by_build_config()` 按构建配置归组，`prepare_case_build_groups()` 为各组准备构建。共享框架尽量复用相同构建，但不同配置和独立矩阵 job 并不自动共用一次编译。

Starry、AxVisor 的资产层还会选择 `CasePipeline` 并准备 rootfs、overlay 和测试程序；ArceOS 使用自己的 feature-based runner。完整实现与系统差异见[测试基础设施](../../build/test_infra.md)、[ArceOS 测试](../../build/arceos/test.md)、[Starry 测试](../../build/starry/test.md)及[AxVisor 测试](../../build/axvisor/test.md)。

当前 Starry `qemu` 和 `qemu-e1000` wrapper 的 kernel build identity 都包含
`ax-runtime/tls`，因此普通 QEMU runtime 证据只覆盖 kernel-TLS profile；旧的无 kernel-TLS
（userspace-TLS）全套 QEMU lane 已从这组矩阵中移除。`check_kernel_tls_modes.py` 只检查
cpu-local/ax-cpu 的 feature 传播和 rustc cfg，不替代另一 profile 的真实 QEMU runtime
验证。

### 3.2 运行与判定

测试配置里的 `success_regex`、`fail_regex` 和 `timeout` 属于用例协议。比如 Starry 分组系统测试要求最终的 `STARRY_GROUPED_TESTS_PASSED`，并把 panic、锁依赖致命错误和 `STARRY_GROUPED_TEST_FAILED:` 作为失败信号；看到前面某个子测试打印成功，不能代替最终分组结果。

`QemuTestSummary` 记录每个用例的成功或失败，`finalize_qemu_test_run()` 在存在失败项时返回错误。这个结果继续传到任务工具、`Run command`、矩阵 job 和 workflow。板卡测试走对应板卡执行链路，需要同时考虑板卡服务、文件传输、启动和测试输出，不能直接套用 QEMU 的宿主环境假设。

### 3.3 超时层级

至少要区分矩阵 `timeout_minutes`、用例配置 `timeout` 和具体测试程序内部的等待。前者限制整个 job，后者限制一次运行；构建、镜像下载和资产准备也消耗 job 时间。

当任务被外层超时或 fail-fast 取消时，可能没有完整用例汇总。应先确定超时发生在构建、启动还是测试阶段，再考虑修复；不要通过统一增加超时、削弱失败匹配或反复重跑把真实错误掩盖掉。
