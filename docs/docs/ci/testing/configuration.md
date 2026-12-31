---
sidebar_position: 5
sidebar_label: "配置维护"
---

# CI 配置维护

检查能力放在 `.github/ci/checks/`，机器和环境能力放在 `.github/ci/runner-profiles.toml`。`ci_plan.py` 在执行前校验二者的契约，新增检查应沿用这个边界，而不是继续向工作流堆叠独立 job。

## 1. 检查清单

`load_catalog()` 读取传入的清单列表，展开 profile 后执行字段、影响范围、artifact 和 suite 注册校验。主计划使用 `MAIN_PLAN_MANIFESTS`，它在 `MAIN_MANIFESTS` 之外附加 `starry-apps.toml`、`axvisor-nightly.toml` 与共享的 `benchmarks.toml`，以便把 `tests/benchmarks/{arceos,axvisor,starry}/**` 和 AxVisor nightly suite 路径的改动路由到对应 check；这些 check 的 phase 与自动 nightly 语义不会让它们进入静态或常规测试矩阵。仅把新的 TOML 文件放进目录，不会自动进入 `MAIN_MANIFESTS`。跨 OS 的 UEFI/AxLoader 启动检查由 `boot.toml` 登记在 Workspace；原生 Starry 板测归 `starry.toml`。有意的跨 OS 机器人对照场景仍保留其联合 suite 注册。

新增用例优先使用已有 suite 注册和发现机制，不新增 CI 行。相同 runner/profile 与影响域的命令可以合并，例如 AxVisor AArch64 的多个 QEMU 组共用一次调用，按 Cargo identity 复用构建，独立准备各运行环境；ArceOS CPU/driver 套件可与相同 runner 的普通套件同一行运行。KVM/LVZ、时序特殊、物理板卡等不同条件不能强行合并。主 CI 规划器拒绝仅由 `apps/` 或 `tests/benchmarks/` 路径/包触发且没有系统目标的独立检查；应用专属检查和 benchmark host 检查归对应工作流，工具本身的回归仍属 Workspace。

新增成员时，说明现有契约与 suite 的缺口、独有失败信号、最小覆盖、资源 owner 和失败后的回滚。保留等价证据时优先复用启动：suite 建立共享 fixture，case 回滚自身资源。命名空间不能替代全局状态回滚；只有被测全局语义无法安全恢复或启动条件确实不兼容时才拆分启动。独立启动也不自动要求独立 CI 行。

用例改名或合并时核对 catalog、路径路由、定向选择器、profile 前缀、超时和实际安装入口；历史迁移记录保留原证据，不当作当前选择器。只改名不计为覆盖或用例数量的减少。

### 1.1 文件与字段

manifest 使用 `schema_version = 3`，声明 `phase`、`group` 和非空 `check` 数组。主 CI 使用 `static`、`test`，定时应用 smoke 清单使用 `starry_apps`。性能清单使用 `benchmark`，只由基准工作流读取；AxVisor 非性能 nightly 清单使用 `nightly`，只由 AxVisor Nightly 读取。文件名为 `benchmarks.toml` 的清单是自动 nightly 性能报告语义的唯一权威来源：加载它的每个 check 自动获得 `nightly_only` 与 `performance_report`，因此 check 不再声明这些布尔值；phase 为 `nightly` 的清单则让其中每个 check 自动成为 `nightly_only`。旧 schema 和未知字段会被拒绝。

清单级 `group` 是默认值，单个 check 可以用 `group` 覆盖它。ArceOS、AxVisor 与 Starry 的性能 check 因此能共用一个 `benchmarks.toml`：每个 check 标注自己的 `group`（`ArceOS`、`AxVisor` 或 `Starry Apps`），`build_benchmarks_plan()` 一次读取全部性能 check，再按 `group` 和 `runs_on` 拆成 `arceos_performance_matrix`、`axvisor_performance_matrix`、`starry_performance_matrix` 与 `starry_board_performance_matrix`；`build_starry_apps_plan()` 与 `build_axvisor_nightly_plan()` 只读取各自的非性能清单。解析后的 `group` 仍决定各 check 的性能报告 artifact 前缀（`arceos-nightly-performance`、`axvisor-nightly-performance`、`starry-apps-nightly-performance`），三个性能来源的增量共同写入同一份 Pages 历史。

| 字段 | 作用与约束 |
| --- | --- |
| `id`、`name`、`command` | 必填且非空；`id` 在整个目录载入结果中唯一，`name` 用于显示 |
| `default_runner`、`runner` | 文件默认 profile 和单项覆盖；省略时使用 `ubuntu-base` |
| `[defaults]` | 可选的清单级默认字段表，自动合入每条 `[[check]]` 并允许单项覆盖 |
| `group` | 可选的单项覆盖，覆盖清单级分组；共享 `benchmarks.toml` 用它区分 `ArceOS`、`AxVisor` 与 `Starry Apps` 的 bench case 和结果矩阵 |
| `impact_targets`、`impact_packages`、`impact_paths` | 声明平台、软件包或仓库相对路径影响；非 Workspace 的 OS 测试必须至少声明一类 |
| `pull_request_command` | PR 或同仓普通分支 push 的影响分析为非全量时，完整替换普通命令；`dev`、`main`、tag、手动运行及全量回退不使用此覆盖 |
| `fetch_depth` | 默认 `1`，可用非负深度、`full` 或 `incremental`。`incremental` 使用主 CI 的 `CI_INCREMENTAL_FETCH_DEPTH` |
| `timeout_minutes` | 整个 job 的正整数超时；默认 `360` |
| `cache_key` | 默认空；自托管行不允许非空值 |
| `upload_xtask_bin_artifact`、`download_xtask_bin_artifact` | 任务工具 producer/consumer，单项不能同时启用两者；消费行通过 `cargo` shim 与 `XTASK_BIN` 自动复用预构建二进制 |
| `xtask_bin_artifact_name` | 默认 `tg-xtask-bin`，消费者必须匹配 producer |
| `node_version` | 默认空；非空时（如 `24`）在非容器宿主上用 `actions/setup-node` 安装该 Node 版本，供命令内 npm 使用 |
| `events`、`enable_boolean_input` | 满足声明事件或启用布尔输入时选中，用于定时/手动检查 |
| `required_base_branch` | 仅匹配指向指定 base 的 PR |
| `wifi_secrets`、`apk_region` | Wi-Fi 凭据开关和 APK 区域环境值 |

`runs_on`、`environment`、owner 和 `require_kvm` 不能直接写进 check；它们来自 runner profile。这样同一种机器的约束不会在各 OS 清单中复制并逐渐分叉。

### 1.2 suite 注册

能运行某类套件的检查通过 `[[check.suite]]` 声明能力。下面是现有 ArceOS x86_64 注册的简化摘录，用于说明字段关系，不应再添加一个同名检查。

```toml
[[check]]
id = "test-arceos-x86-64-qemu"
impact_targets = ["arceos:x86_64"]
name = "QEMU x86_64 · Suites"
command = "cargo xtask arceos test qemu --arch x86_64"

[[check.suite]]
kind = "arceos-qemu"
arch = "x86_64"
```

`kind` 必须属于 `ci_suite.py` 的 `SUPPORTED_SUITE_KINDS`。QEMU 注册要求 `arch`，board 注册要求 `board`；`cases` 可以限制覆盖的 case。注册用于把套件路径映射到已有运行能力，不只是给 Actions 增加一个标签。

位于 `apps/axvisor/<组>/` 下、仅由人工发起的用例，可以在用例目录放置 `ci.toml`，内容为 `mode = "manual"`。该声明覆盖目录内的配置和用例文件。CI 优先按已有登记选择任务，只有未命中任何登记的路径才使用这项声明。手工运行仍使用原来的 AxVisor app 入口。

ArceOS 的 QEMU 性能基准使用 `arceos-benchmark-qemu` 注册。`cases` 填写相对 `tests/benchmarks/arceos` 的用例目录，`arch` 必须与目录内 `arceos-build.toml` 的 `target` 匹配。例如 `runtime-memory` 的清单命令是 `cargo xtask benchmark --os arceos --test runtime-memory`，不会加入普通 PR 的运行矩阵。

Starry 性能清单的 `command` 按行列出 `cargo xtask benchmark --os linux --test <name>` 和 `cargo xtask benchmark --os starry --test <name>`，两行测试名必须相同。两类环境仍使用单独的 `starry-app-qemu` 和 `starry-app-board` 注册。`cases` 填写相对 `tests/benchmarks/starry` 的用例目录（例如 `block-rw-bench`、`qemu/ltp-hackbench`），命中该目录的 PR 改动会路由到注册它的性能 check；每个 check 默认先在同配置和同一硬件输入上运行真实 Linux，再运行 StarryOS，不拆出新的 Linux 矩阵或 CI job。这些 check 只由基准工作流的定时或手动入口运行，PR 上解析为仅静态检查。

手工调度基准在 `tests/benchmarks/arceos/scheduler-latency-bench/ci.toml` 中声明 `mode = "manual"`，变更仍触发宿主检查。AxVisor 的 `ktest-board` 可通过 `cases` 补充配置所在的用例根目录，路径相对仓库根目录。这样即使 PMU 配置在子目录内，修改同一基准下的宿主或客户机源码也能定位到所属检查。

ArceOS 的板卡基准是 `tests/benchmarks/arceos` 下的实际应用，使用单独的 `arceos-app-board` 注册；常规清单入口为 `cargo xtask benchmark --os arceos --test component-load` 和 `cargo xtask benchmark --os arceos --test component-call`。它们是真实板测微基准而不是 `ktest`，因此保留原板卡执行器与 `run.sh` 底层诊断能力。`cases` 填写相对 `tests/benchmarks/arceos` 的应用路径（例如 `component-bench`、`component-bench/board-orangepi-5-plus.toml`），既可以是目录也可以是单个配置或脚本文件，每条都必须已经存在。路由按最深命中路径决定：共享的应用目录选中所有声明它的基准 check，模式专属的板卡或构建配置只选中加载它的那一条 check。命中 `tests/benchmarks/arceos/component-bench` 的 PR 改动会保留在 CI 影响面统计中并进入套件路由；这些 check 同样只在基准工作流的定时或手动入口运行。

### 1.3 增加检查

维护时先确认原始测试入口存在且具有确定的成功、失败含义，再修改 CI。推荐按下面的顺序核对执行链路。

1. 在对应 OS 或组件测试入口证明目标行为，确认命令能通过 `cargo xtask` 被发现和执行。
2. 选择已有 profile；只有机器能力确实不同才新增 profile。
3. 在所属 manifest 添加唯一 `id`、显示名称、命令及影响范围；需要精确 suite 路由时同步注册 `check.suite`。
4. 核对 artifact、缓存、超时和凭据。主 CI 必须恰好有一个静态阶段的任务工具 producer，不能让新消费者引用不存在的 artifact。
5. 修改路由逻辑时补充必要的能力回归，并使用 uv 自动发现运行 `tools/ci` 下的 CI 配置测试；不要为新增 case 添加固定名称或数量断言。

检查数量不是覆盖完整性的证明。一个新 case 即使能在本地运行，没有对应 CI suite 注册时仍可能在精确规划阶段失败；反过来，注册一个名称也不能代替真实测试入口。

工作流只负责调用统一的 planner、矩阵执行器和结果汇总 action。新增检查优先进入 manifest，只有新增了不同的依赖、凭据、资源队列或失败门禁语义时才扩展 workflow job。复用逻辑不能绕过自托管 runner 的 owner、KVM、board resource group 和空 `cache_key` 约束。

## 2. runner 与环境

`ci_runner_profiles.py` 的 `load_runner_profiles()` 校验 profile，`ci_plan.py` 的 `_is_enabled()` 和 `_normalize_check()` 分别决定是否启用检查及其最终环境。它们处理当前执行仓库的配置，不把主仓 job 转发到 fork。

### 2.1 profile 选择

七种 profile 的标签、环境、任务分配和实机核查方法统一列在[执行环境](runners.md)。新增配置时优先复用已有 profile，不根据一次 job 的显示名称推断机器型号或容量。

`self_hosted_owner` 配合 `fallback_environment` 表示其他 owner 可以转到自己的托管环境；`required_owner` 则表示不匹配时不启用检查。新增 profile 时必须明确选择这两种语义，不能把板卡或 KVM 检查无条件转到普通托管环境。

来源门禁与 owner 路由是两层不同判断：主仓先拒绝跨仓 PR；允许运行的仓库再按自己的 owner 选择 profile。不能把 PR 的源 owner 冒充工作流 owner，也不能把 GitHub-hosted 等同于 fork 自己的资源。

### 2.2 缓存约束

自托管 `cache_key` 必须为空，planner 会拒绝非空值。这保留持久化 runner 的现有工具链和 Cargo 状态，不能为了加速而直接复制托管行的缓存设置。

托管行只有显式非空键才启用 `Swatinem/rust-cache`。`save_cache` 决定是否保存，不决定是否尝试恢复；主 CI 允许 `main`、`dev` 的 push 保存，Starry Apps 则只在定时事件允许保存。任务工具 artifact 的生产与恢复规则见[矩阵执行](execution.md)。
