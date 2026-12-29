## 可发布 Cargo 补丁策略

涉及 `axbuild`、其构建输入或消费者时，按 [独立宿主工具库](../../rust-api-design/references/modules-and-dependencies.md#13-独立宿主工具库) 审查源码与数据边界，并核对当前精确提交的独立制品及公开 API 消费者编译日志。制品暂存与 `--no-verify` 本身不是独立编译证据；普通审查仍只读取远端 CI，不在本地运行该验证脚本。

拉取请求触及 `Cargo.toml`、`Cargo.lock`、已提交的 `.cargo/config`/`.cargo/config.toml`、依赖元数据、重复版本、第三方接口或跨依赖类型边界时，检查所有 `[patch]` 和变更的依赖来源。按来源是否能由本仓库或 crates.io 重现、工作区是否可发布来判断；存在 `[patch.crates-io]` 本身不阻塞。

允许但必须通过解析与发布检查的来源：

- 相对于声明清单或配置解析并规范化后仍位于当前仓库内的 `path`；
- crates.io 已发布的精确版本，包括普通依赖中的 `version = "=1.2.3"`，以及用该版本替代其他来源的注册表补丁。

以下情况阻塞：任意 `git`、绝对 `path`、逃逸仓库的相对路径、非 crates.io 注册表；元数据未解析到预期软件包、版本或来源；请求版本未发布；依赖统一破坏接口或类型语义；完整工作区发布演练失败。

发布软件包可使用 `{ path = "...", version = "..." }`，打包时 Cargo 使用 crates.io 版本要求；只有 `path` 的普通依赖对需要发布的软件包是阻塞项。根 `[patch]` 中的仓库相对路径自身不要求版本回退，但发布软件包的普通依赖声明仍然要求。

补丁若只为掩盖依赖方与工作区各自拥有的类型不一致，优先使用正常 crates.io 解析和显式边界：使用依赖公开类型；在边界添加软件包私有适配器；使用 `.map_err(...)`、`TryFrom`、封装新类型或扩展特征；未知错误码提供明确回退。根 `[patch.crates-io] ax-errno = { path = "components/axerrno" }` 的来源形态允许，并可在元数据与完整发布演练证明时统一发布依赖图；若目的只是让 `kbpf-basic` 错误与另一份本地错误类型隐式互换，则保留 `kbpf_basic::BpfError`/`BpfResult` 到 `LinuxError`/`AxError`/`AxResult` 的显式转换。

## 重复与重叠分析

每个进入详细审查的拉取请求必做。先建立意图指纹：标题、描述、议题、提交、变更的软件包/模块/测试/配置/持续集成/生成资产、公共接口、系统调用、错误码、协议、设备、运行器、功能，以及功能、修复、覆盖、重构、配置、持续集成、依赖元数据等语义声明。

先查当前基准分支是否已有等价或更新实现，再用多个意图指纹关键词搜索开放拉取请求；不能只搜标题。读取候选的意图、文件和差异后分类：

- 重复：同一问题或同一接口、测试、配置，无实质差异；
- 部分重叠：同一受影响范围，但互补、可排序或可拆分；
- 冲突风险：修改同一契约、运行器、生成资产或二进制接口，存在合并或语义冲突；
- 已被取代：基准分支或其他拉取请求更完整、更符合项目方向；
- 检查后无关：关键词命中但审阅后无关。

```bash
git grep -n -E '<relevant symbols|paths|commands>' origin/<base> -- <likely paths>
git log --oneline --decorate -- <likely paths>
gh pr list --state open --limit 200 --search '<symbol OR path OR issue keyword>'
gh pr view <related-pr> --json number,title,body,author,baseRefName,headRefName,isDraft,updatedAt,files,commits
gh pr diff <related-pr> --patch --color=never
git diff --name-only origin/<base>...origin/pr/<related-pr>
```

依赖另一拉取请求先落地时，在描述或审查中明确依赖前不得批准。重复或已被取代时请求修改，或中性说明应优先采用的基准实现或拉取请求。使用 `git diff origin/<base>...origin/pr/<pr>` 查看拉取请求补丁；只有检查陈旧分支影响时才用 `..`。除“新增应用受理”外，仅在用户要求关闭时，先执行 `gh pr comment <pr> --body-file comment.md`，再执行 `gh pr close <pr>`。
