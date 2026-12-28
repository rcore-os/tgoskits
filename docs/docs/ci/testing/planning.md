---
sidebar_position: 2
sidebar_label: "检查规划"
---

# 检查规划

Jenkins 在 `scripts/jenkins/planning/matrix.py` 中读取已启用的清单。日常任务可以按改动选测，定时任务始终运行其清单中的全部检查。

## 1. 基线与输入

计划阶段先固定待测提交，再决定是否使用增量。基线、选择结果和跳过原因保存在本次构建的 `target/jenkins/report/` 中。

### 1.1 基线解析

日常事件由 `scripts/jenkins/github/repository.py` 解析基准。Actions 手动运行通过 `tools/ci/ci_resolve_since.sh` 生成 `since_ref`。

| 触发方式 | 基准 | 选测范围 |
| --- | --- | --- |
| 同仓 PR | 事件中的目标提交 | 按分叉点以来的累计改动选测 |
| 普通分支推送，包括强推 | 匹配当前提交的开放 PR 目标，确认没有 PR 时使用默认分支 | 按分叉点以来的累计改动选测 |
| `dev` 或 `main` 推送 | 推送前的提交，缺失时回退全量 | 完整矩阵 |
| 手动运行 | 可选的 40 位 `since_sha`，默认取第一父提交 | 所选范围内的完整矩阵 |

派发器通过 GitHub Compare API 查找普通分支的分叉点，Jenkins 用 `comparison_base()` 在本地核对祖先关系。PR 信息不确定、无法验证分叉点或合并基准不唯一时，保留完整计划。原计划补测直接复用已归档的选择和基准。

### 1.2 两种增量范围

流水线选测与 Cargo 选包分别计算。Clippy 和 `std-tests` 从同一份计划读取 `SINCE_REF`。Clippy 始终尝试增量选包。`std-tests` 只在增量计划中按包选测，完整计划执行 `cargo xtask test`。命令定义见 `scripts/jenkins/checks/workspace/cargo.toml`。

## 2. 软件包影响

`CiImpact` 保存影响分析依据。排查多跑或漏跑时，查看 `write_report()` 生成的 `impact.json`、`selected-checks.json` 和 `skipped-checks.json`。

### 2.1 数据结构

`analyze_pull_request()` 先区分无需分析的路径、全局输入和可精确分析的输入，再调用 `analyze_changed_paths()`。关键字段的含义如下。

| 字段 | 含义 |
| --- | --- |
| `full`、`reason` | 是否回退完整矩阵及原因 |
| `changed_paths` | 参与本次差异记录的路径 |
| `ignored_markdown`、`ignored_apps` | 不扩大运行时覆盖的文档和普通应用路径 |
| `changed_packages`、`affected_packages` | 直接变更软件包及反向依赖闭包 |
| `affected_oses` | 任意目标上被依赖关系影响的 OS |
| `targets`、`input_selections` | 架构目标和精确平台输入 |
| `test_suite_paths`、`exclusive` | 待展开的套件路径及是否只运行精确套件 |

没有填写 `impact_targets` 或 `impact_packages` 的检查通常作为公共检查保留。被忽略的应用路径只是不扩大 OS 运行时检查，并不保证这个 PR 的全部 CI 都不运行。

### 2.2 反向依赖传播

`load_metadata_by_arch()` 为 AArch64、x86_64、RISC-V 和 LoongArch 的 bare-metal target 分别读取带 `--locked --all-features` 的 Cargo metadata。`_affected_package_ids()` 从变更软件包计算反向依赖，检查是否触达 `OS_ROOT_PACKAGES` 中的根软件包。

只要任意架构触达 ArceOS 的 `arceos-test-suit`、Starry 的 `starry` 或 AxVisor 的 `axvisor`，该 OS 就进入 `affected_oses`。`_matches_impact()` 随后保留该 OS 的全部可用注册检查，包括其他架构、KVM 和板卡，不只保留最初命中的架构。

独立 axtest 软件包还通过 `_affected_axtest_runs_in_arceos_ci()` 补充其声明架构的 ArceOS 测试目标。AxLoader 等专项检查通过 `impact_packages` 选择；不应把所有跨平台组件都硬编码成某一个 OS 的路径规则。

### 2.3 配置与保守回退

`_known_input_selections()` 识别具名 QEMU、board 配置。能精确定位的平台只选择对应检查；已知属于某个 OS、却没有匹配注册的输入由 `_resolve_input_fallbacks()` 扩大到该 OS 的覆盖范围。

`Cargo.toml`、工具链、`.cargo`、CI 配置、planner、`xtask` 和 `tools/axbuild` 等全局输入会触发完整矩阵。未知源码、依赖信息缺失或分析异常也回退完整矩阵，而不是默默缩小范围。

`Cargo.lock` 是 `SOFT_GLOBAL_PATHS` 中的软全局输入：仅有锁文件等软全局输入时回退全量；它与可解释的源码或套件一起变化时，不会单独扩大已有选择。普通 `apps/**` 被忽略，但 `apps/arceos/virtio-blk-test/**` 是显式的 AxVisor AArch64 QEMU 输入。

通用增量 Clippy 还会在 `cargo xtask clippy --since "$SINCE_REF"` 内部按软件包重新选择检查。ArceOS 的 `platforms/axplat-dyn/bin/arceos/configs/**` 不属于 workspace 软件包，具体 board 配置由上面的 CI 影响分析和注册 suite 覆盖，因此不会单独把通用 Clippy 扩大到整个 workspace；只有配置与软件包源码同时变化时，Clippy 才检查变更软件包及必要的 OS 根软件包。工具链、`.cargo/**` 和 Clippy 配置仍是硬全局输入，纯 `Cargo.lock` 变化仍按软全局规则回退全量。

## 3. 套件精确选择

`routing.route_checks()` 根据清单中的 `suite` 或可解析的单条命令识别归属。需要实体板卡的检查保持原始启动命令。

### 3.1 套件变更

仅改动套件文件时，`ci_suite.resolve_suite_selections()` 解析具体用例。只在可确认等价时收窄 QEMU 命令。多条命令共用一个检查时，保留整个检查。

### 3.2 混合变更

`changes.select()` 将套件选择与软件包影响合并。覆盖整个系统的变化优先于单个用例。夜间应用与基准路径不自动扩展日常检查，显式声明的宿主工具路径仍可命中日常任务。
