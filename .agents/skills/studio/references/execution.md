## 验证与交付

按实际缺口选择最少且充分的验证。构建、QEMU、实体板、用户态交互和恢复分别报告，不用另一套镜像或相似测例替代目标证据。涉及新板、启动、驱动、系统调用或测试设计时触发对应技能。

运行过程中保留命令、配置、产物路径、日志、重试、人工接管和失败原因。需要导出时使用 `cargo xtask hardware export`，导出后检查 `report.json`、事件序号、计划历史和文件列表。证据归档前排除令牌、私钥和无关数据。没有真实结果不得宣称验收通过。配置任务交付实验名和入口。涉及实际执行时，交付内容至少包括最终配置、复现命令、实际结果、日志或证据位置、清理状态、未测范围和回退方法。

## 受管执行

使用[连接](connection.md)中的已安装程序，确保实例已启动。用 `hardware execute` 提交一条 xtask 操作，命令末尾的参数与项目 xtask 相同，返回运行 ID 和引用。例如以下两行分别适用于单次启动和计划内验证，按任务选择其一。

```sh
"$studio" hardware execute -- experiment run starry-shell
"$studio" hardware execute --plan "$plan" --node "$node" -- experiment run "$experiment"
```

请求返回只代表已经登记。用 `"$studio" hardware context "$uri" --json` 和 `.tgos/runs/$id/` 跟踪启动、交互及结束，核对 exit、canceled、实际日志和配置快照。发现 attachment_error 时只补关联，不能重新启动。纯体验时只观察提示符并保留会话。仅当任务需要智能体实际操作时，等待交互式客体就绪，用 `"$studio" hardware input --run "$id" --text $'uname -a\r'` 提交一次输入，检查回显后用 `"$studio" hardware release --run "$id"` 交还。需要结束本次受管任务时执行 `"$studio" hardware stop --run "$id"`，等待实际退出并检查清理状态。每次接管都要重新检查当前提示符。自动检查、人工控制和断线期间禁止重试写入。

直接执行的 xtask 构建和测试也会记录。已经产生运行时只用 `hardware node attach --plan "$plan" --node "$node" --run "$id"` 关联。离线脚本和外部工具按需以文件附上脱敏证据。未启动实例时不要把 CLI 输出当成已连接的 Web 控制台。
