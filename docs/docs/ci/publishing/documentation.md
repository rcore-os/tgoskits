---
sidebar_position: 2
sidebar_label: "文档发布"
---

# 文档发布

`.github/workflows/docs.yml` 通过 `build` 构建 Docusaurus 站点，再由 `deploy` 发布 Pages 产物。需要更新性能数据时，`reports` 先读取 Jenkins 归档，整个过程只运行一次文档工作流。

## 1. 触发与调度

文档工作流使用独立的路径过滤规则，Markdown 变更也可能触发文档构建。

### 1.1 事件范围

推送到 `main` 且命中 `on.push.paths` 的文档、软件包、应用或性能清单等变更会触发普通发布，跳过内网访问。每天北京时间 06:15，默认分支的定时任务等待当日 05:40 起的 Jenkins 定时构建并发布站点。若未查到本轮构建，工作流会读取 Jenkins 任务的定时器配置。确认已关闭时立即沿用历史数据。定时器开启或配置不可读（HTTP 403）时，最多等待 30 分钟。到时仍没有本轮定时构建，工作流会发出警告，沿用已发布的性能历史并继续发布文档。已启动的构建失败、指标缺失或 Jenkins 查询异常时仍会停止发布。

手动运行 Docs Pages 时，`benchmark_build` 留空只发布文档，填 `latest` 读取最近 24 小时的定时构建，填数字则选择指定 Jenkins 定时构建。只有本仓库的 `main`、`dev` 和 `jenkins-test` 可以同步性能数据。同步失败会阻止本次部署。手动运行会尝试发布所选分支的站点。

### 1.2 并发策略

工作流使用固定的 `docs-pages` concurrency group，并设置 `queue: max`。普通文档发布和 benchmark 触发的历史更新按队列执行，不取消正在进行的 Pages 部署。

定时任务等待 Jenkins 时也占用发布队列。需要补发时可在当前任务结束后指定构建编号，重复的日期和提交会更新同一条记录。

## 2. 站点构建

`build` job 使用 GitHub-hosted runner，依次准备 Node.js、依赖和站点产物。所有包管理及构建命令在 `docs` 目录执行。

### 2.1 依赖与编译

`actions/setup-node` 固定 Node.js 24，并按 `docs/yarn.lock` 配置 Yarn 缓存。随后启用 Corepack，执行 `yarn install --frozen-lockfile` 和 `yarn build`。

`docs/package.json` 将 `build` 映射到 `docusaurus build`。构建失败时不上传可部署产物，下游 `deploy` 因依赖失败而不执行；Yarn 缓存命中也不能代替锁文件安装和站点编译。

### 2.2 内容与路由

`docs/docusaurus.config.js` 配置主文档目录、community 文档插件、博客、Mermaid 和站点基础路径。`onBrokenLinks` 与 `onBrokenMarkdownLinks` 均为 `throw`，MDX 编译或内部链接错误会使构建失败。

主文档侧栏由 `docs/sidebars.docs.js` 声明顶级分类，再按目录自动生成条目。文档的 `slug` 可以独立于源码目录，所以移动 Markdown 后还需区分文件链接、文档 ID 和公开 URL；当前自动化概览保留 `/docs/build/ci` 作为兼容入口。

`baseUrl=/tgoskits/` 和 `trailingSlash=false` 影响最终路径及静态文件布局。构建输出位于 `docs/build`，不是源码目录 `docs/docs`，也不是 Rust 的 `target`。

## 3. Pages 部署

站点发布使用 Pages 专用 artifact 和 OIDC 权限，而不是直接在构建命令中推送一个网页分支。

### 3.1 产物交接

构建成功后，`actions/configure-pages` 准备 Pages 配置，`actions/upload-pages-artifact` 上传 `docs/build`。`deploy` job 通过 `needs: build` 等待这一过程完成，再调用 `actions/deploy-pages`。

构建阶段还会用 `actions/configure-pages` 输出的 `base_url` 读取线上 `benchmark/history.json`。`Prepare performance dashboard` 步骤只准备环境变量并调用 `tools/ci/ci_perf_pages.py`，页面读取、缓存控制、legacy bootstrap 和历史合并都由该脚本负责，workflow 不再内联 curl 或 git 片段。性能页面本身由 Docusaurus 构建（`docs/src/pages/benchmark/`），脚本只写出 `benchmark/history.json`。脚本在已有 history 时只使用 Pages 内容；仅当它返回 404 时，才一次性只读 `perf-data` 分支中的同名文件进行兼容 bootstrap。该 bootstrap 必须完整成功，普通文档发布才复制遗留 history；fetch 失败、文件缺失或为空都会阻止 Pages 部署。同步性能数据时，`build` 先下载本次运行的 `benchmark-updates` 归档，并要求线上或遗留 history 可读后再合并本次数据，否则构建失败，不能用空历史覆盖累计结果。线上读取带 `Cache-Control: no-cache` 请求头和 cache-buster，线上读取的网络错误或非预期 HTTP 状态会阻止 Pages 部署。首次发布成功后，Pages 是唯一持久历史来源，遗留分支冻结且不再被任何 workflow 写入或部署。

```mermaid
flowchart LR
    source[文档与站点配置] --> build[Node.js 和 Yarn 构建]
    build --> artifact[Pages artifact]
    artifact --> deploy[deploy job]
    deploy --> pages[GitHub Pages]
```

`reports`、`build` 和 `deploy` 均使用 GitHub 托管的 `ubuntu-latest`。只有 `reports` 需要访问 Jenkins，后续任务通过归档交接文件。

### 3.2 权限与结果

`reports` 只申请 `contents: read`，Jenkins 凭据仅传给读取报告的步骤。`build` 使用 `contents: read` 和 `pages: write` 配置站点。`deploy` 使用 `pages: write` 和 `id-token: write` 发布站点。

environment 的审批和部署限制属于仓库设置，YAML 中的名称不证明当前设置了哪些保护。构建可以成功而部署因权限或配置失败，这两类结果必须分别记录。

本地 `yarn build` 验证站点内容、配置和内部链接，不上传 artifact、不调用 Pages，也不证明线上部署已完成。它同样不能验证所有外部链接或浏览器中的最终交互行为。
