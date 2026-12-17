---
sidebar_position: 2
sidebar_label: "检查规划"
---

# 检查规划

`scripts/test/ci_impact.py` 回答“改动影响哪些能力”，`ci_suite.py` 回答“具体套件对应哪些运行入口”，`ci_plan.py` 再把这两类结果与检查清单组合成矩阵。`PlanContext.uses_change_verification` 让 PR 与同仓普通分支 push 共用影响分析；同一 head 的 PR 事件复用 push 时，由 push 真正执行这份增量矩阵。`dev`、`main` 的 push、tag 和手动运行保留完整矩阵。

规划器测试验证能力规则和失败边界，不复制当前 manifest 中的 case 名称、数量或命令参数。新增 suite case 应只更新运行目录和对应 `[[check.suite]]` 注册；通用测试通过临时 manifest 和等价类路径验证发现、选择、去重及缺失注册时的失败。

## 1. 基线与输入

工作流的 `Resolve incremental base revision` 产生 `since_ref`。规划器用它决定 PR 或同仓普通分支 push 的检查矩阵，Std 和 Clippy 再按各自的规则选择软件包。

### 1.1 基线解析

`ci.yml` 按事件选择基线。读取日志时应保留这一个具体引用，不能用排障时已经移动的 `origin/dev` 代替原始基线。

| 情况 | `since_ref` 来源 |
| --- | --- |
| PR | 事件中的 `pull_request.base.sha` |
| 同仓普通分支 push，存在精确匹配的 open PR | `ci_push_base.select_base()` 验证当前仓库、分支和 head SHA 后，取得唯一可确定的 `base.sha` |
| 同仓普通分支 push，已确认查询结果没有 open PR | GitHub compare API 返回的默认分支 fork point；必须在当前检出中验证为 HEAD 的祖先 |
| 同仓普通分支 push，元数据不匹配、含糊、查询失败或 fork point 不可验证 | 空基线，回退完整矩阵和全量命令 |
| 其他 push 且 `before` 非空、非全零 | 事件中的 `before` SHA；不用于普通分支的完整 topic 范围 |
| 手动运行且指定有效的 `since_sha` 字符串 | 用户输入 |
| 非普通分支 push 的其他事件，未提供上述有效基线且存在父提交 | `HEAD^` |
| 无可用父提交 | 空基线，增量检查回退到全量 |

普通分支指 `refs/heads/*` 中除 `dev`、`main` 外的分支。`ci_push_base.select_base()` 读取分页 PR 元数据，要求 head 与 base 仓库均为当前仓库、head 分支及 SHA 与本次 push 一致，并且匹配记录只指向一个有效的 base SHA。只有成功查询且全部页面为空时，工作流才尝试默认分支的 fork point；陈旧、含糊或无法解析的 PR 元数据不能证明这个默认目标。普通分支始终验证整个 topic，不能退化为只看 `before` 或最后一个提交。

`CI_INCREMENTAL_FETCH_DEPTH` 统一设置规划 job、Std 和 Clippy 的浅检出深度，当前为 50 层。基线解析不会补抓历史。缺少基线或共同祖先时，`analyze_pull_request()` 保留完整矩阵；`cargo xtask clippy --since "$SINCE_REF" --fallback-full` 与 `cargo xtask test --since "$SINCE_REF" --fallback-full` 也会记录不可验证的原因并回退到相应全量检查。

### 1.2 两种增量范围

`changed_paths_since()` 使用 `git diff --name-only --no-renames -z "${since_ref}...HEAD"` 取得 PR 或普通分支的完整 topic 变更，按三点 diff 计算，而不是只看最后一个提交。

矩阵选择与命令内选包是两层判断。PR 或普通分支的影响分析为非全量时，`_incremental_command_override()` 使用 manifest 的 `pull_request_command` 完整替换 `command`；`workspace.toml` 因此直接调用 `cargo xtask test --since "$SINCE_REF" --fallback-full`。若分析触发全量回退，或者事件为 `dev`、`main` 的 push、tag、手动运行，则不使用该覆盖，Std 执行完整白名单（`cargo xtask test`）。Clippy 在基线可验证时仍按 `--since` 选包。`task-switch`、`qperf` 和 `linux-perf` 拆分为 `workspace.toml` 中按 `impact_paths` 门控的独立检查。

## 2. 软件包影响

`CiImpact` 保存事实和选择依据，后续 `render_summary()` 将其输出到 Actions summary。排查多跑或漏跑时，应从这些字段推导矩阵，而不是从显示名称反推影响关系。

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

只要任意架构触达 ArceOS 的 `arceos-test-suit`、Starry 的 `starryos` 或 AxVisor 的 `axvisor`，该 OS 就进入 `affected_oses`。`_matches_impact()` 随后保留该 OS 的全部可用注册检查，包括其他架构、KVM 和板卡，不只保留最初命中的架构。

独立 axtest 软件包还通过 `_affected_axtest_runs_in_arceos_ci()` 补充其声明架构的 ArceOS 测试目标。AxLoader 等专项检查通过 `impact_packages` 选择；不应把所有跨平台组件都硬编码成某一个 OS 的路径规则。

### 2.3 配置与保守回退

`_known_input_selections()` 识别具名 QEMU、board 配置。能精确定位的平台只选择对应检查；已知属于某个 OS、却没有匹配注册的输入由 `_resolve_input_fallbacks()` 扩大到该 OS 的覆盖范围。

`Cargo.toml`、工具链、`.cargo`、CI 配置、planner、`xtask` 和 `scripts/axbuild` 等全局输入会触发完整矩阵。未知源码、依赖信息缺失或分析异常也回退完整矩阵，而不是默默缩小范围。

`Cargo.lock` 是 `SOFT_GLOBAL_PATHS` 中的软全局输入：仅有锁文件等软全局输入时回退全量；它与可解释的源码或套件一起变化时，不会单独扩大已有选择。普通 `apps/**` 被忽略，但 `apps/arceos/virtio-blk-test/**` 是显式的 AxVisor AArch64 QEMU 输入。

通用增量 Clippy 还会在 `cargo xtask clippy --since "$SINCE_REF"` 内部按软件包重新选择检查。ArceOS 的 `os/arceos/configs/**` 不属于 workspace 软件包，具体 board 配置由上面的 CI 影响分析和注册 suite 覆盖，因此不会单独把通用 Clippy 扩大到整个 workspace；只有配置与软件包源码同时变化时，Clippy 才检查变更软件包及必要的 OS 根软件包。工具链、`.cargo/**` 和 Clippy 配置仍是硬全局输入，纯 `Cargo.lock` 变化仍按软全局规则回退全量。

## 3. 套件精确选择

纯 `test-suit/**` 变更使用与普通软件包传播不同的路径。`resolve_suite_selections()` 将实际目录、配置和构建包装文件映射成 `SuiteSelection`，而不是直接把修改文件的父目录拼成命令。

### 3.1 模板和运行行

`SuiteSelection` 关联 `template_id`、`row_id`、显示名称、命令和来源路径。模板来自检查清单中的 `[[check.suite]]`，其中 QEMU 声明架构，board 声明板卡，可用 `cases` 限制模板覆盖的用例。同一注册中的 `paths` 声明外部套件根或架构专属路径：命中后跳过 runtime discovery，选择所属检查的完整命令；多个注册同时命中时由最深路径前缀决定归属。

```mermaid
flowchart LR
    paths[变更的套件路径] --> discover[定位 case 和最近的 build wrapper]
    discover --> registry{是否有匹配的 suite 注册?}
    registry -->|否| error[PlanError：明确失败]
    registry -->|是| selection[SuiteSelection]
    selection --> normalize[继承模板环境，替换为精确命令]
    normalize --> matrix[稳定去重后写入 OS 矩阵]
```

缺少 CI 模板或所需模板在当前上下文不可用，会使规划失败，不能把它解释为该测试已通过或可无声跳过。fork 向主仓提 PR 则更早被来源门禁阻止，不进入这条路径。

### 3.2 exclusive 模式

有效影响输入全部是套件路径时，`CiImpact.exclusive` 为真。`_build_main_plan()` 不加入 Workspace 和普通 OS 聚合检查，只执行已注册的精确用例和外部完整检查并集。

`_normalize_suite_selection()` 对普通精确用例关闭 artifact 上传和下载，并保留精确的 `cargo xtask` 命令，因此不依赖本次没有执行的 sync-lint producer。通过 `[[check.suite]] paths` 选中的外部套件保留所属检查的完整命令、环境和 artifact 契约；如果任一选中行需要下载 `tg-xtask`，`_plan_artifact_producers()` 只补入对应 artifact 的静态 producer，缺少可用 producer 时规划失败。显示名称按平台、架构或板卡、case 区分，例如 `ArceOS / QEMU riscv64 · rust/task-ipi`。

多个 suite 变更取稳定去重并集；共享 build wrapper 的变更展开到其覆盖的已注册用例。Starry 分组系统测试的子目录可以映射到 `qemu/<subcase>` selector，并分别选择拥有配置和注册的架构。

### 3.3 混合变更

suite 与普通软件包同时变化时，不自动进入 exclusive。若软件包影响已经扩大到整个 OS，`_plan_suite_rows()` 不再为这个 OS 重复生成精确行；其他 OS 的独立 suite 仍可精确追加。外部路径选中的完整检查如果已经由普通影响分析选中，会跳过重复整行；同一检查的精确 case 行仍会保留，因为它执行不同的 case 级命令。

可以用以下典型输入理解选择结果。实际是否在主仓运行，仍先受[事件来源与去重](events.md)控制。

| 变更示例 | 选择结果 |
| --- | --- |
| 共享组件通过反向依赖影响 Starry | Starry 全部可用注册检查，加公共检查 |
| 仅修改已注册的 ArceOS task-ipi 用例 | exclusive 精确行，不运行普通 Preflight |
| 仅修改 Starry 的一个具名板卡配置 | 对应板卡检查，加公共检查 |
| suite 与同一 OS 的核心软件包一起改动 | 以 OS 范围检查为主，不再重复精确 suite 行 |
| 外部 `paths` 根目录与选中同一检查的 OS 输入一起改动 | 只保留普通完整检查行，跳过重复的外部整行 |
| 仅修改 `Cargo.lock` | 完整矩阵 |
| 修改 `ci_plan.py` 或检查清单 | 完整矩阵并运行 CI 配置回归 |

Actions summary 同时列出选中与未选中的检查、平台输入和回退原因。看到额外架构被选中时，应先确认是否命中了 OS 级传播，而不是立即收窄测试。

CI 配置回归统一使用仓库的 uv 环境：

```bash
uv run --python 3.13 --no-project python3 scripts/test/check_ci_routing.py
uv run --python 3.13 --no-project python3 -m unittest discover \
  -s scripts/test -p 'test_ci_*.py'
```

测试入口按文件自动发现，新增 `test_ci_*.py` 不需要再修改 workflow。真实 QEMU、板卡和 benchmark 参数由各自 `cargo xtask` 入口与配置负责，planner 测试只检查选择和装配契约。
