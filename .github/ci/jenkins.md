# 主线 CI 的 Jenkins 检查

[主线 CI](../workflows/ci.yml) 使用 GitHub Actions 和 Jenkins，在提交的 Checks 页面展示结果。Jenkins 执行 Preflight、Workspace 和受支持的 QEMU 检查。GitHub 继续执行 CI 配置校验、真板测试、Web UI 资源检查和依赖 AMD KVM 的 SVM 测试。

## 1. 任务选择

[主线规划器](../../tools/ci/ci_plan.py)独立选择原生矩阵，从中移除 `JENKINS_TEMPLATES` 覆盖的模板。例如，`test-someboot-artifacts` 由 Jenkins Workspace 的 `someboot-artifacts` 执行。新增模板默认留在 GitHub。原生计划不包含委托项时，GitHub 不等待 Jenkins。

### 1.1 执行范围

仓库 [Webhook](../../scripts/jenkins/github/webhook.md) 直接触发 `TGOSKits/Common/tgoskits-ci`，不需要等待 `Plan CI`。控制提交中的 [events.toml](../../scripts/jenkins/github/events.toml) 选择混合模式，[委托清单](jenkins.toml)限定 Jenkins 执行范围。PR 使用目标提交的流水线，测试头提交。`dev`、`main` 的推送和手动任务保留完整委托矩阵。

同仓库分支推送匹配到一个 PR 时，`Plan CI` 取目标提交和推送提交的合并基点。本地存在多个合并基点时执行全量检查。浅检出缺少目标提交时，先查询 GitHub Compare，再确认该基点在本地推送历史中。如果浅检出无法验证基点、读取差异失败或 Cargo 元数据不可用，GitHub 保留完整原生矩阵。Webhook 仍可独立触发构建。明确触发全量的改动（如根目录的 `Cargo.toml`）照常委托 Jenkins。仅修改夜间套件时保留日常 Preflight 和命中的主机检查，性能测量仍按夜间计划运行。

主机端基准检查分为 Workspace 的任务切换、块设备包装器，以及 ArceOS 的组件加载器和模块检查。混合模式按委托清单执行，标准库测试保留一个检查。

### 1.2 运行条件

上游仓库的 `dev`、`main`、`feat/ci-jenkins-qemu` 支持混合模式。其他分支推送、外部 PR、Dependabot 和目标提交缺少混合策略的 PR 使用 GitHub 原生矩阵。服务账号见[连接配置](../../scripts/jenkins/README.md#连接配置)。

## 2. 执行与结果

`CI Configuration` 继续校验 GitHub 工作流和 CI 工具。日常测试由 Jenkins 发布到 GitHub App 的 **Jenkins / CI**，原生结果仍在 Actions 中查看。

GitHub 原生 CI 沿用 [dev 的同一提交去重规则](../../docs/docs/ci/testing/events.md)。分支 push 优先执行。修改目标分支时直接重新规划。其他同仓 PR 在规划前查询同一分支、同一头提交的 push 运行记录。匹配到排队中、运行中或已经执行实际检查的 push 后，PR 跳过重复矩阵，不等待 push 结束。测试结论请查看对应的 push 记录。

若未找到匹配的 push、查询失败、push 已取消或只完成了规划，PR 独立运行。外部 PR 直接按 PR 差异规划。Jenkins Webhook 同样优先按推送派发，头提交和合并基点都匹配的同仓 PR 与推送共用[分支请求编号](../../scripts/jenkins/github/webhook.md#11-日常构建)。

`Verify Jenkins plan` 通过 [repository_preflight()](../../scripts/jenkins/github/github_gate.py) 只读核对本次提交、App、请求和委托范围。存在原生下游时，还需核实所有委托预检项及总控对预检任务的确认。下游测试失败不会撤销已确认的预检成功。未委托 Jenkins 时沿用原生依赖。

日常任务在单项检查页使用 **Re-run**，在 **Jenkins / CI** 中使用 **Re-run failed jobs** 或 **Re-run all jobs**。若预检失败阻塞了 GitHub 原生检查，在 Jenkins 补测通过后重新运行原生工作流的失败项。`Jenkins / On demand` 和 `Verify Preflight` 仅用于 Actions 手动运行。

### 2.1 静态检查与制品

Jenkins 总控与 GitHub 配置校验独立启动。Jenkins 按自身预检结果调度子任务，并复用同步检查生成的工具。GitHub 板测在各自的 Runner 上直接执行 `cargo xtask`。华硕 NUC15CRH 与其他板测一样，按需编译工具，无需等待单独的准备任务。

同步检查交给 Jenkins 后，只有留在 GitHub 的任务仍需下载工具时，规划器才会安排 `prepare-xtask`。它在[原有容器](./checks/static.toml)里编译工具并打包固件，跳过已委托的同步检查。

### 2.2 回退

把 [events.toml](../../scripts/jenkins/github/events.toml) 的 `mode` 改为 `"disabled"` 并发布到控制分支，可暂停该版本的自动派发并恢复原生矩阵。仓库变量 `JENKINS_CI_ENABLED=false` 单独开启时只影响 GitHub 矩阵，已订阅的仓库事件仍会投递。

部署方式见[共用日常任务](../../scripts/jenkins/README.md#共用日常任务)。
