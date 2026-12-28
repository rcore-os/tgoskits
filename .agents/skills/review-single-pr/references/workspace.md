## 工作树

获取拉取请求和基准分支，然后在分离状态工作树中审查：

```bash
repo_root="$(git rev-parse --show-toplevel)"
repo_parent="$(dirname "$repo_root")"
review_wt="$repo_parent/$(basename "$repo_root")-review-pr<pr>"
git fetch origin '+refs/pull/<pr>/head:refs/remotes/origin/pr/<pr>' '+refs/heads/*:refs/remotes/origin/*'
git worktree add --detach "$review_wt" origin/pr/<pr>
```

已有工作树仅在无改动且位于当前拉取请求提交时复用：

```bash
git -C "$review_wt" status --short
git -C "$review_wt" rev-parse HEAD
git rev-parse refs/remotes/origin/pr/<pr>
```

陈旧且无改动时无损更新；有本地改动时新建工作树或询问用户。禁止修改或回滚用户主工作树。并行审查不同拉取请求时使用不同工作树；同一检出目录内不得并发运行多个 StarryOS QEMU 用例。

## 合并冲突

仅在用户明确要求，或审查没有其他阻塞问题、本应 `APPROVE` 且当前 `mergeStateStatus=DIRTY`、`maintainerCanModify=true` 时修复。修复并推送、对新提交重新执行持续集成门禁和日志分析前不得批准。

只有 `reviewDecision=APPROVED` 才代表当前汇总批准。历史 `APPROVED` 审查只能作为上下文；汇总批准为空、为 `CHANGES_REQUESTED`，或仍有未解决讨论时，冲突修复只能做不提交的本地演练，除非用户明确要求推送修复。

先刷新拉取请求元数据、审查和远端当前提交。`mergeStateStatus=UNKNOWN` 时等待并重查。`DIRTY` 且 `maintainerCanModify=false` 时不得修复：用户明确要求处理冲突时提交 `REQUEST_CHANGES`，说明作者需合并或变基到最新基准分支，并建议启用“允许维护者修改”；否则在正文或总结中记录限制。`DIRTY` 且可修改时使用独立冲突工作树，并确认派生仓库分支仍等于 `headRefOid`。

```bash
gh pr view <pr> --json number,baseRefName,headRefName,headRepositoryOwner,headRefOid,mergeStateStatus,maintainerCanModify,reviewDecision,reviews
gh api --paginate "repos/<owner>/<repo>/pulls/<pr>/reviews?per_page=100"
git fetch origin '+refs/pull/<pr>/head:refs/remotes/origin/pr/<pr>' '+refs/heads/<base>:refs/remotes/origin/<base>'
git ls-remote "https://github.com/<head-owner>/<repo>.git" "refs/heads/<headRefName>"
git worktree add --detach "$conflict_wt" origin/pr/<pr>
git -C "$conflict_wt" merge --no-ff --no-commit "origin/<base>"
git -C "$conflict_wt" diff --name-only --diff-filter=U
```

在分离状态的冲突工作树中，暂存区第 2 阶段（`ours`）是拉取请求，第 3 阶段（`theirs`）是基准分支；不清楚时使用 `git show :1:<path>`、`:2:`、`:3:`。按拉取请求意图和当前基准语义解决，禁止简单保留两边或复活基准分支已替换的接口。拉取请求 #837 是参照：保留 `/proc/kallsyms` 功能，但适配 `SeqObject` 与 `SpecialFsFile::new_regular_with_perm`，并同时保留 `ktracepoint`/`ksym`、`.tracepoint`/`.kallsyms` 等独立改动，而不是恢复旧 `SeqFile`。

提交修复前只运行冲突标记扫描和差异卫生检查，不运行格式化、构建、clippy、测试、QEMU、元数据、打包或发布演练。解决 `Cargo.lock` 冲突时先处理其他文件，再由 Cargo 重新生成，禁止手工拼接；重新生成属于冲突解法，不作为本地验证证据。

```bash
rg -n '<<<<<<<|=======|>>>>>>>' <conflicted-files>
git -C "$conflict_wt" diff --check
git -C "$conflict_wt" add <resolved-files>
git -C "$conflict_wt" commit
```

推送前确认合并提交第一父节点仍是当前 `headRefOid`，并再次执行 `git ls-remote`。远端变化时停止并重新审查。只能普通推送，禁止强制推送：

```bash
git push https://github.com/<head-owner>/<repo>.git HEAD:<headRefName>
```

推送后刷新拉取请求，重新判断新增应用受理条件，继续审查时对新 `headRefOid` 完整重跑“当前提交持续集成前置门禁”，按新提交的证据重新分类跳过和覆盖缺口。不得在新提交散列值上运行本地验证来替代持续集成；只有新提交直接改变 `apps/**` 可运行应用且缺少同应用、同目标的持续集成执行时，才适用应用运行例外。冲突消失后，`BLOCKED` 或 `UNSTABLE` 仍可能由持续集成或审查状态导致，不能仅据此判定冲突修复失败。只做冲突演练时不得推送或提交审查；记录拉取请求、批准状态、冲突文件、语义解法、差异卫生结果和未修改 GitHub 的事实，然后清理工作树。
