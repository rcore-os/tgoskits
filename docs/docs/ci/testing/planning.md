---
sidebar_position: 2
sidebar_label: "检查规划"
---

# 检查规划

`tools/ci/ci_impact.py` 回答“改动影响哪些能力”，`ci_suite.py` 回答“具体套件对应哪些运行入口”，`ci_plan.py` 再把这两类结果与检查清单组合成矩阵。`PlanContext.uses_change_verification` 让 PR 与同仓普通分支 push 共用影响分析；同一 head 的 PR 事件复用 push 时，由 push 真正执行这份增量矩阵。`dev`、`main` 的 push、tag 和手动运行保留完整矩阵。

规划器测试验证能力规则和失败边界，不复制当前 manifest 中的 case 名称、数量或命令参数。新增普通系统用例只更新目录或所属套件声明；通用测试通过临时 manifest 和等价类路径验证发现、选择、去重及缺失注册时的失败。

## 1. 基线与输入

工作流的 `Resolve incremental base revision` 产生 `since_ref`。规划器用它决定 PR 或同仓普通分支 push 的检查矩阵，Std 和 Clippy 再按各自的规则选择软件包。

### 1.1 基线解析

`ci.yml` 按事件选择基线。读取日志时应保留这一个具体引用，不能用排障时已经移动的 `origin/dev` 代替原始基线。

| 情况 | `since_ref` 来源 |
| --- | --- |
| PR | 事件中的 `pull_request.base.sha` |
| 同仓普通分支 push，存在精确匹配的 open PR | `ci_push_base.select_base()` 确定唯一的 `base.sha`，再取它与本次 push 的共同祖先 |
| 同仓普通分支 push，已确认查询结果没有 open PR | GitHub compare API 返回的默认分支 fork point；必须在当前检出中验证为 HEAD 的祖先 |
| 同仓普通分支 push，元数据不匹配、含糊、查询失败或 fork point 不可验证 | 空基线，回退完整矩阵和全量命令 |
| 其他 push 且 `before` 非空、非全零 | 事件中的 `before` SHA；不用于普通分支的完整 topic 范围 |
| 手动运行且指定有效的 `since_sha` 字符串 | 用户输入 |
| 非普通分支 push 的其他事件，未提供上述有效基线且存在父提交 | `HEAD^` |
| 无可用父提交 | 空基线，增量检查回退到全量 |

普通分支指 `refs/heads/*` 中除 `dev`、`main` 外的分支。`ci_push_base.select_base()` 读取分页 PR 元数据，要求 head 与 base 仓库均为当前仓库、head 分支及 SHA 与本次 push 一致，并且匹配记录只指向一个有效的 base SHA。只有成功查询且全部页面为空时，工作流才尝试默认分支的 fork point；陈旧、含糊或无法解析的 PR 元数据不能证明这个默认目标。普通分支始终验证整个 topic，不能退化为只看 `before` 或最后一个提交。

当 PR 的目标分支向前推进时，新的 `base.sha` 可能不在普通分支的浅检出中。`ci_resolve_since.sh` 先用 `git merge-base --is-ancestor` 判断该提交是否已在 HEAD 的历史中，命中时直接使用。否则，规划任务用精确的 `base.sha` 和 `head.sha` 调用 GitHub Compare API，只把本地能验证为 HEAD 祖先的共同祖先传给下游。这样各任务无需单独拉取目标分支。查询失败或共同祖先超出浅检出范围时，输出空基线并执行全量检查。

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

只要任意架构触达 ArceOS 的 `arceos-test-suit`、Starry 的 `starry` 或 AxVisor 的 `axvisor`，该 OS 就进入 `affected_oses`。`_matches_impact()` 随后保留该 OS 的全部可用注册检查，包括其他架构、KVM 和板卡，不只保留最初命中的架构。

独立 axtest 软件包还通过 `_affected_axtest_runs_in_arceos_ci()` 补充其声明架构的 ArceOS 测试目标。AxLoader 等专项检查通过 `impact_packages` 选择；不应把所有跨平台组件都硬编码成某一个 OS 的路径规则。

### 2.3 配置与保守回退

`_known_input_selections()` 识别具名 QEMU、board 配置。能精确定位的平台只选择对应检查；已知属于某个 OS、却没有匹配注册的输入由 `_resolve_input_fallbacks()` 扩大到该 OS 的覆盖范围。

`Cargo.toml`、工具链、`.cargo`、CI 配置、planner、`xtask` 和 `tools/axbuild` 等全局输入会触发完整矩阵。未知源码、依赖信息缺失或分析异常也回退完整矩阵，而不是默默缩小范围。

`Cargo.lock` 是 `SOFT_GLOBAL_PATHS` 中的软全局输入：仅有锁文件等软全局输入时回退全量；它与可解释的源码或套件一起变化时，不会单独扩大已有选择。普通 `apps/**` 被忽略，但 `apps/arceos/virtio-blk-test/**` 是显式的 AxVisor AArch64 QEMU 输入。

通用增量 Clippy 还会在 `cargo xtask clippy --since "$SINCE_REF"` 内部按软件包重新选择检查。ArceOS 的 `platforms/axplat-dyn/bin/arceos/configs/**` 不属于 workspace 软件包，具体 board 配置由上面的 CI 影响分析和注册 suite 覆盖，因此不会单独把通用 Clippy 扩大到整个 workspace；只有配置与软件包源码同时变化时，Clippy 才检查变更软件包及必要的 OS 根软件包。工具链、`.cargo/**` 和 Clippy 配置仍是硬全局输入，纯 `Cargo.lock` 变化仍按软全局规则回退全量。

## 3. 系统检查按资源调度

Python 只选择目标和资源组，不遍历用例或拼接 case 列表。`[[check.suite]]` 绑定 OS、环境、架构或板型、资源及层级。`ci_plan.py` 用它生成 `cargo xtask test qemu --os … --arch … --resource …` 或 `test board`。同一检查的多个资源组依次执行，最后汇总失败。

- 只有变更可归入同一系统且文件仍存在时，才向相关任务传入已验证的 `--since` 基线。Rust 先验证目标，再按实际输入筛选。共享文件、删除、未知消费者或缺少基线会扩大执行范围，不按路径猜测子用例。
- `cargo xtask test check` 从输入和路由两端检查，发现无主、重复、缺失输入或空路由时失败。仅真正没有受影响记录才报告无影响，错误选择器不会得到绿色结果。
- `main`、`nightly`、`manual` 分开。高成本或依赖专用设备的检查不因普通目录变动转入主套件。应用和性能沿用各自的入口与路由。

参见[配置维护](configuration.md)与[套件接入](../../build/test_infra.md)。

CI 配置回归统一使用仓库的 uv 环境：

```bash
uv run --python 3.13 --no-project python3 tools/ci/check_ci_routing.py
uv run --python 3.13 --no-project python3 -m unittest discover \
  -s tools/ci -p 'test_ci_*.py'
```

测试入口按文件自动发现，新增 `test_ci_*.py` 不需要再修改 workflow。真实 QEMU、板卡和 benchmark 参数由各自 `cargo xtask` 入口与配置负责，planner 测试只检查选择和装配契约。
