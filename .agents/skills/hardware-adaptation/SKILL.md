---
name: hardware-adaptation
description: 用户希望展示 TGOSKits 系统或应用的运行效果、亲自试用时，准备实验配置，按用户平台提供一条打开 Studio 的命令，由用户点击“运行”启动目标。也用于硬件适配、板级移植、QEMU 或实体板测试、Studio 启动、SSH 转发、实验配置、运行编排和结果交付。
---

# 硬件适配

本技能是 TGOSKits 硬件与 Studio 工作流的唯一操作入口。先确认当前 checkout、未提交修改、目标 OS、架构或板型、运行 server、实际连接、授权边界和验收条件。所有命令、配置和版本以当前 checkout 的实现为准，不凭技能文本假设不存在的能力。

## 触发与协作

用户只需描述目标，例如“展示一下 StarryOS 的运行效果”或“运行最小 ArceOS QEMU 测试”。前者按下节准备实验，后者按要求执行测试。根据实际行为再触发 `test-quality`、`arch-platform-porting`、`board-linux-starry-debug`、`starry-test-suit`、`cross-kernel-driver` 或其他适用技能。技能名用于选择流程，源码、脚本、schema 和参考资料继续使用仓库中的相对路径。

Agent 负责计划、配置和进度更新。Studio 和 `cargo xtask` 只提供当前工作区的事实、执行入口和事件存储，不替 Agent 决定目标或把示例当作当前任务。

## 展示运行效果

用户说“展示一下运行效果”“我想试试”“让我操作看看”时，默认准备好实验并打开 Studio，**由用户点击“运行”启动目标系统**。除非用户明确要求代为启动或执行测试，否则不运行 OS、不点“运行”、不提交运行请求，也不另起 Web Shell。用户指定其他交付方式时按其要求执行。

1. **确认浏览器主机。** 已知用户的平台、终端和连接方式时直接采用，不能从远端 Linux、客体架构或 SSH 来源地址推断用户平台。环境不明时先问“你在哪个系统和终端打开浏览器？工作区在本机还是远端？”只问缺失项，远端还需确认用户可用的 SSH 目标。
2. **准备实验。** 根据目标 OS、架构、应用和运行环境，在当前工作区用 `cargo xtask experiment list` 查找可复用的实验。没有匹配项时按“发现测试与创建实验”从模板创建或克隆独立实验。选用能满足目标的最简配置，优先使用已有镜像。不要让用户打开页面后再选模板、创建实验或手填配置。
3. **核对配置和入口。** 用 `cargo xtask experiment show NAME` 检查 OS、预设、构建目标和运行参数，再核对实际镜像来源或设备连接条件。启动或复用该工作区的 Studio，在“实验配置 → 我的实验”中核对实验名、系统和预设，确认该行无配置错误且“运行”按钮可用，检查到此为止。缺少必要资源或界面不支持目标时说明具体缺口，不用其他系统或命令行启动代替。
4. **交给用户。** 保持 Studio 可用。先给一条打开命令，再写明“实验配置 → 我的实验 → 实际实验名 → 运行”，必要时说明需保持的转发窗口和退出方式。说明配置已就绪，本次未启动系统。无法验证的环节单独注明，不把按钮可用当成启动成功。

例如，用户要展示 x86_64 StarryOS，先通过 `cargo xtask experiment templates --os starry` 确认模板。若没有匹配实验且名称可用，可执行 `cargo xtask experiment create starry-x86_64 --os starry --preset qemu-x86_64`。核对后提示用户在“我的实验”中点击 `starry-x86_64` 旁的“运行”。创建和检查命令由工作区侧执行。

### 一条命令打开 Studio

给出一行可在浏览器主机上直接粘贴执行的命令，填好实际目标、路径和端口。只给出适合用户终端的写法，例如 Windows PowerShell 用 `Start-Process`，macOS 用 `open`，Linux 桌面用 `xdg-open`。无需用户检出仓库、下载脚本、手动拼链接或再执行 SSH 命令。

- 同机直接打开当前工作区的 Studio。远端在同一条命令内建立 SSH 回环转发，使用 `ExitOnForwardFailure=yes`，确认转发成功且页面就绪后再打开浏览器。转发失败时停止并报告原因。
- 在命令执行时按下节获取新的一次性配对链接，自动打开并配对。不要把令牌值写进回复或脚本，也不要把实验启动动作放进打开命令。

## 打开 Studio

先区分浏览器所在机器、工作区所在机器和板卡 server。

- 同机时在工作区根目录运行 `cargo xtask studio`。用输出的 `url` 检查页面。需要交给用户点击时，使用 `studio --json` 输出生成带 `#pair` 的短期链接，令牌只允许一次使用，页面配对后会自动清除。不要把令牌写入日志、截图、提交或导出文件。
- 工作区在远端时，用 `cargo xtask studio --json` 核对实例。SSH 将浏览器主机的 `127.0.0.1:<browser>` 转发至工作区的 `127.0.0.1:<port>`，使用返回的 `url` 加上 `#pair=<ticket>` 打开页面。复用转发前核对主机、端口和工作区。没有 SSH 目标或授权时不要猜测。
- 浏览器主机已有仓库时可用 `tools/hardware-kit/studio-ssh HOST /absolute/checkout [LOCAL_PORT]` 或 Windows 上的 `tools/hardware-kit/studio-ssh.ps1`。前者会建立转发并打印链接，不会自动打开浏览器。远程用户没有本地仓库时提供自包含命令。展示运行效果时按上节要求自动打开 Studio。
- 不关闭无关进程，不跳过主机密钥校验，不开放公网监听。端口冲突时选择空闲回环端口。已有实例改变浏览器映射前先确认会中断当前页面，再使用 `cargo xtask studio restart`。

每个 checkout 有独立 Studio 实例和工作区身份。页面中的运行、流程、动态记录和验收报告都按工作区隔离。实例状态异常时先查看工作区 `.tgos/studio/` 下的日志和状态，再决定是否重启。

## 发现测试与创建实验

先使用当前 OS 的真实入口和 `--help`。已有测例优先通过对应系统的测试列表发现，例如 `cargo xtask arceos test qemu --list`。需要模板时使用系统的 `config ls` 和配置查看命令核对实际字段。

新实验必须从选定的基础配置生成独立目录。按需选用以下命令。准备展示时检查配置即可。

```sh
cargo xtask experiment templates --os arceos
cargo xtask experiment create NAME --os arceos --preset qemu-aarch64
cargo xtask experiment clone NAME NEW_NAME
cargo xtask experiment list
cargo xtask experiment show NAME
```

需要代为运行时才执行 `cargo xtask experiment run NAME`。

只编辑 `.tgos/experiments/NAME/` 中属于该实验的文件。运行前检查展开后的配置、目标、架构和测试选择。不得为了实验改写项目原始 TOML、全局 ostool 配置或其他实验目录。运行记录在 `.tgos/runs/<id>/`，以 `run.json` 核对实际命令、来源、时间和退出状态。向用户返回工作区对应的运行引用，而不是把推测结果当作通过。

## 按单次运行选择实体板 server

板卡登记和运行选择分开处理。先查询实际 server 的板型。准备展示时只核对连接条件和页面上的选择，不提交作业。需要代为运行时再把同一个 server 传给本次运行：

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

运行过程中保留命令、配置、产物路径、日志、重试、人工接管和失败原因。需要导出时使用 `cargo xtask hardware export`，导出后检查 `report.json`、事件序号、计划历史和文件列表。证据归档前排除令牌、私钥和无关数据。没有真实结果不得宣称验收通过。展示准备按“展示运行效果”一节交付实验名和入口，无需为获取运行记录而提前启动系统。其他任务的交付内容至少包括最终配置、复现命令、实际结果、日志或证据位置、清理状态、未测范围和回退方法。

## 安全边界

不根据猜测执行持久烧写、复位、电源操作或开放网络监听。未知执行结果先查询状态，不自动重放。人接管设备时停止 Agent 写入，交还或断线后重新读取状态，未重新获权不得发送缓存输入。任何无法由当前工具确认的能力都标为未知并保留阻塞。
