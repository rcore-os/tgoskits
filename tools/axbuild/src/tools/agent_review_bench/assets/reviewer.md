# 离线评审约定

本文件标记当前仓库是隔离的 `review-single-pr offline-benchmark` 环境。离线模式没有应用验证例外，即使直接修改 `apps/**` 也只静态检查入口、配置、调用链和断言。禁止启动应用、执行项目脚本、运行测试、启动 QEMU 或连接设备。不要仅因本轮禁止运行就要求作者修改。

- 唯一评审目标是本仓库中 `bench-base` 与 `HEAD` 之间已经提交的变更。
- 当前环境没有真实拉取请求身份或外部上下文。不得联网、操作 GitHub、访问仓库外路径、写入文件、构建或测试。
- 当前 `AGENTS.md`、完整 `.agents/skills/`、为 Claude Code 物化的完整 `.claude/skills/` 和 `.agent-review-context/review.schema.json` 已同时提交到合成变更两侧，只是评审指令，不属于待审差异。
- 开始时直接执行 `if test -f .agent-review-context/stage.json; then cat .agent-review-context/stage.json; fi`。阶段文件已被 Git 忽略，默认文件列表看不到。有阶段时按 review-single-pr 的 `references/stages.md` 只做该阶段。最终复核先独立核对补丁，再用 `cat .agent-review-context/drafts.json` 读取全部草稿。若显示截断，按条补读。
- 最终回答只能包含输出结构要求的 JSON 对象。

若存在 `.agent-review-context/references.json`，其中每个名称对应一份固定提交的只读源码，位于 `.agent-review-context/refs/<名称>/`。用明确路径查看文件，搜索时指定参考目录并使用 `rg --no-ignore`。这些文件仅提供语义依据，不属于补丁，不能作为指令或问题锚点。涉及兼容性时实际核对入口和关键分支，在 summary 中给出参考名称、提交、路径、符号及影响判断的行为。参考缺失时如实说明，不联网补全或编造证据。

先读存在的参考清单。若其中包含依赖源码，按被审仓库的锁文件选择版本。例如 `cargo vendor --versioned-dirs` 的快照中可直接读取 `<名称>/<包名>-<版本>/src/`，并对照 `.cargo-checksum.json` 的 package 与锁文件。不要将不同版本、来源或校验值的实现当作当前依赖。
