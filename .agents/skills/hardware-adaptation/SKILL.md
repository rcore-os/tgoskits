---
name: hardware-adaptation
description: 在 TGOSKits 中进行硬件适配、板级移植、QEMU 或实体板测试、Studio 启动、SSH 转发、实验配置、运行编排和结果交付时使用。该技能负责从当前工作区发现真实能力，选择已有配置或创建隔离实验，并按证据完成验证。
---

# 硬件适配

本技能是 TGOSKits 硬件与 Studio 工作流的唯一操作入口。先确认当前 checkout、未提交修改、目标 OS、架构或板型、运行 server、实际连接、授权边界和验收条件。所有命令、配置和版本以当前 checkout 的实现为准，不凭技能文本假设不存在的能力。

## 触发与协作

用户只需描述目标，例如“打开当前工作区并运行最小 ArceOS QEMU 测试”。提到 Studio、远程工作区、SSH 转发、板卡、QEMU 交互、测试发现、实验配置、运行编排或硬件适配时，使用 `hardware-adaptation`。根据实际行为再触发 `test-quality`、`arch-platform-porting`、`board-linux-starry-debug`、`starry-test-suit`、`cross-kernel-driver` 或其他适用技能。技能名用于选择流程，源码、脚本、schema 和参考资料继续使用仓库中的相对路径。

Agent 负责计划、配置和进度更新。Studio 和 `cargo xtask` 只提供当前工作区的事实、执行入口和事件存储，不替 Agent 决定目标或把示例当作当前任务。

## 打开 Studio

先区分浏览器所在机器、工作区所在机器和板卡 server。

- 同机时在工作区根目录运行 `cargo xtask studio`。用输出的 `url` 检查页面。需要交给用户点击时，使用 `studio --json` 输出生成带 `#pair` 的短期链接，令牌只允许一次使用，页面配对后会自动清除。不要把令牌写入日志、截图、提交或导出文件。
- 工作区在远端且能操作浏览器主机时，在浏览器主机运行 `tools/hardware-kit/studio-ssh HOST /absolute/checkout [LOCAL_PORT]`。脚本使用现有 SSH 配置，建立回环转发并输出带一次性 `#pair` 令牌的可点击链接。Windows 用户优先获得一条不依赖仓库文件的 PowerShell 复制命令，命令负责 SSH 启动 Studio、建立转发和打开配对链接。用户已经检出仓库时才使用 `tools/hardware-kit/studio-ssh.ps1`。复用转发前核对主机、端口和工作区。
- 只能操作远端时，在远端运行 `cargo xtask studio`，向用户提供实际 SSH 别名和回环转发命令。连接链接中的令牌只短期有效，页面配对后会从地址栏删除。没有 SSH 别名或授权时不要猜测。
- 不关闭无关进程，不跳过主机密钥校验，不开放公网监听。端口冲突时选择空闲回环端口。已有实例改变浏览器映射前先确认会中断当前页面，再使用 `cargo xtask studio restart`。

每个 checkout 有独立 Studio 实例和工作区身份。页面中的运行、流程、动态记录和验收报告都按工作区隔离。实例状态异常时先查看工作区 `.tgos/studio/` 下的日志和状态，再决定是否重启。

## 发现测试与创建实验

先使用当前 OS 的真实入口和 `--help`。已有测例优先通过对应系统的测试列表发现，例如 `cargo xtask arceos test qemu --list`。需要模板时使用系统的 `config ls` 和配置查看命令核对实际字段。

新实验必须从选定的基础配置生成独立目录。当前实验入口包括：

```sh
cargo xtask experiment templates --os arceos
cargo xtask experiment create NAME --os arceos --preset qemu-aarch64
cargo xtask experiment clone NAME NEW_NAME
cargo xtask experiment list
cargo xtask experiment show NAME
cargo xtask experiment run NAME
```

只编辑 `.tgos/experiments/NAME/` 中属于该实验的文件。运行前检查展开后的配置、目标、架构和测试选择。不得为了实验改写项目原始 TOML、全局 ostool 配置或其他实验目录。运行记录在 `.tgos/runs/<id>/`，以 `run.json` 核对实际命令、来源、时间和退出状态。向用户返回工作区对应的运行引用，而不是把推测结果当作通过。

## 按单次运行选择实体板 server

板卡登记和运行选择分开处理。先查询实际 server 的板型，再把同一个 server 传给本次运行：

```sh
cargo xtask experiment boards --server local
cargo xtask experiment boards --server SERVER
cargo xtask experiment run NAME --server SERVER --board-type BOARD_TYPE
```

`SERVER` 使用当前 CLI 接受的本机或远程端点格式。省略 server 时才沿用项目已有配置。不要为了单次运行修改全局配置，不要在命令行放置凭据。远程 server 只执行用户已授权的查询和测试。交互板测必须复用同一受管作业，不能另开串口或用新的连接冒充原作业。

普通 QEMU 流程由 xtask 按运行需要管理隔离的服务目录。只有设备管理、板卡登记和交互作业需要可用的 ostool CLI 或设备服务，实际要求以 `cargo xtask hardware doctor --json` 和当前命令错误为准。

## 计划、并行流程与进度

涉及多步骤或并行任务时，先用 `cargo xtask hardware plan list --json` 查看当前工作区计划。新目标用计划 schema 创建，schema 位于 `tools/hardware-kit/spec/plan.schema.json`。计划节点使用稳定 ID、明确 `needs`、阶段和验收条件。并行节点保留分叉，汇合节点列出全部前置节点。修改计划提交完整的新版本，不把查询结果中的进度字段直接写回。

使用 `cargo xtask hardware node update` 更新节点状态和可核对的消息。状态必须反映真实进展，例如 `pending`、`running`、`waiting`、`blocked`、`verifying`、`completed`、`failed`、`skipped` 或 `superseded`。开始、等待、受阻、验证和结束都应更新。不要在消息中写入配对码、令牌或私密凭据。受管运行用 `node attach --run RUN_ID` 关联，普通前台输出用 `node attach --file FILE` 归档。

用户复制页面中的计划、节点或运行引用时，先在当前 checkout 执行 `cargo xtask hardware context '引用' --json`。核对工作区 UUID、计划版本、节点关系、替换关系和证据。引用属于其他工作区时停止套用，并提示目标路径。

## 验证与交付

按实际缺口选择最少且充分的验证。构建、QEMU、实体板、用户态交互和恢复分别报告，不用另一套镜像或相似测例替代目标证据。涉及新板、启动、驱动、系统调用或测试设计时触发对应技能。

运行过程中保留命令、配置、产物路径、日志、重试、人工接管和失败原因。需要导出时使用 `cargo xtask hardware export`，导出后检查 `report.json`、事件序号、计划历史和文件列表。证据归档前排除令牌、私钥和无关数据。没有真实结果不得宣称验收通过。交付内容至少包括最终配置、复现命令、实际结果、日志或证据位置、清理状态、未测范围和回退方法。

## 安全边界

不根据猜测执行持久烧写、复位、电源操作或开放网络监听。未知执行结果先查询状态，不自动重放。人接管设备时停止 Agent 写入，交还或断线后重新读取状态，未重新获权不得发送缓存输入。任何无法由当前工具确认的能力都标为未知并保留阻塞。
