# 两个分支共用 GitHub Webhook

GitHub 把推送和同仓 PR 直接投递给 `TGOSKits/System/tgoskits-webhook`。[派发器](dispatch.py)使用 GitHub App 核对仓库与提交，随后提交 `tgoskits-ci`。即使 GitHub Actions 没有可用 Runner，Jenkins 也能接收请求、选测和执行测试。查看最终结果时，请打开提交或 PR 的 **Checks → Jenkins / CI**。

## 1. 事件与选测

[任务定义模块](../job_config.py)用 `HOOK_FILTER` 筛选事件，将 `HOOK_FIELDS` 提取的字段交给[事件解析器](repository.py)。两个分支共用一份派发任务，控制提交中的 [events.toml](events.toml) 决定本次使用哪套检查。

### 1.1 日常构建

仓库 Webhook 接收日常推送与 PR 事件。GitHub App 的 Webhook 接收检查页上的重跑操作。只有从 Actions 手动发起的任务需要通过工作流传递用户输入。

| 来源 | 事件 | 派发条件 |
| --- | --- | --- |
| 仓库 | `push` | `main`、`dev`、`jenkins-test`、`feat/ci-jenkins-qemu` 的非删除推送 |
| 仓库 | `pull_request` | 同仓 PR 的 `opened`、`synchronize`、`reopened` 和修改目标分支的 `edited` |
| GitHub App | `check_run` | 有写权限的成员请求 `requested_action` 或 `rerequested` |
| 仓库 | `workflow_job` | 手动运行的 `Jenkins / On demand` 及单独重跑的 `Verify Preflight` 进入执行阶段 |

`resolve()` 向 GitHub 回查 PR 编号、开放状态、来源仓库、目标分支和头提交。独立 PR 构建从事件中的目标提交读取控制脚本和派发策略，从头提交读取待测代码。外部 Fork、Dependabot 和只修改标题或正文的 PR 事件不会提交给 Jenkins。目标提交缺少派发策略时跳过，首次接入需先在目标分支发布控制脚本。

两个试验分支优先按 Push 派发。推送核对分支最新提交，使用该提交的控制脚本、路径过滤和分支请求编号。唯一开放 PR 的目标提交用于计算合并基点，保留累计差异选测。确认没有开放 PR 时使用默认分支。无法查询开放 PR 或确认基点时，推送改跑全量。已经核实来源和目标策略的 PR 如果无法确认能否复用推送，仍可独立派发。

同仓 PR 打开、同步或重新打开时，如果它是该试验分支唯一的开放 PR，头提交和目标提交仍匹配，且两端派发模式相同，则按分支请求派发。头提交和合并基点均相同时，两种事件共用同一构建，先后顺序不影响去重。改投目标分支、存在多个 PR 或模式不同时，符合条件的 PR 独立派发。PR 的路径过滤不会阻止 Push。

`main` 和 `dev` 保留完整清单，主任务在需要时等待当前版本的标准和 LVZ 镜像发布，等待间隔释放执行器。

### 1.2 两个分支的职责

`mode = "system"` 让 Jenkins 执行日常清单。`jenkins-test` 保留 GitHub 的外部 PR 检查、镜像校验和发布等独立工作流。同仓日常测试无需运行 Actions 的选测和派发作业。

`mode = "hybrid"` 让 Jenkins 执行 `.github/ci/jenkins.toml` 委托的检查，`feat/ci-jenkins-qemu` 的原生工作流负责其余检查。两边独立启动，结果分别在 Checks 和 Actions 查看。

`Verify Jenkins plan` 通过 [repository_preflight()](github_gate.py) 只读核对 App、提交、请求和计划。推送使用规划阶段记录的合并基点。PR 使用事件中的目标提交和头提交计算合并基点，无须重查开放 PR 列表。若查询暂时失败，可以核验该 PR 已登记的独立构建。只有确认分支同为混合模式后，才能复用该分支的全量构建。旧派发错误不会遮住匹配的有效构建。

首次登记最多等 17 分钟。主干构建持续更新时，为镜像发布另留 60 分钟。需要原生下游测试时，计划确认后最多再等 85 分钟核验 Preflight。

[主任务](../pipelines/pipeline.groovy)通过 GitHub App 直接发布总检查和单项结果。`Jenkins / Dispatch` 只报告派发是否成功。提交成功后若没有总检查，先看派发任务和主任务的控制台。

### 1.3 去重与取消

[事件解析器](repository.py)的 `request_id()` 依据仓库、头提交和引用生成稳定编号。试验分支请求还包含选测用的合并基点，基点不确定时使用独立的全量编号。独立 PR 请求还包含编号、目标分支和目标提交。同一提交的推送与对应 PR 使用同一身份时，[派发任务](../pipelines/system/webhook.groovy)按提交加锁，核对已有 Check、队列和构建。队列中已有同一请求时直接返回。按从新到旧的顺序每页查询 10 条构建，直到匹配或读完保留记录。历史查询超时会重试，无法确认时停止派发，避免重复提交。等候队列或检查登记时，派发器在节点外休眠，再凭原请求和队列号继续查询。

`watchWorkflow()` 约每 30 秒复查 PR 或试验分支。独立 PR 在关闭、换目标或出现新提交时停止旧构建。分支构建只跟踪分支头，关闭 PR 不会取消它。上一次构建已取消时，只有比取消时间更新的重新打开或变更目标分支事件，才会为同一请求发起新一轮构建。查询失败只告警。主干推送和手动运行不按分支更新取消。要主动停止日常构建，请在 Jenkins 停止对应的 `tgoskits-ci`。取消混合分支的原生 Actions 作业只影响该工作流。

## 2. 部署与验证

[部署脚本](../deploy.py)调用 [webhook_script()](../job_config.py) 把已审查的派发代码打包到内联 Pipeline。派发节点用 `python3 -I -B` 运行该包并清理工作区。派发阶段无须检出仓库或读取测试产物中的脚本。实际构建仍会检出固定提交。

### 2.1 凭据与入口

沿用已有的 Jenkins、反向代理和隧道。派发节点需要 Python 3.11 或更新版本。`TGOSKITS_WEBHOOK_AGENT` 可指向已有的可信节点或标签，无须新增执行器。派发凭据只供受信任的任务使用，避免与不受信任的 PR 进程共用宿主机账号或工作区。

在 Jenkins 的「系统配置 → 全局属性 → 环境变量」中设置 `TGOSKITS_WEBHOOK_AGENT`。例如 `qcls1-01 || qcls2-01` 允许在两个节点中任选一个。若所有 Linux 节点都具备派发条件且可以使用派发凭据，填 `linux` 即可使用整个 Linux 节点池。后续新增同标签节点也会纳入范围。修改变量后保存，新的派发会读取新值。

| 配置 | 用途 |
| --- | --- |
| `TGOSKITS_JENKINS_INTERNAL_URL` | 可选。仅在可信派发节点配置 Jenkins 内部 HTTPS 地址，或使用指向同一控制器的本机回环地址。只填协议、主机和端口，路径与公网一致。未配置时沿用公网 HTTPS，Checks 链接始终使用公网地址。 |
| `TGOSKITS_GITHUB_APP` | Jenkins GitHub App 凭据 ID。限定到目标仓库，Checks 读写，Contents、Pull requests 只读，手动派发还要 Actions 只读 |
| `JENKINS_APP_SLUG` | Jenkins 全局变量和 GitHub Actions 仓库变量使用同一 App 标识 |
| `tgoskits-hook-token` | Secret text。由可信代理注入插件请求头，配置时使用实际值 |
| `tgoskits-webhook-jenkins` | Username with password。专用用户及 API Token，需要查看队列，读取、触发和取消主任务，读取五个子任务及其归档和步骤日志 |

仅当派发节点与 Jenkins 控制器共用网络命名空间，或已建立本地隧道时，才可以使用 `http://127.0.0.1:8080`。其他主机使用具有有效证书的内网 HTTPS 地址。地址必须指向同一控制器，派发器会向它发送 Jenkins 凭据。

限制 `TGOSKits/System` 的配置、重放和凭据权限。启用 Generic Webhook Trigger、Lockable Resources、GitHub Branch Source、Credentials Binding、HTTP Request 和 Pipeline Utility Steps。单项重跑还需 Pipeline Build Step 支持 `waitForStart`、`waitForBuild` 和 `propagateAbort`。

现有代理将精确路径 `/hooks/tgoskits` 的 JSON POST 请求经隧道转发至 `http://127.0.0.1:18080/generic-webhook-trigger/invoke`。代理丢弃查询参数、外部 Authorization 和 Cookie，覆盖外部 token 头。禁止绕过代理直接访问插件。可信代理或插件按 [GitHub 投递验签要求](https://docs.github.com/en/webhooks/using-webhooks/validating-webhook-deliveries)验证原始正文和 `X-Hub-Signature-256`。Webhook Secret 与插件令牌分开管理，密钥不得出现在 URL 或日志中。

### 2.2 更新共享任务

两个分支使用同一个 Jenkins 站点。发布控制代码后，从与远端一致的 `jenkins-test` 工作区更新一次即可。首次接入先部署主任务和子任务，再创建派发器。已有派发器由完整部署一并更新。

```bash
python3 scripts/jenkins/deploy.py --plan --webhook
python3 scripts/jenkins/deploy.py --deploy
python3 scripts/jenkins/deploy.py --deploy --webhook
python3 scripts/jenkins/deploy.py --check --webhook
```

`--plan --webhook` 可在发布前离线核对派发包摘要。`--deploy --webhook` 只负责派发器的创建、升级和注册，已有派发器通过完整部署更新后可省略。若同时修改了 [bootstrap.groovy](../pipelines/bootstrap.groovy)，必须更新主任务和子任务。注册成功只证明触发器已安装。

[派发任务](../pipelines/system/webhook.groovy)只在无事件输入的注册构建中调用 `properties()`。推送、PR、手动工作流和补测事件共用已注册的触发器。若历史配置包含多份相同的 `PipelineTriggersJobProperty`，且每份仅含一个符合仓库规则的触发器，[`sync_webhook()`](../deploy.py) 会在任务空闲且配置未变化时保留一份。副本有差异或混有其他触发器时，部署停止，需先核对 Jenkins 中的配置。`--check --webhook` 只报告差异，不修改任务。

在仓库 Webhook 订阅 **Pushes**、**Pull requests** 和供手动运行使用的 **Workflow jobs**。在 GitHub App 的 Permissions & events 订阅 **Check run**。两处均使用 `https://jenkins.rcoreos.com/hooks/tgoskits`、JSON、TLS 验证和接收端对应的验签密钥。若这些订阅与代理已就绪，保留现有设置。

### 2.3 上线核验与回退

检查一次同仓 PR 对应的投递，按提交号找到 Webhook 控制台、唯一的主构建及其 `Jenkins / CI`。HTTP 200 只说明请求已抵达接收端。若发布时旧派发器仍在运行，确认新配置和队列后可以从 GitHub Recent Deliveries 重新投递。已有总检查时使用检查页的重跑按钮。启动阶段失败、未登记主检查且有派发失败通知时，重新投递可恢复已结束的失败构建。

排查派发耗时时，在 [Webhook 控制台](https://jenkins.rcoreos.com/job/TGOSKits/job/System/job/tgoskits-webhook/) 看 `Webhook executor wait` 和 `elapsed`。前者是这次申请执行器的等待时间，后者从派发任务启动算起，包含同一提交等待锁的时间。派发器首次处理日常事件和后续等待超过一秒时记录这两项。[dispatch.py](dispatch.py) 在提交前记录当次事件核对和去重耗时。`Jenkins queue item` 出现后，主任务已经入队，等候期间派发器会释放执行器。

要暂停某套自动派发，在其可信控制提交的 `events.toml` 设置 `mode = "disabled"`。混合工作流据此采用 GitHub 原生矩阵。单独设置仓库变量 `JENKINS_CI_ENABLED=false` 只能让混合工作流恢复原生检查，无法停止独立的仓库 Webhook。恢复时重新发布原模式。完整回退需同步恢复工作流、控制脚本和已部署的派发器。

## 3. 检查与重跑

在提交的 Checks 页面查看最新同名记录。总检查列出计划、阶段和控制台链接。单项 **Logs** 指向执行步骤，`test.log` 指向归档。重跑分配构建号后，**Console Output** 切换到该次独立构建。访问内部日志仍需 Jenkins 相应读取权限。

### 3.1 日常检查

[重跑处理器](check_replay.py)核对 App、操作者写权限、提交、请求和原始构建。在单项检查点击 **Re-run** 只重跑该项。批量操作在最新的 **Jenkins / CI** 总检查结束后提供，单项重跑期间请等待总检查更新。GitHub 的[自定义检查操作](https://docs.github.com/en/rest/guides/using-the-rest-api-to-interact-with-checks#check-runs-and-requested-actions)可在 PR 的 **Checks** 页面查看。Actions 的重跑菜单只管理对应的工作流。

**Re-run failed jobs** 补跑失败、取消或未执行的项目，包括被预检阻塞的下游项目。**Re-run all jobs** 针对原提交重新选测，开始新的结果链。已通过或没有可用计划时只提供整轮重跑。旧链接仍指向历史结果。

如果 GitHub 已通知重跑，Check 列表仍未显示本次完成记录，派发器会释放执行器并每隔 5 秒复查。单项重跑准备阶段最多等待 5 分钟，整轮重跑或补测最多复查 12 次。等待期间不会提交新构建。

[retry_decision()](check_state.py) 从原计划扣除已确认通过的检查。Jenkins 使用 [verify_retry()](github_gate.py) 对照归档矩阵复核补测范围。原构建或必要归档已清理时，可从 Actions 手动发起新运行。重跑某个 PR 的旧提交仍受过期检查约束。

### 3.2 手动运行

Actions 的 **Run workflow** 支持已有选测参数。`JENKINS_WEBHOOK=true` 仅控制手动任务是否经 `workflow_job` 派发。启用时，`Jenkins / On demand` 上传本轮选测信息，派发器核对工作流、轮次与输入后提交。关闭时，手动作业通过 HTTPS 使用 `JENKINS_USER` 和 `JENKINS_API_TOKEN` 直连 Jenkins。

手动任务可单独重跑 `Jenkins / On demand` 补测，或选择 **Re-run all jobs** 重新选测。混合模式的 `Verify Preflight` 继续处理手动任务的预检。手动交接成功表示 Jenkins 已接受计划，测试结论见对应的总检查。
