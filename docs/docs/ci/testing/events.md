---
sidebar_position: 1
sidebar_label: "事件与调度"
---

# CI 事件与调度

`.github/workflows/ci.yml` 将是否触发工作流、是否分配 runner、是否生成矩阵分成三道判断。触发了一条 Actions 记录，并不意味着它会 checkout 代码或运行测试。

## 1. 仓库事件

`on` 先按事件和路径过滤。主 CI 对同仓和跨仓拉取请求都执行规划，只有同仓请求会尝试复用推送检查。

### 1.1 触发过滤

主 CI 的事件行为由当前 `ci.yml` 声明决定。表中的“完整矩阵”指经过 owner、事件等配置约束后可用的完整检查集，不保证每个命令内部也执行全量检查。

| 事件 | 路径规则 | 后续行为 |
| --- | --- | --- |
| `push` | 排除 Markdown、RST、AsciiDoc 及配置列出的文档目录 | 普通分支按完整 topic 差异规划；`dev`、`main` 和 tag 保留完整矩阵，基线不可验证时也回退全量 |
| 同仓 `pull_request` | 只包含声明的源码、配置和测试路径，最后排除 Markdown | 先尝试复用同 SHA push，无法复用时按 PR diff 规划 |
| 跨仓 `pull_request` | 与同仓拉取请求一致 | 直接按拉取请求差异规划，不查询主仓同名分支的推送 |
| `workflow_dispatch` | 不受 push/PR 路径过滤限制 | 允许指定 `since_sha`，矩阵仍为完整选择 |

PR 路径是允许列表，不等价于“所有非文档文件”。例如仅修改 Markdown 不会触发主 CI，但显式手动运行仍可执行。发布工作流和 `release-plz.toml` 的改动纳入 CI 配置回归。面向 `main` 的[发布预检](../publishing/releases.md)独立运行，不受这份路径清单或推送去重影响。命令级增量范围与矩阵选择的区别见[检查规划](planning.md)。

### 1.2 跨仓拉取请求的执行归属

主仓的 `plan_ci` 负责规划跨仓拉取请求的检查。来源仓库自己的推送检查独立运行，两者不共享并发组。

`reusable-check-matrix.yml` 的 `runs-on` 默认将跨仓任务分配到 `ubuntu-latest`。在 `rcore-os/tgoskits` 中，来源仓库明确、允许跨仓运行、同时带有 `self-hosted` 和 `board` 标签且不需要无线网络密钥的矩阵项可以使用指定板卡运行器。

### 1.3 信任边界

来源条件描述正常工作流的资源归属，不是 PR 无法篡改的组织权限边界。攻击者仍可能修改工作流本身，管理员需要在 runner group 中限制仓库及可信工作流访问；不能仅凭仓库内条件宣称持久化 runner 已完全隔离。

当前实现没有“批准某个 fork SHA 后在主仓运行硬件测试”的流程，也不把 fork CI 状态自动聚合成主仓必需检查。主仓 skipped 与 fork success 必须分别核实，维护者也不应为了绕过限制把未审查提交直接复制到主仓分支。

## 2. 同一提交去重

`Route duplicate events` 将同仓分支的 push run 作为该 head SHA 的首选验证。它按工作流、分支和 SHA 查询，不会仅凭分支名或最近一条成功记录跳过 PR。

### 2.1 复用条件

修改 PR 目标分支时直接重新规划，不复用旧 push。其他 PR 事件有时早于对应 push 记录可见，因此去重步骤最多查询十轮，尚未找到记录时在轮次之间短暂等待。找到候选后，再查询其当前状态，避免直接使用列表中的旧状态。

| push 状态或查询结果 | PR 的处理 |
| --- | --- |
| `queued` 或 `in_progress`，且未取消 | 认为 push 已承担验证，设置 `should_run=false` |
| `completed`，存在实际执行的测试任务，排除规划、配置、镜像、`Verify Jenkins plan` 和已取消或跳过的任务 | 复用这条 run；其结论可以是成功或失败 |
| 已取消，或 completed 但只有规划/跳过记录 | 不复用，PR 自己规划 |
| 查询失败、没有匹配记录、其他不满足条件的状态 | 不推断已有覆盖，保留 PR 检查 |

查询失败时保留检查，是对“是否已有验证”的保守处理，不会绕过前面的跨仓来源门禁。失败的 push 仍可能被复用，因为去重判断的是谁承担验证；失败结论仍应从原 push run 读取。

### 2.2 资源效果

`should_run=false` 后，配置校验、checkout 和矩阵规划步骤不执行，下游 caller 也不会生成测试 job。已有的 `Plan CI` runner 仍会完成清理步骤，因此这是节省重复矩阵，不是承诺同仓 PR 完全零 runner 开销。

PR 不会为了去重取消当前 SHA 的 push，避免把正常验证显示成 cancelled。`test_ci_routing.py` 的 `DuplicateEventRoutingTests` 覆盖 API 查询失败、Plan-only push、被取消的 push 和同 SHA 实际矩阵存在等边界。

## 3. 队列与取消

`ci.yml` 顶层的 `concurrency` 决定哪些工作流需要排队或相互替换。矩阵的 `max-parallel` 限制单次运行的并行任务数，运行器的标签和可用容量决定任务何时开始。

### 3.1 主分支保留规则

`github.ref` 为 `refs/heads/main` 或 `refs/heads/dev` 时，推送和手动运行沿用各分支原有的并发组。两个分支分别使用 `queue: max` 排队，关闭 `cancel-in-progress`。同一分支的新提交不会主动取消旧提交。

### 3.2 拉取请求和普通分支

其他运行按工作流、事件和完整引用分组。同仓和跨仓拉取请求的 `github.ref` 都包含拉取请求编号，例如 `refs/pull/123/merge`。即使目标分支是 `dev`，该请求也有自己的并发组。普通分支上的推送和手动运行属于不同组。

当新事件通过路径过滤并进入调度时，`queue: single` 只保留同组最新的待执行项，`cancel-in-progress: true` 取消同组正在运行的旧任务。GitHub 在分配规划任务的运行器之前处理并发，`plan_ci` 只需读取推送检查状态，无需申请取消权限。
