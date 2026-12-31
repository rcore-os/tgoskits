## 当前提交持续集成前置门禁

本节只适用于受理后继续常规审查的在线拉取请求；离线基准模式保持原约定。先解析当前精确 `headRefOid` 或 `head.sha`，再用最少的变更路径和拉取请求声明判断哪些检查与本拉取请求相关。任何详细代码审查、领域规范加载、任务清单、工作树、应用运行或拉取请求写操作都必须等待本门禁完成。

优先查询 `statusCheckRollup`、检查套件和检查运行；传统提交状态接口也必须绑定同一提交散列值。不能单独用 `GET /repos/<owner>/<repo>/commits/<sha>/status` 判断 GitHub 持续集成状态，因为它可能显示 `pending` 且 `statuses` 为空，而对应的持续集成任务已经结束。

```bash
gh pr checks <pr> --repo <owner>/<repo> --watch=false
gh api --paginate "repos/<owner>/<repo>/commits/<head-sha>/check-runs?per_page=100"
gh api --paginate "repos/<owner>/<repo>/actions/runs?head_sha=<head-sha>&per_page=100"
gh api --paginate "repos/<owner>/<repo>/actions/runs/<run-id>/jobs?per_page=100"
```

前置门禁只判断当前提交的相关持续集成是否仍在执行或等待。区分运行状态 `status` 与结束结论 `conclusion`。核对当前有效的工作流运行、检查和任务，包括接管验证的同提交运行及最新重跑。不要把历史尝试、空状态列表或没有匹配的工作流当作仍在运行。

- 有相关运行、检查或任务尚未结束（如 `queued`、`pending`、`waiting`、`requested`、`in_progress`），即使其他项已跳过或失败，也以 `CI_DEFERRED` 暂缓。工作流尚未结束时不能仅看已创建的任务。
- 没有未结束的相关项就进入详细审查。`completed` 且 `skipped` 是终态，跳过数量不限。失败、取消、超时、未触发或证据不全也不提前结束审查。查询异常时先交叉核实，仍无法确认的列入待查项。

仅在 `CI_DEFERRED` 时停止。不得等待或轮询到结束，不得完整审查、创建工作树、运行应用、创建拉取请求专属清单、解决讨论、提交评论或审查、创建或更新议题、修复冲突或更改审查人；只向用户报告拉取请求、当前提交散列值、未结束检查名和状态。无关发布任务或按变更范围明确不适用的任务不触发暂缓，但必须记录不相关理由。

## 继续审查与覆盖判定

进入审查后建立持续集成覆盖台账。先按受影响的行为和原有独特失败信号确定必需覆盖，再把检查、任务、步骤、声明的套件和实际执行命令映射到这些要求；文件发生修改或套件出现在计划元数据中，本身不表示对应命令必须单独执行。每项台账记录当前提交散列值、检查与任务名、结论、实际命令、架构或配置、用例或二进制、关键日志、可观察后置条件，以及未执行项目的原因和是否有替代覆盖。只有 `success` 且工作流定义与日志证明当前精确提交实际执行了目标行为、成功标记真实出现、失败能传播到任务结论时，才接受为覆盖。替代命令或用例还须证明它覆盖相同的行为、目标、关键参与方和断言，并说明原命令未执行的原因与剩余边界；不能仅凭名称相近、同属一个套件或绿灯判为等价。摘要不足时检查任务、步骤和完整相关日志。

同一条件排除的无关矩阵可合并记录依据，无需查找未执行任务的运行日志。逐项调查可能影响必需覆盖的跳过和未执行项，包括未触发的工作流、`skipped` 的检查或步骤以及未选中的用例。对照当前提交与基准分支的工作流触发、条件、选择器、差异、任务和日志，查清实际跳过原因及其对必需行为、目标和独特失败信号的影响。`[[check.suite]]` 等覆盖声明不能代替执行日志，也不能单凭其中列出一个未选用例就认定覆盖缺失。

- 条件确实不适用、合理删去无独立功能价值的覆盖，或已有当前提交的等价执行证据时，记录理由和证据后继续。例如 `ci.yml` 的 `*_required` 关闭不适用矩阵组、夜间任务未满足触发条件、`reusable-check-matrix.yml` 的可选缓存步骤不适用，或 `ci.yml` 的 PR 矩阵由同一提交的分支 push 运行接管。对接管的运行仍须核对实际选择与日志，相关任务仍在进行时按 `CI_DEFERRED` 处理。若纯文档改动按触发条件不涉及任何相关且必需的运行验证，记录不适用后继续。受影响行为需要的任务未触发时，仍须调查覆盖缺口。
- 跳过原因未解释时，检查触发条件、实际选择和基准差异。能将必需覆盖损失归因于拉取请求时，继续详细审查，在当前提交定位根因，说明遗漏的行为、目标或失败信号，并作为阻塞问题提交 `REQUEST_CHANGES`。有意绕过和无意遗漏均适用，例如错误的路径条件、用例未被选择，或提交中的 skip 指令绕过必需工作流。前置调查暂不能确定，但需要进一步静态审查才能判断归因或影响时，带着缺口和待查项继续审查。
- 对缺失、取消、陈旧或日志不足的必需执行证据，先完成静态审查、失败归因及适用的应用验证。存在已证实的阻塞问题时提交 `REQUEST_CHANGES`，同时说明剩余缺口。只有审查完成后仍缺必需证据、没有已证实的阻塞问题时，才记录 `CI_EVIDENCE_INCOMPLETE`，向用户汇报已审范围、当前提交、缺口及已查证据，不提交正式审查。不得用该状态提前停止或跳过分派。

常规流程中，`CI_DEFERRED` 表示暂缓审查，`CI_EVIDENCE_INCOMPLETE` 表示审查已完成但证据不足，正式审查决定为 `APPROVE` 或 `REQUEST_CHANGES`。持续集成和应用运行都不能替代代码、架构、二进制接口、生命周期、安全性、文档和测试可信度审查。

## 审查讨论与终态持续集成分类

涉及既有请求修改、未解决讨论、行内位置或解决状态时，遵循 `github:gh-address-comments`。扁平评论列表不能代表完整讨论状态。需要时使用带分页的完整 GraphQL 查询：

```bash
gh api graphql --paginate \
  -F owner="$owner" -F repo="$repo" -F number="$pr" \
  -f query='query($owner:String!,$repo:String!,$number:Int!,$endCursor:String){repository(owner:$owner,name:$repo){pullRequest(number:$number){reviewThreads(first:100,after:$endCursor){nodes{id isResolved isOutdated path line diffSide comments(first:100){nodes{author{login} body createdAt}pageInfo{hasNextPage endCursor}}}pageInfo{hasNextPage endCursor}}}}}'
```

若任一讨论的 `comments.pageInfo.hasNextPage=true`，再以该讨论的 `id` 分页取得剩余评论，不能把前 100 条当作完整讨论：

```bash
gh api graphql --paginate \
  -F threadId="$thread_id" \
  -f query='query($threadId:ID!,$endCursor:String){node(id:$threadId){... on PullRequestReviewThread{comments(first:100,after:$endCursor){nodes{author{login} body createdAt}pageInfo{hasNextPage endCursor}}}}}'
```

检查所有未解决讨论。具体问题已在当前提交修复时解决讨论；修复不完整、测试未接入运行器或评论仍有效时保持未解决。操作后重新查询并确认 `isResolved=true`：

```bash
thread_id='<thread-id>'
gh api graphql \
  -f query='mutation($threadId:ID!){resolveReviewThread(input:{threadId:$threadId}){thread{id isResolved}}}' \
  -f threadId="$thread_id"
```

按审查中的覆盖台账汇报 `success=N, skipped=M, failure=F`，命名关键检查。说明相关跳过的触发条件、必需覆盖的影响、替代证据和仍待归因的问题。

对门禁允许继续的每个失败检查，提交审查前检查任务、步骤、完整相关日志和基准分支状态，并分类为“与拉取请求相关”“与拉取请求无关”或“无法确定”：

- 与拉取请求相关：失败任务覆盖本拉取请求的文件、软件包、用例、命令、平台或行为；在拉取请求当前提交可复现而基准分支不失败；或新增/修改的测试、配置、工作流导致失败、挂起、必需覆盖丢失或超时。提交 `REQUEST_CHANGES`，说明检查项、失败模式、归因和修复方向。
- 与拉取请求无关：提供具体证据，例如变更范围外、基准分支同样失败、已知偶发失败、基础设施问题或已有议题。用工作流或任务、特征错误、运行器或平台、用例或命令等多个关键词搜索并检查候选议题；更新合适的现有议题，或在确无匹配时创建唯一议题，并在审查正文链接它。
- 无法确定：合理检查任务、步骤、完整相关日志和基准分支状态后仍无法判断归因时，按“继续审查与覆盖判定”处理。记录当前提交散列值、失败任务、已检查证据和无法确定的原因。

```bash
gh pr checks <pr> --repo <owner>/<repo> --watch=false
gh run view <run-id> --repo <owner>/<repo> --log-failed
gh issue list --repo <owner>/<repo> --state open --search '<workflow-or-job-name>'
gh issue list --repo <owner>/<repo> --state open --search '<distinctive error excerpt>'
gh issue list --repo <owner>/<repo> --state open --search '<runner platform, case, or command>'
gh issue view <issue-number> --repo <owner>/<repo> --comments
gh issue comment <issue-number> --repo <owner>/<repo> --body-file issue-update.md
gh issue edit <issue-number> --repo <owner>/<repo> --title '<updated neutral title>' --body-file issue.md
gh issue create --repo <owner>/<repo> --title '<neutral-ci-issue-title>' --body-file issue.md
```

日志下载为空时不能推断通过或无关；用 `gh pr checks` 和 `gh run view <run-id> --json headSha,jobs` 确认当前提交、失败任务、结论和步骤。
