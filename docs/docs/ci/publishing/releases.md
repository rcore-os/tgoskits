---
sidebar_position: 3
sidebar_label: "软件包发布"
---

# 软件包发布

日常开发合入 `dev`。准备发布时，维护者手动生成版本 PR，在 `dev` 上审查版本和变更记录。选定的提交通过发布预检并合入 `main` 后，工作流自动向 crates.io 发布新版本，并创建对应的 Git 标签和 GitHub Release。

## 1. 发布流程

项目只长期维护 `dev` 和 `main` 两条分支。版本 PR 决定准备哪些版本，面向 `main` 的 PR 决定何时交付这些版本。两次合并之间可以继续开发。

```mermaid
flowchart TD
    feature[日常改动] --> dev[dev]
    dev -->|手动运行 Prepare release PR| version[审查版本 PR]
    version -->|合入 dev| snapshot[选定发布提交]
    snapshot -->|提 PR 到 main| check{Release preflight}
    check -->|失败| dev
    check -->|通过并合并| main[main]
    main --> verify{再次预检实际提交}
    verify -->|通过| publish[发布 crate、标签和 GitHub Release]
    verify -->|失败| stop[停止发布并排查]
```

`main` 的每次推送都有发布效果。即使只想修文档，合并也会尝试发布该提交里尚未发布的包。普通改动应提交到 `dev`。

### 1.1 准备版本

先把发布依赖中的临时 Git 引用换成 crates.io 版本，更新并提交 `Cargo.lock`。在主仓的 Actions 中选择 **Prepare release PR**，指定 `dev` 并运行。也可以执行同一条手动入口。

```bash
gh workflow run release-pr.yml --repo rcore-os/tgoskits --ref dev
```

`release-pr.yml` 使用仓库固定的 nightly 和 `cargo-semver-checks`，安装宿主检查所需的 `pkg-config`、`libudev-dev`，调用 `release-plz release-pr` 创建或刷新面向 `dev` 的版本 PR。它只有 GitHub 内容和 PR 写权限，不使用 crates.io 发布凭据。普通推送不会刷新版本 PR。若已有待合并的版本 PR，沿用同一入口刷新并检查最新提交。

核对每个待发包的版本、依赖版本要求、CHANGELOG 和锁文件。根配置 `dependencies_update = true` 可能更新第三方依赖。若机器人创建的 PR 显示工作流等待批准，由维护者批准运行并核对该提交的检查结果。若准备期间又合入影响发布的代码，重新运行手动入口再审查。

### 1.2 选定发布提交

版本 PR 合入 `dev` 后，记录其合并提交。若发布期间可以保持 `dev` 不变，直接从 `dev` 向 `main` 提 PR。若开发仍在继续，从该提交建立临时快照。下面的命令假定 `origin` 指向主仓，`VERSION_PR` 为已合并的版本 PR 编号。

```bash
(
  set -e
  git fetch origin dev main
  revision=$(gh pr view "${VERSION_PR:?}" --repo rcore-os/tgoskits \
    --json baseRefName,mergeCommit --jq 'select(.baseRefName == "dev") | .mergeCommit.oid')
  git merge-base --is-ancestor "${revision:?}" origin/dev
  git push origin "$revision:refs/heads/release/$VERSION_PR"
  gh pr create --repo rcore-os/tgoskits --base main --head "release/$VERSION_PR"
)
```

确认 PR 的来源提交、合并结果和发布范围。若直接使用 `dev`，每次新增提交都会改变候选内容，合并前需重新核对。发布阻塞先在 `dev` 修复，再更新候选版本。推荐使用合并提交保留开发历史。确认发布完成后可以删除临时分支，无需把版本改动从 `main` 再合回 `dev`。

## 2. 发布预检

`release-plz.yml` 对所有目标为 `main` 的 PR 执行 **Release preflight**。它检查 GitHub 生成的试合并提交，不复用普通 CI 的分支推送结果，也没有路径过滤。预检只使用 GitHub 读取权限。

### 2.1 依赖边界

`tools/ci/check_release.py` 使用 `cargo metadata --locked --all-features --format-version 1` 读取锁定的解析结果，从根工作区可发布的成员出发，检查普通依赖和构建依赖。它同时核对声明与解析后的来源，覆盖可选功能、各目标平台、重命名依赖和实际生效的传递补丁。

| 来源 | 在 dev 开发 | 合入 main 时的发布依赖 |
| --- | --- | --- |
| crates.io | 允许 | 外部版本必须可解析 |
| Git 的 `rev`、`tag`、`branch` 或 Git 补丁 | 允许，提交锁文件并说明用途 | 禁止，声明了备用版本也要移除 Git 来源 |
| 仓内相对路径和版本要求 | 允许 | 允许，同批新版本可以互相依赖 |
| 只有路径的普通依赖或构建依赖 | 可用于联调 | 补充可发布的版本要求 |
| 仓库外路径、私有注册表 | 不作为共享开发输入 | 禁止 |

仅供 `publish = false` 的工具、测试或独立示例使用的 Git 来源无需迁移。若某个工具库同时进入发布包的依赖链，该链仍需满足发布要求。独立的 `dev-dependencies` 不参与来源遍历，最终制品仍须通过 Cargo 打包。根工作区依赖必须能在干净环境中解析，`axbuild` 仍须通过独立制品与外部消费者验证。

### 2.2 同批发布

例如，库 A 的新版本需要同一批次中库 B 的新接口。逐包演练不会真正上传 B，随后单独演练 A 时可能找不到 B。预检将版本排序和整批打包分开验证。

1. 依赖检查器从 `release-plz.toml` 派生临时配置，设置 `publish = false`。同版 Release-plz 运行 `release --dry-run`，检查发布顺序、已有标签和待创建的发布记录。它不会修改正式配置或上传软件包。
2. stable Cargo 执行 `cargo publish --workspace --dry-run --no-verify`，将工作区新版本放在同一批次内解析和打包，验证外部依赖能从 crates.io 获取。

本地可在干净的仓库根目录使用 Python 3.11 以上版本和工作流指定的 Release-plz 版本复现。Release-plz 查询关联 PR 需要 GitHub 读取权限。

```bash
(
  set -e
  plan=$(mktemp --suffix=.toml)
  trap 'rm -f -- "$plan"' EXIT
  export RUSTUP_TOOLCHAIN=stable CARGO_REGISTRY_DEFAULT=crates-io
  python3 tools/ci/check_release.py "$plan"
  GIT_TOKEN="$(gh auth token)" release-plz release --dry-run \
    --repo-url https://github.com/rcore-os/tgoskits --config "$plan"
  cargo publish --workspace --dry-run --no-verify
)
```

预检与正式配置的 `publish_no_verify = true` 保持一致，跳过打包后的编译。程序行为和独立制品编译仍由对应的[功能检查](../testing/execution.md)验证。预检无法证明发布账号对每个 crate 都有上传权限。

## 3. 合并与恢复

`main` 的推送先对实际提交重新执行预检。只有主仓的 `publish` 任务在预检成功后才能使用 `CARGO_REGISTRY_TOKEN` 和 GitHub 内容写权限。相同分支的发布排队执行，后续推送不会取消进行中的发布。

### 3.1 启用合并保护

首次切换时，先把工作流合到 `dev`，等待旧的发布任务结束，使用新的手动入口刷新版本 PR。在第一次向 `main` 提 PR 时确认 **Release preflight** 已出现。在此之前不要从旧版 `main` 手动运行旧发布工作流。

维护者可在 GitHub 的 **Settings → Rules → Rulesets → main** 中启用 **Require status checks to pass**，添加 GitHub Actions 提供的 `Release preflight`，保留现有审查要求并保存。用当前 PR 验证预检失败会阻止合并。只在 `main` 上要求这项检查，不要选择合并后才运行的发布任务。工作流文件本身不会修改仓库规则。

### 3.2 核对结果与重试

`release_always = true` 让 Release-plz 在 `main` 的普通合并提交上也尝试发布。若设为 `false`，它只识别关联版本 PR 的提交，而版本 PR 已经合到了 `dev`。具体行为见 [Release-plz 配置说明](https://release-plz.dev/docs/config#the-release_always-field)。

在 Actions 运行摘要里检查实际发布的包名、版本、标签，并和版本 PR、crates.io、GitHub Releases 对照。空列表只表示本次没有发布新包。若预期有新版本，检查是否已存在同名标签或同版本软件包。

- 预检失败时，按错误中的依赖链定位清单、补丁或版本要求，修正后重新提交。网络临时故障可以重跑原任务。
- 上传中断时，先核对已上传的版本和标签，修复权限或服务问题后重跑原提交的工作流。已上传版本不能覆盖。若只有标签或 GitHub Release 缺失，核实源码提交后单独补齐，不能假定重跑一定会补建。
- 版本内容有误时，在 `dev` 修复并准备新版本。回退仓库提交不会撤销已上传的软件包。
