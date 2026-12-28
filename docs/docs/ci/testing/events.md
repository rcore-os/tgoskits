---
sidebar_position: 1
sidebar_label: "事件与调度"
---

# CI 事件与调度

Jenkins 统一执行日常和夜间测试。GitHub 与 AtomGit 分别提供触发入口。

## 1. 日常触发

主任务接收提交 SHA、事件类型和对比基线。子任务复用主任务归档的测试计划。

### 1.1 GitHub

仓库将 `push` 和 `pull_request` 直接投递给 `tgoskits-webhook`。派发器按推送提交或同仓 PR 目标提交中的 `scripts/jenkins/github/events.toml` 选择模式。同一试验分支提交有唯一匹配的已接入 PR 时，两种事件共用该 PR 的累计差异和请求编号。外部 Fork 和 Dependabot PR 由 GitHub 托管环境检查。

### 1.2 AtomGit

`tgoskits-atomgit-poll` 检查分支变化，`tgoskits-atomgit-dispatch` 等待共享主任务完成。设置 `TGOSKITS_ATOMGIT_POLL=true` 启用轮询。它独立于 GitHub，不跨平台复用提交状态。

## 2. 重跑与取消

重跑前记录主任务编号、提交和检查 ID，避免混入另一次构建的结果。

### 2.1 手动触发

在目标子任务填写 `PARENT_BUILD` 和 `CHECK_ID` 可按原计划重跑。独立运行时按当前任务参数重新生成计划。GitHub 手动运行时选择部署分支和测试范围。手动派发成功只表示计划已被接受。最终结果见提交的 **Checks → Jenkins / CI**。在单项检查中选择 **Re-run** 会使用原提交。验证新代码需发起新构建。

### 2.2 取消

`watchWorkflow()` 定期核对同仓 PR 和试验分支。PR 关闭、变更目标或出现新提交时，Jenkins 停止旧构建。查询暂时失败时保留当前构建。主动取消日常构建时，在 Jenkins 停止相应的 `tgoskits-ci`，并确认子任务已结束。
