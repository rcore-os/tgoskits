## 计划、并行流程与进度

涉及多步骤或并行任务时，先用 `cargo xtask hardware plan list --json` 查看当前工作区计划。新目标用计划 schema 创建，schema 位于 `tools/hardware-kit/spec/plan.schema.json`。计划节点使用稳定 ID、明确 `needs`、阶段和验收条件。并行节点保留分叉，汇合节点列出全部前置节点。修改计划提交完整的新版本，不把查询结果中的进度字段直接写回。

使用 `cargo xtask hardware node update` 更新节点状态和可核对的消息。状态必须反映真实进展，例如 `pending`、`running`、`waiting`、`blocked`、`verifying`、`completed`、`failed`、`skipped` 或 `superseded`。开始、等待、受阻、验证和结束都应更新。不要在消息中写入配对码、令牌或私密凭据。受管运行用 `node attach --run RUN_ID` 关联，普通前台输出用 `node attach --file FILE` 归档。

用户复制页面中的计划、节点或运行引用时，先在当前 checkout 执行 `cargo xtask hardware context '引用' --json`。核对工作区 UUID、计划版本、节点关系、替换关系和证据。引用属于其他工作区时停止套用，并提示目标路径。

## 开发执行顺序

先准备开发配置和可见计划，随后开始改代码。以“开发 3588 网卡驱动”为例，先从现有板型、设备树、芯片标识、总线、系统配置和已登记设备识别目标，不能仅据 SoC 推断网卡。按工作内容使用 `cross-kernel-driver`、`arch-platform-porting`、`board-linux-starry-debug` 等技能。将板型与构建目标保存为独立实验。标明现有支持、待补能力以及能在 QEMU 和真板分别验证的行为。板卡不足时标注阻塞，继续独立的实现和可执行检查。

参考 `tools/hardware-kit/examples/qemu-input.json` 的结构，把实际目标的计划写入 `.tgos/plans/`。按 Stepdown Rule 组织代码，入口先说明流程，下层函数按调用顺序展开，一个函数保持一个抽象层次。

```sh
"$studio" hardware plan check "$file"
"$studio" hardware plan create --file "$file"
"$studio" hardware node update --plan "$plan" --node "$node" --status running --message "$message"
```

已有计划按需要用 `hardware plan apply --file "$file"` 更新。每轮验证在执行前切到 verifying，将真实运行关联到节点，结束后根据证据更新。测试失败时记录原因、修复和新一轮运行，前置未满足时不标记后续验收完成。用户可以旁观整个过程。
