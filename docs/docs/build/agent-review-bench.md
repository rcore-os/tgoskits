---
sidebar_position: 14
sidebar_label: "评审基准"
---

# 评审基准

`cargo xtask agent-review-bench` 把一个历史 PR 还原成只有两次提交的临时仓库。评审者看补丁，独立评分会话只看已知问题和候选问题。这样可以分别测出“有没有发现”和“发现后有没有要求修改”。

评审只读源码。即使补丁直接修改 `apps/**`，也不能启动应用、运行测试、构建镜像或连接设备。正常在线审查允许的应用验证例外在这里不生效。准备阶段可能从用例指定的远端获取缺少的 Git 提交，模型客户端仍需要可用的推理服务。请只提供可以交给所选模型查看的源码。

## 1. 跑一轮

从 TGOSKits 根目录执行。先用 `list` 看题目，用 `check` 校验所有用例、历史提交、变更行和参考配置。这两步都不调用模型。

```bash
cargo xtask agent-review-bench list
cargo xtask agent-review-bench check
cargo xtask agent-review-bench run --pr 3597 --min-blocking-recall 100
```

`--case <ID>` 和 `--pr <NUMBER>` 可以重复指定，取并集。省略时依次回放全部用例。每次评审和评分的超时由 `--timeout-secs` 单独控制，默认 1800 秒。

### 1.1 对照本机 Linux

给每份参考资料取一个名称，用大写英文字母、数字和下划线。路径指向本机 Git 工作树根目录。版本可填完整提交、标签或分支，省略时固定到启动时的 HEAD。

```bash
export AGENT_REVIEW_REF_LINUX="$HOME/linux-src"
export AGENT_REVIEW_REV_LINUX=v7.1
# 第二个名称也可指向另一份仓库
export AGENT_REVIEW_REF_OTHER="$HOME/other-src"
cargo xtask agent-review-bench check
```

只需 Linux 时省去第二个目录。每份源码按解析出的提交执行 Git 归档，不包含本机未提交内容、Git 历史和嵌套仓库内容。移除项目指令和指向外部的符号链接。源码快照放在合成仓库的 `.agent-review-context/refs/linux/` 等目录，文件在 Unix 上设为只读。目录和清单不进入提交或补丁。评审之间复用本轮快照，结束后清理，准备时需预留解包空间。

`.agent-review-context/references.json` 给出小写名称到完整提交的映射。需要判断兼容性时，沿源码入口查到决定结果的辅助函数，在总结中注明版本、文件、符号和关键分支。参考源码仅作证据，问题必须落在被审仓库。路径无效、版本不存在或只设版本未设目录时，在调用模型前失败。没有任何参考配置时仍可运行，缺失的对照依据应明确说明。

### 1.2 比较两版技能

两轮用相同的题目、模型和参考提交。先把候选技能提交到本地，确保 `HEAD` 包含改动。示例假设本机已有名为 `deepseek` 的 Codex profile，模型名和评分模型请按实际服务填写。

```bash
export AGENT_REVIEW_REF_LINUX="$HOME/linux-src"
export AGENT_REVIEW_REV_LINUX="$(git -C "$AGENT_REVIEW_REF_LINUX" rev-parse HEAD)"
baseline=$(git rev-parse origin/dev)
candidate=$(git rev-parse HEAD)
for revision in "$baseline" "$candidate"; do
  cargo xtask agent-review-bench run \
    --agent codex --profile deepseek --model deepseek-flash \
    --grader-model gpt-6.3-astra --reasoning-effort high \
    --skills-rev "$revision" --pr 3597 --pr 3620 \
    --output "target/agent-review-bench/$revision"
done
```

`--skills-rev` 从指定提交同时取 `AGENTS.md`、`CLAUDE.md` 和 `.agents/skills/`，省略时使用当前工作树。两侧使用同一套指令，Claude Code 使用等价的 `.claude/skills/`。合成提交只保留中性说明，同时排除现行 `tools/agent-review-bench/` 和历史 `scripts/agent-review-bench/` 下的题目、历史分析及答案。评审者通过 Codex 的 `$review-single-pr offline-benchmark` 或 Claude Code 的 `/review-single-pr offline-benchmark` 进入。

`AgentRunner` 每次启动评审都单独传入静态限制。Codex 在技能调用前收到这段要求，Claude Code 通过 `--append-system-prompt` 接收，斜杠命令仍是完整的单独参数。这条提示与仓库内的离线约定同时生效，包含分阶段、最终复核和修复对照。评审应读入口、配置和断言，明确哪些运行结果没有验证。提示词用于约束模型行为，不能代替进程隔离。需要强制限制可执行程序时，仍应在受限环境中运行客户端。

`--agent` 支持 `codex`（默认）和 `claude`。省略 `--model` 时沿用客户端设置。评审和评分默认用同一客户端及参数，但进程和目录隔离。传 `--grader-model` 或 `--grader-profile` 时独立解析评分模型与配置，未设置的字段用客户端默认值。两个 profile 参数仅适用于 Codex。推理强度默认 `high`。

### 1.3 检查已修复版本

确认某个单父提交完整修复了所选题目的全部已知问题后，将其完整 SHA 传给 `--control-head`。例如下方是该 PR 最终合入的修复。

```bash
cargo xtask agent-review-bench run --pr 3597 \
  --control-head 79fe50912188a2067acfe85d2a0b1c706cb39c96
```

该模式一次只接受一道题，审查修复提交相对其父提交的差异。工具核实目标文件仍被修改，是否真正修复需要事先人工确认。再次报告同一缺陷时命令失败。对照不计入召回，不能与召回门槛同时使用。

### 1.4 分阶段复核

单次审查中，某个入口的正常结果很容易盖过另一个调用方或某个失败出口。想检查这些遗漏发生在哪里时，加上 `--staged`。这项实验复用同一版 `review-single-pr` 和同一个评审模型，仍由独立的评分会话评分。常规回放默认一次审查，不产生分阶段调用的成本。旧版技能缺少 `references/stages.md` 时显式报错。

```bash
cargo xtask agent-review-bench run --staged \
  --agent codex --profile deepseek --model deepseek-flash \
  --grader-model gpt-6.3-astra --skills-rev HEAD \
  --min-recall 100 --min-blocking-recall 100
```

下图展示每类会话能看到的输入。草稿供最后复核用，已知问题只在报告完成后进入评分。

```mermaid
flowchart LR
    diff[同一份补丁和只读参考源码] --> local[按文件分组检查实现]
    diff --> integration[整体检查调用方与跨层契约]
    diff --> design[检查职责分配与维护成本]
    diff --> tests[独立检查验收办法]
    local --> verify[回到补丁核实每条意见]
    integration --> verify
    design --> verify
    tests --> verify
    verify --> report[唯一的最终审查]
    report --> grader[独立评分]
    expected[已知问题] --> grader
```

箭头表示资料流向。每题依次启动独立会话。各取证会话互相看不到草稿。最后一个评审会话先独立读补丁，再对照全部草稿复核，可以补充、合并或撤回意见。每次都应用同一套隔离和超时限制。每题只对最终 `review.json` 评分一次。草稿命中但最终未报告仍算漏报。不会根据成绩选择草稿、改判或补跑。Codex 的成功命令中必须能看到阶段文件名和返回的任务字段，最终复核还必须观察到草稿文件名及问题字段。命令记录只能证明内容曾被读取。Claude 没有逐命令证据。阶段失败保留已有产物并返回失败，修正后用新的输出目录重跑。

分组仅用合成仓库的 `git diff --numstat -z --no-renames bench-base..HEAD`。每个文件按增删总行数计权，小文件及二进制文件至少计 80。将累计权重按每组 800、最多 12 组均分，按各文件的权重中点分组。保留完整文件和原顺序，跳过空组。每题另有跨层、设计、测试和复核各一次，总计 5 到 16 次评审，外加一次独立评分。提交较大时请预留时间和推理用量。比较不同模式时同时报告成本，不能把分阶段成绩当成单次调用的能力。

每题的 `stages/plan.json` 保存分组和任务顺序。按序号打开 `stages/<序号>/review.json` 查看草稿，最后一阶段直接写题目目录的最终审查。各阶段的 `usage.json` 记录耗时和用量。题目级用量求和，显式读取路径取并集，某阶段缺少的指标整体记为未知。

长草稿的命令输出可能被截断。最终阶段的 `stage.json` 额外提供 `verification_index()` 生成的 `by_file` 索引。它只使用草稿中的路径、位置、暂定级别和标题，用两个下标定位到原文。复核者可以按文件逐条核销，单独检查成立的非阻塞建议。索引和全文只对最终复核开放，任何一条都需要回到代码确认。题库答案、原始 PR 身份、以往的评分与终稿均不进入索引。

### 1.5 用同一批草稿比较复核方法

当草稿已经指出问题，最终报告却撤回了它，重新生成所有草稿会同时改变取证和判断。保留上次完整分阶段回放的输出目录，把它传给 `--drafts-from`。用相同的参考源码环境变量和题目选择，只更换复核技能版本，就能单独观察最后这一步。

```bash
cargo xtask agent-review-bench run --staged \
  --drafts-from target/agent-review-bench/original \
  --output target/agent-review-bench/verify-only \
  --agent codex --profile deepseek --model deepseek-flash \
  --grader-model gpt-6.3-astra --skills-rev HEAD \
  --min-recall 100 --min-blocking-recall 100
```

`DraftSource` 从原始 `summary.json` 读取来源信息，要求原技能已经固定提交，参考库名称与提交一致，每题的基准和被审提交相同。`stages::review` 从补丁重新生成分组，逐项核对任务与路径。复核只接收每个阶段的结构化草稿，不读取旧的最终报告和评分。历史 Codex 产物若没有阶段读取记录，或来源本身已经复用了草稿，不能作为输入。请使用保留原样的本地可信产物，这些检查不能鉴别被人改写的草稿。

新目录的 `summary.json` 用 `frozen_drafts` 单列原始时间、技能提交、参考版本和评审配置。原计划完全相同时，复用的草稿保存在对应阶段，只有新执行的复核记录 `usage.json`。本轮审查用量只含这一次调用，之后另行独立评分。报告注明「固定草稿复核」，整套技能从头取证的能力仍需完整回放验证。

### 1.6 独立检查状态与职责

如果各份草稿都在讨论同一条主流程，单独修改复核方法可能仍找不到遗漏。用 `--staged --cross-check` 在复核前追加三次互相独立的检查。若补丁还涉及 Rust 析构声明，额外检查一次隐式退出。每次只研究一类问题。普通回放默认不增加这笔用量。

| 任务 | 要说明的证据 |
| --- | --- |
| `concurrency` | 从合法初始状态出发，交错执行能否得到任一合法串行顺序的结果 |
| `recovery` | 每个操作生效前后的拒绝和失败会留下什么，谁负责继续处理 |
| `structure` | 重复的决定分散在哪些位置，测试是否能直接验证生产定义 |
| `destruction` | 仅在命中时检查。构造中途退出和正常释放是否给下一位使用者相同的保证 |

当所选技能提供 `destruction.md` 时，`destructor_changes()` 在合成补丁中使用 Git 的 `-G` 查找增删行含 `impl … Drop for` 或 `fn drop(` 的 Rust 文件。全部匹配路径合为一次独立检查，包含删除的声明。这只是分配任务的线索，无法覆盖宏展开、仅修改函数体等情况。未匹配时仍按常规流程检查生命周期。

从头执行共 8 到 20 次评审。配合 `--drafts-from` 从基础分阶段回放追加检查时，`load_drafts()` 要求原始分组与基础任务全部匹配，不能选择其中一部分。复用的基础草稿保持不变，新增取证和最终复核都用当前指定的技能版本并计入消耗。来源已经包含交叉检查时必须保留 `--cross-check`。无论哪种方式，评分器只接收一份最终报告。

如果分两次生成了基础草稿与追加检查，复测时同时给出原始目录和追加目录。计划完全相同时，下面的命令只重新运行最终复核及独立评分。若原计划已有三项交叉检查，新计划唯一的变化是在复核前增加析构检查，`same_or_extended()` 允许保留原计划的全部草稿，再执行新增检查和最终复核。三次调用的参考环境默认保持一致。示例中的两个输入目录分别由 `--staged` 和 `--staged --cross-check --drafts-from target/agent-review-bench/original` 产生。

```bash
cargo xtask agent-review-bench run --staged --cross-check \
  --drafts-from target/agent-review-bench/original \
  --checks-from target/agent-review-bench/added \
  --output target/agent-review-bench/reconcile \
  --agent codex --profile deepseek --model deepseek-flash \
  --grader-model gpt-6.3-astra --skills-rev HEAD \
  --min-recall 100 --min-blocking-recall 100
```

`--checks-from` 会核对原始时间、评审配置、技能提交、每题快照和任务计划，并逐份比较追加时保存的基础草稿。另一个批次、改过的输入、缺少任一阶段的记录都会被拒绝。汇总的 `frozen_drafts` 和 `frozen_checks` 分别保存两次来源。对比时分别报告来源版本、复用数量和新执行次数。

### 1.7 复核时补充依赖源码

草稿对外部接口的行为有分歧时，可以单独测量补充参考资料的影响。保留生成草稿时的全部参考环境变量和版本，给新资料另取名字，再在复核命令中显式声明 `--additional-ref <名称>`。例如已有一份按包名和版本组织的依赖源码 Git 仓库，可以在上一节的复核命令前设置以下变量，并在命令中添加 `--additional-ref CRATES`。

```bash
export AGENT_REVIEW_REF_CRATES="$HOME/workspace-vendor"
export AGENT_REVIEW_REV_CRATES="$(git -C "$AGENT_REVIEW_REF_CRATES" rev-parse HEAD)"
```

该选项要求 `--drafts-from`，多个名称分别声明。仅新执行的会话能读到补充资料。`Versions::original_references` 从本次清单的副本中扣除新增名称，`DraftSource::open` 再与每个来源逐项比对。缺少资料、重复声明、替换或移除原版本、未声明的新增资料都会失败。第一次从头运行时直接设置环境变量即可。

汇报时分别注明本轮 `inputs.references` 和来源清单。资料不同的两轮不能用来单独判断提示词的效果。对照历史补丁时要确认锁文件中的版本和来源。例如 Cargo 归档可对照 `.cargo-checksum.json` 中的包校验值，当前仓库里同名的另一个版本不能代替被审提交的实际依赖。

## 2. 新增题目

每个用例放在 `tools/agent-review-bench/cases/*.toml`。`expected.path` 和行号对应历史 `head` 的实际变更，仓库后续迁移目录时不要改写它们。示例如下。

```toml
id = "example-pr"
pr = 123
title = "Example"
remote = "https://github.com/owner/repo.git"
base = "<40-char SHA>"
head = "<40-char SHA>"
source = "historical PR snapshot"

[[expected]]
id = "missing-validation"
path = "crate/src/lib.rs"
line = 42
severity = "major"
description = "Expected review finding"
```

固定当时的合并基点与被审提交。逐项确认缺陷由这段差异引入，给出可达反例和 HEAD 侧变更块内的锚点。不同原因即使在同一行也拆开评分。用例与问题 ID 各自全局唯一。只依赖线上讨论、后续提交或基准已有的缺陷留在分析记录里。

## 3. 读懂结果

默认产物位于 `target/agent-review-bench/<时间>/`。可用 `--output` 另选新目录，避免把不同轮次混在一起。根目录的 `inputs.json` 固定参考提交和技能版本，`summary.json` 汇总客户端、参数、逐题结果和门槛。每题都有以下三个文件。

| 文件 | 内容 |
| --- | --- |
| `review.json` | 原始总结和带严重级别的候选问题 |
| `grade.json` | 每项已知问题对应的候选下标和判定依据 |
| `result.json` | 提交对、得分、评审与评分耗时、评审用量和可观察到的资料读取路径 |

`--min-recall` 按找到同一根因的数量除以全部已知问题数。`--min-blocking-recall` 只考察已知 critical 和 major，且至少一条匹配意见也必须判为 critical 或 major。两者均接受 0 到 100，低于任何已设门槛时先保存结果再返回失败。没有阻塞样本时阻塞召回为 null。对照的 `repeated_claims` 表示在已修复提交上重复提出的已知问题。`extra_findings` 仅表示没有匹配已知问题，需要另行核实。

`telemetry` 记录客户端报告的输入、其中的缓存命中以及输出令牌。Codex 从成功的只读命令中提取显式路径，未观察到读取补丁时本题不计分并返回错误。命令中出现路径不能证明模型理解了内容，自动注入和间接读取也可能未被记录。Claude 的结构化结果没有逐条读取记录，缺失指标为 null。原始命令流只保留在临时目录。

新增应用受理和中文总评分别按仓库内的 `tools/agent-review-bench/app-admission.md` 与 `review-writing.md` 独立模拟。五天样本、去重理由及验收计划见同目录的 `review-study.md`，逐题结果见 `review-results.md` 和 `review-staged.md`。
