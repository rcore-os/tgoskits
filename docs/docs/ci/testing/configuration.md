---
sidebar_position: 5
sidebar_label: "配置维护"
---

# CI 配置维护

检查能力放在 `.github/ci/checks/`，机器和环境能力放在 `.github/ci/runner-profiles.toml`。`ci_plan.py` 在执行前校验二者的契约，新增检查应沿用这个边界，而不是继续向工作流堆叠独立 job。

## 1. 检查清单

`load_catalog()` 读取传入的清单列表，展开 profile 后执行字段、影响范围、artifact 和 suite 注册校验。主计划使用 `MAIN_PLAN_MANIFESTS`，它在 `MAIN_MANIFESTS` 之外附加 `starry-apps.toml`、`axvisor-nightly.toml` 与共享的 `benchmarks.toml`，以便把 `benchmarks/{axvisor,starry}/**` 和 AxVisor nightly suite 路径的改动路由到对应 check；这些 check 的 phase 与自动 nightly 语义不会让它们进入静态或常规测试矩阵。仅把新的 TOML 文件放进目录，不会自动进入 `MAIN_MANIFESTS`。

### 1.1 文件与字段

manifest 使用 `schema_version = 3`，声明 `phase`、`group` 和非空 `check` 数组。主 CI 使用 `static`、`test`，定时应用 smoke 清单使用 `starry_apps`。性能清单使用 `benchmark`，只由基准工作流读取；AxVisor 非性能 nightly 清单使用 `nightly`，只由 AxVisor Nightly 读取。文件名为 `benchmarks.toml` 的清单是自动 nightly 性能报告语义的唯一权威来源：加载它的每个 check 自动获得 `nightly_only` 与 `performance_report`，因此 check 不再声明这些布尔值；phase 为 `nightly` 的清单则让其中每个 check 自动成为 `nightly_only`。旧 schema 和未知字段会被拒绝。

清单级 `group` 是默认值，单个 check 可以用 `group` 覆盖它。AxVisor 与 Starry 的性能 check 因此能共用一个 `benchmarks.toml`：每个 check 标注自己的 `group`（`AxVisor` 或 `Starry Apps`），`build_benchmarks_plan()` 一次读取全部性能 check，再按 `group` 和 `runs_on` 拆成 `axvisor_performance_matrix`、`starry_performance_matrix` 与 `starry_board_performance_matrix`；`build_starry_apps_plan()` 与 `build_axvisor_nightly_plan()` 只读取各自的非性能清单。解析后的 `group` 仍决定各 check 的性能报告 artifact 前缀（`axvisor-nightly-performance`、`starry-apps-nightly-performance`），所以报告与历史记录的分组不变。

| 字段 | 作用与约束 |
| --- | --- |
| `id`、`name`、`command` | 必填且非空；`id` 在整个目录载入结果中唯一，`name` 用于显示 |
| `default_runner`、`runner` | 文件默认 profile 和单项覆盖；省略时使用 `ubuntu-base` |
| `group` | 可选的单项覆盖，覆盖清单级分组；共享 `benchmarks.toml` 用它区分 `AxVisor` 与 `Starry Apps` 的 bench case 和结果矩阵 |
| `impact_targets`、`impact_packages` | 声明平台或软件包影响；非 Workspace 的 OS 测试必须至少声明一类 |
| `pull_request_command` | PR 或同仓普通分支 push 的影响分析为非全量时，完整替换普通命令；`dev`、`main`、tag、手动运行及全量回退不使用此覆盖 |
| `suite_paths` | 可选的非空字符串数组，元素为规范化的仓库相对路径前缀；声明该检查拥有的自定义测试目录，纯目录变更也会路由到该检查。用于无法被常规 suite discovery 识别的目录，不替代 `[[check.suite]]` |
| `fetch_depth` | 默认 `1`，可用非负深度、`full` 或 `incremental`。`incremental` 使用主 CI 的 `CI_INCREMENTAL_FETCH_DEPTH` |
| `timeout_minutes` | 整个 job 的正整数超时；默认 `360` |
| `cache_key` | 默认空；自托管行不允许非空值 |
| `upload_xtask_bin_artifact`、`download_xtask_bin_artifact` | 任务工具 producer/consumer，单项不能同时启用两者 |
| `xtask_bin_artifact_name` | 默认 `tg-xtask-bin`，消费者必须匹配 producer |
| `container_preflight` | `none`、`qemu-user` 或 `full`，省略时按环境推导 |
| `node_version` | 默认空；非空时（如 `24`）矩阵在执行命令前用官方 `actions/setup-node` 安装该 Node 版本，供命令内 npm 使用 |
| `requires_mkimage` | 布尔值，默认 `false`；为 `true` 时预检必须让 `mkimage` 和 `dtc` 可用（分别由 `u-boot-tools` 与 `device-tree-compiler` 提供） |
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

无法由 `qemu-<arch>.toml`、`board-<board>.toml` 或 build wrapper 发现的用例，在检查上声明 `suite_paths`。每项可以是目录或文件。多个检查可共同声明共享目录，同时分别声明各自的架构配置文件：

```toml
[[check]]
id = "test-starry-example"
name = "Starry example"
impact_targets = ["starry:aarch64"]
suite_paths = ["test-suit/starryos/example/shared", "test-suit/starryos/example/arm64.config"]
command = "bash test-suit/starryos/example/shared/ci.sh aarch64"
```

`suite_paths` 只接受规范化的仓库相对路径（拒绝绝对路径、非 POSIX 形式和 `..`）。命中路径的变更直接选中该检查，不再进入 `[[check.suite]]` 的 case discovery，因此自定义目录不需要额外注册 runtime case；生成的整条检查行使用检查的完整 `command`，但在 PR 或同仓普通分支的增量分析中，`pull_request_command` 覆盖仍会替换它。同一前缀下的多个变更文件按 `(template_id, leaf_name, command)` 去重为一行；普通影响分析已经选中同一检查时，该整行跳过。属于已受影响 OS 的 `suite_paths` 路径由 OS 级选择覆盖，不再单独展开。它不替代 `[[check.suite]]`：后者把已发现的 QEMU 或板卡 case 映射到运行能力，并允许 planner 生成 case 级命令。

Starry 的性能应用通过 `cargo xtask starry app ...` 运行，使用单独的 `starry-app-qemu` 和 `starry-app-board` 注册。此时 `cases` 填写相对 `benchmarks/starry` 的用例目录（例如 `block-rw-bench`、`qemu/ltp-hackbench`），命中该目录的 PR 改动会路由到注册它的性能 check；这些 check 只由基准工作流的定时或手动入口运行，PR 上解析为仅静态检查。

### 1.3 增加检查

维护时先确认原始测试入口存在且具有确定的成功、失败含义，再修改 CI。推荐按下面的顺序核对执行链路。

1. 在对应 OS 或组件测试入口证明目标行为，确认命令能通过 `cargo xtask` 被发现和执行。
2. 选择已有 profile；只有机器能力确实不同才新增 profile。
3. 在所属 manifest 添加唯一 `id`、显示名称、命令及影响范围；需要精确 suite 路由时同步注册 `check.suite`，自定义目录无法被常规发现时改为声明 `suite_paths`。
4. 核对 artifact、缓存、超时和凭据。主 CI 必须恰好有一个静态阶段的任务工具 producer，不能让新消费者引用不存在的 artifact。
5. 修改路由逻辑时补充必要的能力回归，并使用 uv 自动发现运行 `scripts/test` 下的 CI 配置测试；不要为新增 case 添加固定名称或数量断言。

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
