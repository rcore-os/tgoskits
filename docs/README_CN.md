<h2 align="center">TGOSKits Docs</h2>

<p align="center">TGOSKits 的 Docusaurus 文档站点源码。</p>

<div align="center">

[![GitHub stars](https://img.shields.io/github/stars/rcore-os/tgoskits?logo=github)](https://github.com/rcore-os/tgoskits/stargazers)
[![GitHub forks](https://img.shields.io/github/forks/rcore-os/tgoskits?logo=github)](https://github.com/rcore-os/tgoskits/network)
[![license](https://img.shields.io/github/license/rcore-os/tgoskits)](https://github.com/rcore-os/tgoskits/blob/main/LICENSE.Apache2)

</div>

[English](README.md) | 中文

# 简介

本目录保存 TGOSKits 文档站点的源码，文档站点基于 [Docusaurus](https://docusaurus.io/) 构建。

站点内容主要包括：

- 项目介绍
- 快速开始
- 设计与实现文档
- 使用手册
- 社区页面
- Blog 内容

## 开发

### 环境要求

文档站点本质上是一个 Node.js 应用，当前项目使用 `yarn` 作为包管理器。

推荐环境：

1. Node.js 20 或更高版本（`package.json` 与 Docusaurus 依赖声明的最低版本；CI 使用 Node.js 24）
2. 执行 `corepack enable`，或自行安装全局 `yarn`
3. 本地克隆 `https://github.com/rcore-os/tgoskits`

### 安装依赖

在 `docs/` 目录下执行：

```bash
corepack enable
yarn install --frozen-lockfile
```

### 本地预览

启动开发服务器：

```bash
yarn start
```

构建静态站点：

```bash
yarn build
```

本地预览构建结果：

```bash
yarn serve
```

### 本地验证文档与性能看板

从仓库根目录执行（使用 Node.js 24、Yarn Classic 和 uv 管理的 Python 3.13）：

```bash
corepack enable
yarn --cwd docs install --frozen-lockfile
yarn --cwd docs test
uv run --python 3.13 --no-project --with-requirements docs/tests/publisher-requirements.txt \
  python3 -m pytest scripts/test/test_ci_perf_dashboard.py scripts/test/test_ci_perf_pages.py -q
yarn --cwd docs build
yarn --cwd docs test:browser
```

普通 `yarn test` 不启动浏览器。浏览器入口需要 Node.js 24、Bash、GNU `timeout`、`curl` 和本机安装的 Chrome 或 Chromium，不需要额外的浏览器自动化包。本地可通过 `BENCHMARK_CHROMIUM` 指定浏览器可执行文件的绝对路径。默认保留 Chrome 沙箱；仅在可信的隔离开发容器以 root 运行、Chrome 无法启用沙箱时，显式设置 `BENCHMARK_CHROMIUM_NO_SANDBOX=1`，不要在 CI 或普通工作站使用该选项。

入口检查两个路由产物一致，运行仅监听 loopback 的生产预览，用固定历史数据验证真实图例交互、比较结果和下载的 CSV 字节，不读取线上历史，也不修改构建目录。端口冲突时设置 `BENCHMARK_PORT`，预览另一个已构建目录时设置 `BENCHMARK_BUILD_DIR`（例如先运行 `yarn --cwd docs build --out-dir /path/to/build`）。

### PR 自动验证

在 PR 的检查列表打开 **Docs PR / Verify Docs and benchmark dashboard**，确认 Job Summary 中的 `Tested PR head` 与 PR 最终 head SHA 一致，再核对 Docs 单测、Python 发布逻辑测试、生产构建和 Chrome 回归均已通过。旧 SHA 的 Actions 结果或本地测试不代表最终 head 已通过。此工作流不发布 Pages，也不运行 benchmark 配方。

路径过滤按整个 PR 相对合并基点的累计差异判断，不只看最后一次提交。站点、测试及其直接输入变更才应触发；仅修改本目录的 README、未纳入站点的 `docs/design/` 或普通应用、配方源码不会触发。新增或迁移站点输入时，更新 `.github/workflows/docs-pr.yml` 的路径；增删或移动目录可见的应用或登记的配方时，同步更新相关 Docs 与元数据，确保同一个 PR 还增删或修改一项会命中的应用根元数据或精确存在性标记。标记本身的修改也会触发；路径过滤无法从普通源码的增删推断目录是否存在。

## 目录结构

常用目录和文件如下：

- `docs/docs/`：主文档内容
- `docs/blog/`：Blog 内容
- `docs/community/`：社区文档
- `docs/src/pages/`：由 Docusaurus 自动注册的首页、OSs、Components、应用案例页面
- `docs/src/pages/benchmark/`：性能基准页面
- `docs/src/components/catalog/`：目录页面共用的架构图、依赖图、图标和样式
- `docs/src/components/benchmark/`：性能基准页面共用的控制栏、概览、筛选、趋势图和表格
- `docs/src/lib/benchmark/`：性能基准页面的纯函数数据层与单元测试
- `docs/src/templates/CatalogDetail.js`：插件注册的组件与应用详情模板
- `docs/plugins/catalog/`：构建时扫描目录、生成数据与注册路由
- `docs/plugins/benchmark/`：构建时读取性能清单，提供用例的 check 与运行环境
- `docs/src/css/`：站点主题和公共尺寸变量
- `docs/src/components/layout/page.module.css`：页面共用的布局与交互样式
- `docs/static/`：静态资源
- `docs/docusaurus.config.js`：站点配置
- `docs/sidebars.docs.js`：主文档侧边栏
- `docs/sidebars.community.js`：社区文档侧边栏

自定义页面共用 `src/components/layout/page.module.css` 的 `container`、`hero`、`heroInner`、`split`、`section`、`copy`、`description`、`featureList`、`actions`、`visual` 和按钮样式。页面样式通过 CSS Modules 的 `composes` 复用这些规则；`src/css/custom.css` 统一维护 80% 桌面内容宽度、整屏 Hero、高度上限、章节间距、标题字号和主题色。图示颜色、交替排版和依赖图工具栏等领域样式保留在各自模块，普通文档的阅读列继续由 Docusaurus 主题管理。

`useVisualHeight()` 返回页面根节点的 ref，仅观察该页面的 `data-visual-pair` 与 `data-visual-copy`，更新共享的 `--visual-copy-height`。插图通过 `visual` 和自身宽高比等比缩放；卸载页面时断开观察器。不要再为页面追加另一套 Hero 高度、文字拉伸或局部图文高度覆盖。

首页由 `src/pages/index.js` 和 `src/pages/index.css` 维护，保留终端演示、组件关系、三套系统、四层架构、仓库同步、硬件平台、验证与文档导航。`ArchitectureIllustration()` 维护四层架构图，`ComponentWorkspaceDiagram()` 维护仓库同步图。Components 首屏的层级框架图位于 `static/images/showcase/component-hierarchy.svg`，以 ArceOS、StarryOS、Axvisor 为顶层，说明系统集成、共享组件与平台适配的四层逻辑视图，不代替逐包依赖图。

OSs 菜单进入 `/oss`，由 `src/pages/oss.js` 按 ArceOS、AxVisor、Starry 的顺序组织三套系统的架构图和说明。`static/images/oss/` 保存各系统的完整 SVG，页面以内联 SVG 继承明暗主题，也提供原图入口；`oss.module.css` 维护响应式图文布局，桌面内容区沿用站点的 80% 宽度。

## 组件与应用目录

导航中的 Components 和应用案例分别进入 `/components` 与 `/apps`。Components 支持搜索与分类筛选。Components 依次展示整屏架构介绍 Hero、COMPONENT MAP 层级依赖全图和全部组件卡片；总体介绍集中在 Hero，不再设置重复介绍区或背景动画按钮。背景动效播放一次，并遵循减少动态效果设置；`src/components/catalog/Architecture.js` 组织说明，`ComponentGraph.js` 展示全部目录节点和依赖，支持缩放、定位、高亮直接依赖与使用方以及 SVG 下载。`plugins/catalog/graph-layout.js` 按系统集成、共享领域和平台归属排列节点，不把领域层次当成依赖的拓扑层次，最下方以等宽等高的卡片网格展示全部目录条目；卡片提供摘要和功能数量，点击后查看完整详情。手机端 Hero 按内容自然增高，框架图可点击打开原始 SVG。应用案例由 `src/pages/apps.js` 的 `products` 选择 PostgreSQL、Nginx、llama.cpp、Redis 和 FFmpeg，以图文说明应用场景、功能范围和运行准备，配置与源码入口仍来自插件扫描数据。页面只展示精选案例，保留 `/apps` 和已有详情路由；新增案例需核对应用 README 与运行配置。动效遵循系统的减少动态效果设置。

`plugins/catalog/index.js` 的 `collectCatalog()` 在站点启动或构建时生成目录：组件取自 `components/`、`drivers/`、`memory/`、`virtualization/`、`fs/`、`net/`、`platforms/` 和三套系统目录下的 Cargo 软件包，排除测试、示例与 xtask 目录；应用取自 `apps/arceos/`、`apps/starry/` 的直接子目录及 `apps/` 顶层工具目录，排除共享脚本目录 `common`。组件以 Cargo.toml 为元数据来源，应用优先使用 README 的正文摘要。运行配置标签仅表示仓库存在对应配置，不代表当前持续集成结果。

新增条目无需维护页面清单。更新对应软件包的 Cargo.toml、README 或应用目录后，执行 `yarn build` 即可更新列表和详情页；缺少 README 时仍保留源码入口。`src/pages/components.js` 与 `src/pages/apps.js` 通过 `usePluginData()` 读取目录插件用 `setGlobalData()` 提供的数据，列表路由由 Docusaurus 自动注册。插件只用 `addRoute()` 为每个条目注册详情路由，统一使用 `src/templates/CatalogDetail.js`。共享图标和标题位于 `src/components/catalog/Emblem.js`、`titles.js`，详情模板不依赖列表页。运行网站需要完整仓库，以便插件读取这些目录。

目录依赖从普通依赖及目标条件依赖的本地路径解析，支持 workspace 继承与依赖重命名；可选项一并收录，同一目标软件包去重。它不包含开发、构建、外部或传递依赖，也不等价于指定 feature 与 target 后的实际构建图。依赖发现规则可通过 `yarn test` 在 `docs/` 目录验证。

## 性能基准页面

导航中的 Benchmarks 进入 `/benchmark`。页面默认显示跨来源的性能总览；左侧是层级树导航，第一级是总览、告警和各数据源，点击数据源切换到它并紧接着展开它的分类（URL 参数 `cat`），点击分类把页面筛选到该分类并紧接着展开它的用例（URL 参数 `cases`），点击用例选中它并滚动到该用例区块，再点一次取消选中。侧栏高度固定为视口高度减去导航栏高度并在内部滚动，右边框因此通到窗口底部。顶部控制条只保留当前构建、趋势范围和视图。告警页（URL 参数 `page=alerts`）与总览、数据源并列，列出 AxVisor 与 StarryOS 中相对基线变化超过 5% 的指标，默认显示最新一次构建当天的告警，可按时间范围或指定日期查看历史，并可从任一条告警跳到对应图表。页面在浏览器里读取 `benchmark/history.json`，该文件由 `scripts/test/ci_perf_pages.py` 在 Pages 构建时维护；`plugins/benchmark` 在构建后把页面同时发布到 `benchmark/index.html`，所以旧的目录地址 `/benchmark/` 也是同一份页面。

`src/lib/benchmark/` 是不依赖 React 的纯函数数据层：归一化历史数据、用例目录、基线对比、格式化、视图状态、跨来源总览、告警和 CSV 导出，测试用 `node --test` 运行。`src/components/benchmark/` 提供层级树导航、控制栏、跨来源总览、告警看板、概览、筛选、SVG 趋势图和表格；趋势图不引入图表库。`plugins/benchmark` 读取 `.github/ci/checks/benchmarks.toml`，把用例和 check、架构或板卡对应起来；`yarn test` 同时校验用例目录、清单和仓库目录一致。新增性能用例时，在 `src/lib/benchmark/catalog.js` 补一条目录项即可获得标题、分类和源码入口，不补也能显示；折线默认一个指标一张图，同一路径与单位下有多条折线就逐条拆开，只有目录项带 `aggregate` 的用例（重复采样轮次）才聚合成均值带，带 `disabled` 的用例不进入归一化后的数据。

## 部署

当前文档站点发布到 GitHub Pages：

- 站点地址：`https://rcore-os.cn/tgoskits/`

仓库已经配置 GitHub Actions 自动部署文档。Pages 工作流会在 `docs/` 目录中构建 Docusaurus 站点，并将生成的 `docs/build` 发布到 GitHub Pages。

## 如何贡献

欢迎为文档贡献内容，包括：

- 修改或新增 Markdown 文档
- 调整导航结构
- 修正文档中的命令和链接
- 优化页面样式和展示效果

常见流程如下：

1. 修改 `docs/docs/` 下的文档内容
2. 在 `docs/` 目录执行 `yarn start`
3. 本地预览
4. 提交 PR

## 许可协议

本文档站点属于 `rcore-os/tgoskits` 仓库的一部分。许可信息请参阅仓库根目录下的相关许可证文件。
