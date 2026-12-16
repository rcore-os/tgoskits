# TGOS Studio 硬件适配与复测

在 Linux 运行 `cargo xtask studio`。前端产物不存在时自动执行 npm 安装和构建。修改前端源码后，在 web 目录重新执行 `npm run build`，再从根目录执行 `cargo xtask studio restart`。

## 测试与独立实验

**测试用例** 从 ArceOS、StarryOS、Axvisor 的测试目录发现已有 QEMU 和实体板用例，按目标选择后运行。**实验配置** 用各系统的 `config ls` 和 `config show` 展开模板。

```sh
cargo xtask experiment templates --os arceos
cargo xtask experiment create demo --os arceos --preset qemu-aarch64
cargo xtask experiment clone demo demo2
cargo xtask experiment list
cargo xtask experiment show demo
cargo xtask experiment run demo
```

每个实验在 `.tgos/experiments/<name>/` 保存元数据、build.toml 和 qemu.toml 或 board.toml。Axvisor 客体配置复制为 guest-*.toml。源代码、镜像和工具链仍由工作区提供。编辑项目原文件会影响所有引用它的测例，先检查变更。另存的项目文件与原文件同目录，不自动改变测试引用。独立试验请在实验列表另存整个实验。

本机板卡登记需要配套 ostool CLI。用 `cargo xtask experiment boards --server local` 查本机板型，远端换成完整 HTTP(S) 地址。一次运行可用 `cargo xtask experiment run NAME --server https://lab.example.org --board-type Rock-4D`，不传时沿用原有配置。远程 U-Boot 板测需要 ostool-server 0.11.0 或更高版本。

Linux 上普通 QEMU 命令由 xtask 随本次运行启动隔离的 ostool 服务，结束时一并关闭，不需要另装 CLI。显式设置 `OSTOOL_SERVICE_DIR` 时沿用指定的服务。交互作业和本机板卡管理仍使用配套 CLI。

Linux 下的构建、测试与运行会把命令、输出、进度和终态写入 `.tgos/runs/<id>/`，Studio 关闭期间也会记录。日志可能含本地路径和运行输出，分享前请检查敏感信息。界面只能停止由网页发起的前台命令，终端启动的命令在原终端停止。独立受管设备作业仍通过设备页控制。

## 1. 开发环境

在 Linux 的 TGOSKits 根目录运行。准备项目固定工具链、x86_64 QEMU、StarryOS 的 [Qt 图形应用依赖](../../apps/starry/qt-calc/README.md)。交互操作需要包含 [Studio 服务](https://github.com/drivercraft/ostool/pull/234) 的 ostool CLI。板卡表单需要 [板卡接口](https://github.com/drivercraft/ostool/pull/236)。执行 `cargo install ostool --version 0.33.1 --locked` 安装配套 CLI。

### 1.1 检查环境与计划

`doctor` 检查运行中的服务能力。纯构建不要求服务在线。`inspect` 读取当前预设和板测配置，显示现有 UVC 支持，不推断实际接入的设备已经能工作。

```sh
cargo xtask hardware doctor --json
cargo xtask hardware inspect --preset orangepi-5-plus --json
cargo xtask hardware plan check tools/hardware-kit/examples/opi-usb.json
cargo xtask hardware plan check tools/hardware-kit/examples/qemu-input.json
```

[计划校验器](src/plan.rs) 校验 [计划格式](spec/plan.schema.json)、引用及依赖环。合法计划可以包含阻塞步骤。缺少型号、协议或回环夹具时保留未知。运行入口只接受明确选择的交互配置，计划文字不会拼接到命令中。

## 2. 工作区

每个 Linux checkout 或 worktree 运行一个独立的 Studio 进程。计划在本地 SQLite 中，浏览器可查看进展、编辑配置和发起运行。没有 ostool 时可以管理计划，设备页需要配套 CLI。构建 Web 版时使用 Node.js 22.12 以上版本生成前端。Rust 编译时嵌入页面和布局 Worker，运行时无需 Node.js 或 Python。未生成前端也可以使用硬件和计划命令。

### 2.1 启动与切换

在仓库根目录执行以下命令。生产页面与布局 Worker 都从本机加载。终端输出中含两分钟内有效的一次性配对码，不能写入共享日志。再次启动同一工作区会复用进程并轮换未使用的配对码。

```sh
cargo xtask studio
cargo xtask studio status
cargo xtask studio list
```

[实例管理](src/instance.rs) 在用户目录登记工作区 ID、根路径、进程启动时间和端口。默认先尝试上次成功的端口，再从 7840 顺序绑定。显式指定的端口冲突时报错。顶部选择器打开另一实例，需要独立配对。移动目录前执行 `cargo xtask studio stop`。同一文件系统内移动保留身份，复制目录或跨文件系统迁移生成新身份，原作业关联不再生效。工作区保留在 `.tgos/studio/`，清理构建目录会丢失尚未导出的运行文件。

### 2.2 升级与回退

`cargo xtask studio` 和 `cargo xtask hardware` 按需构建独立的 Linux 宿主工具 `tg-studio`。实验命令也复用该工具，其他项目命令调用 axbuild，不引入 Web 和 SQLite 依赖。使用默认构建目录时，可从各工作区根目录直接执行同一份 `target/debug/tg-studio studio` 二进制。构建和配置查询仍使用 xtask。自定义 Cargo 目标目录时以实际路径为准。

升级前停止旧实例，保留 `.tgos/studio` 和 `target/hardware/runs`。工作区身份、SQLite 表、事件序号和 v2 证据包格式保持不变。重新构建前端后运行 `cargo xtask studio restart`，原有配对失效。回退时先停止实例，再切回旧版本重建页面与工具。已复制的旧命令请保留 tgos 引用，改用下文的 context 命令。

[服务](src/server.rs) 通过 Axum 提供只读计划查询和 SSE 通知。存储层在一次 SQLite 写事务中提交状态及事件，导出使用同一个读快照。设备页通过[本机代理](src/device.rs)按浏览器会话单独配对，只向配套 ostool 服务转交允许的作业请求。工作区启动失败时查看 `.tgos/studio/studio.log`。

### 2.3 SSH 转发

优先在浏览器所在机器运行 [studio-ssh](studio-ssh)，例如 `tools/hardware-kit/studio-ssh linux-dev /home/me/tgoskits 8840`。需要 Bash、OpenSSH、curl、python3 和已可用的登录配置。脚本会输出经过检查的链接和关闭隧道的命令。首次启动需要远端非交互式 PATH 中有 Cargo、Node.js 和 npm。已有转发可以直接复用，配对码在远端用 `cargo xtask studio` 刷新。

在远端工作区执行第一条命令，在浏览器所在机器执行第二条。第二个工作区可使用 7841 和 8841。使用不同浏览器端口时要为每份工作区显式传入映射，远端无法检测本地转发是否已建立。

```sh
cargo xtask studio restart --port 7840 --browser 127.0.0.1:8840
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:8840:127.0.0.1:7840 linux-dev
```

访问 `http://127.0.0.1:8840/`。工作台只监听回环地址，校验 Host 和 Origin，浏览器令牌存于当前标签页。服务按工作区 UUID 筛选作业。同一 Unix 用户下的本地程序属于可信边界。停止或重启工作台不停止设备，重新配对后可以继续观察。回退代码前先停止工作台，按需单独停止作业并导出证据。

## 3. 任务编排

计划由 Agent 编写，`inspect` 只提供事实。使用 [计划定义](spec/plan.schema.json) 描述目标、证据和步骤。同一上游可以连接多个下游，汇合节点在 `needs` 中列出全部前置节点。可选的 `stages` 数组包含 id 和 title，步骤用 `stage` 引用。阶段仅用于分组，执行顺序由步骤依赖决定。

### 3.1 创建与推进

[计划存储](src/store.rs) 在事务中保存完整版本和事件。将样例替换为当前任务计划。改图时提交完整新文件，将 revision 加一，不能直接提交带进度字段的查询结果。移除节点后保留历史，新节点可以用 `replaces` 引用已移除的 ID。依赖或验收变化会将该节点重置为待开始。并行节点分别更新，遇到版本冲突先重新读取。

```sh
cargo xtask hardware plan create --file tools/hardware-kit/examples/qemu-input.json
cargo xtask hardware plan list --json
cargo xtask hardware node update --plan qemu-input --node inspect --status running --message "核对配置"
cargo xtask hardware plan apply --file revised.json
cargo xtask hardware node attach --plan qemu-input --node manual --run RUN_ID
```

节点写入只依赖本工作区的身份锁。编译期间可用 `target/debug/tg-studio hardware` 替换 `cargo xtask hardware` 执行 plan、node、context 和 export，不需要等待 Cargo 构建锁。只有管理 Web 实例时才写用户级登记目录。

流程图使用 React Flow 和 ELK，手机默认使用分阶段列表。通过多选按钮或 Shift 多选，点击阶段标题选中整个阶段，点击箭头折叠。选择节点后可补充要求并复制给 Agent。复制的命令通过 UUID、计划和节点 ID 查询当前状态、原版本及后继节点。在其他工作区执行时拒绝访问，已登记的目标会提示路径。浏览器不会发送聊天消息，也不执行计划文本。

### 3.2 交接与验证

前台 QEMU 测试用 `cargo xtask hardware node attach --plan PLAN --node NODE --file FILE` 保存工作区内单个普通文件的快照。单份上限 4 MiB，允许空文件作为对照。归档时计算一次 SHA-256，用于同名文件去重和离线核对。预览与下载直接读取快照。ZIP 中的 `report.json` 用 files 数组记录节点、原文件名、摘要和编号，对应 `evidence/编号.bin`。归档前排除令牌、私钥及无关信息。

动态页显示进度变化，验收页提供 Markdown、JSON 和 ZIP。ZIP 包含历史计划、报告与已关联且仍存在的串口、截图及复测结果。导出材料可能含设备日志，分享前应检查内容。实际任务由 Agent 推进，界面状态本身不证明测试通过。

```sh
cargo xtask hardware export --format zip --output studio.zip
cargo xtask hardware export --format md --output studio.md
```

## 4. 图形交互

启动工作台后可以在设备页查看所属作业。使用配套 ostool CLI 构建交互作业，工作区原有的 SDK 和常规板测入口保持不变。

### 4.1 启动和接管

使用下列命令提交一次运行。构建记录和复测输入保存在 `target/hardware/runs/RUN_ID`，其中根盘会占用数 GiB。返回的 `run_id` 关联工作区构建和报告，`job_id` 对应 ostool 的实际运行。两者都不代表验收成功。

```sh
cargo xtask studio
cargo xtask hardware run --plan tools/hardware-kit/examples/qemu-input.json \
  --profile qt-calc-interactive --detach --json
```

等待串口出现 `QT_CALC_INTERACTIVE_READY` 后接管。用鼠标点击 7 和乘号，键盘输入 8 并回车，观察客户机显示的 56 和串口事件，再交还控制。刷新页面后仍可选择原作业。交互用例使用 [Qt Quick 测试程序](../../apps/starry/qt-calc/Input.qml)，原版 Qalculate 启动测试仍由 `cargo xtask starry app qemu -t qt-calc --arch x86_64` 执行。

### 4.2 隔离复测与证据

[复测命令](src/jobs/replay.rs) 读取本工作区保存的启动请求，确认 ELF 和根盘存在，在新作业中用独立写层重放输入。启动和复测均不扫描镜像计算摘要，若手动替换过文件，复测反映的是当前内容。旧版 baseline.json 不再使用。只有客体鼠标与键盘事件顺序正确、结果为 56、没有人工接管且清理成功，才生成 `replay.json`。复测通过主动取消结束保活，作业终态为 canceled。手动运行需在工作台单独停止。

```sh
cargo xtask hardware report RUN_ID --json
cargo xtask hardware replay RUN_ID --json
```

服务重启后不能再附着原作业。保留项目目录和服务目录下 `runs/JOB_ID` 的日志供核查。运行报告仅覆盖该 QEMU 配置，不证明实板、未知外设或新体系结构通过。
