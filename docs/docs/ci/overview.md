---
sidebar_position: 1
sidebar_label: "概览"
slug: /build/ci
---
# 自动化验证

TGOSKits 的项目自动化包括主 CI、Starry 应用验证、AxVisor nightly、性能基准、容器发布、文档构建部署和软件包发布。各工作流分别声明事件、权限、执行资源和产物，不组成一条隐含的串行流水线。文档按此分为两组：主 CI 与三条定时验证归入“测试”，容器、文档和软件包发布归入“发布”。

## 1. 测试

测试清单统一位于 `scripts/jenkins/checks/`。GitHub 展示各检查状态，Jenkins 负责执行和归档。

### 1.1 主 CI 阶段关系

GitHub 事件、AtomGit 轮询和手动任务进入同一个 `tgoskits-ci`。主任务固定提交，生成检查计划，按需执行 Preflight。预检成功后各个被选中的分组可以并行运行。只修改一个已登记套件时，计划可以跳过不相关的分组。

```mermaid
flowchart TD
    github[GitHub] --> ci[tgoskits-ci]
    atomgit[AtomGit Poll 和 Dispatch] --> ci
    ci --> plan[选择提交和检查]
    plan --> preflight{需要预检吗}
    preflight -->|通过或无需预检| groups[Workspace、ArceOS、StarryOS、AxVisor]
    groups --> summary[JUnit 与构建归档]
    preflight -->|失败| summary
```

### 1.2 定时验证

[应用验证](testing/applications.md)、AxVisor Nightly 和[性能验证](testing/benchmarks.md)分别由三个 Jenkins 任务全量执行。所需板卡尚未接入时，对应检查保留为注释。查看当前生效的条目可运行 `cargo xtask ci test --list --include-board`，并通过 `--group` 选择任务。

## 2. 发布

发布组包含容器、文档和软件包三条链路。它们各自声明触发条件并独立调度，发布不等待主 CI 成功。主干 CI 在生成计划前会等待对应版本的标准镜像和 LVZ 镜像。

### 2.1 容器发布

推送至 `dev`、`main` 时，`container-publish.yml` 根据镜像输入和父镜像摘要补齐缺失的镜像，也可手动刷新指定目标。Jenkins 节点按计划中的镜像摘要复用或拉取镜像。

### 2.2 文档发布

`docs.yml` 在 `main` 的 `docs/**` 或工作流自身变更时触发，使用 Node.js 24 和 Yarn 按 `docs/package.json` 与 `docs/yarn.lock` 安装依赖并构建 Docusaurus 站点；站点结构由 `docs/docusaurus.config.js` 和 `docs/sidebars.docs.js` 决定，构建产物经 Pages artifact 交给独立的 `deploy` job 部署 GitHub Pages。构建成功是部署的前置，但整条链路独立于 Rust、QEMU 和板卡检查，详见[文档发布](publishing/documentation.md)。

### 2.3 软件包发布

`release-plz.yml` 在 `dev` 分支 push 或手动触发，使用 stable 工具链按根目录 `release-plz.toml` 运行 Release-plz：`release-plz-release` 执行实际发布，`release-plz-pr` 创建或更新版本发布 PR。两个 job 没有 `needs` 依赖，且仅允许主仓运行，详见[软件包发布](publishing/releases.md)。

## 3. 实现分层

Jenkins 清单记录命令和运行条件，`scripts/jenkins/planning/matrix.py` 生成执行计划。Groovy 流水线负责调度、取消、归档和结果汇总。

### 3.1 修改测试

先阅读[配置维护](testing/configuration.md)和[检查规划](testing/planning.md)。新增命令时确认所属分组、运行环境和影响范围。

### 3.2 排查失败

先根据[事件与调度](testing/events.md)核对提交和构建编号，再查看[执行环境](testing/runners.md)和[矩阵执行](testing/execution.md)。若已有 Jenkins 任务但 GitHub 暂无日志，先确认展示任务是否获得 Runner。
