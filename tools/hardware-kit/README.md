# TGOS Studio

在浏览器里运行实验、查看开发进度，或接管 QEMU 和开发板的控制台。

## 1. 快速开始

在 Linux 开发机上用支持项目技能的智能体打开 TGOSKits 根目录，在对话框中发送一行提示词。

```text
$studio 运行 StarryOS
```

智能体会准备独立实验并用 QEMU 启动 StarryOS。按需提供浏览器所在的系统、终端和 SSH 目标。在浏览器所在电脑的终端执行它返回的一行命令。从总览打开运行中的实验，看到 `root@starry:~#` 后点击「接管输入」即可操作。切换页面或关闭浏览器会保留系统，结束时点击「停止」。

![StarryOS 原生 Shell 等待接管](web-shell.png)

只想先配置时，发送 `$studio 配置 StarryOS`，之后在「实验」中点击「运行」。开发任务可直接说明目标，例如 `$studio 开发 RK3588 网卡驱动`。在「开发计划」中查看进度，打开「控制台」旁观设备启动或接管输入。

### 1.1 手动打开工作台

在 Linux 工作区根目录准备好[宿主工具链](https://rcore-os.cn/tgoskits/docs/quickstart/overview)、Python 3、Node.js（推荐 24）和 npm。首次执行 `connect` 会自动安装 Studio 并启动服务。浏览器和工作区在同一台 Linux 电脑时执行以下命令。

```sh
cargo xtask studio connect --shell bash
```

在同一台电脑的终端执行输出的一行命令。远程使用时，在开发机生成适合浏览器主机的命令。把 `dev-box` 换成浏览器主机可以登录的 SSH 目标。图形作业或设备服务需要先运行 `cargo xtask studio prepare --with-ostool`。

```sh
# Linux
cargo xtask studio connect --shell bash --ssh dev-box
# macOS
cargo xtask studio connect --shell zsh --ssh dev-box
# Windows
cargo xtask studio connect --shell powershell --ssh dev-box
```

只选对应的一条。在浏览器主机上执行生成的命令，保留该终端以维持转发。浏览器主机需要可用的 OpenSSH 配置和主机信任，无需仓库。每次连接申请短期单次配对链接，打开总览后可以自由导航。

### 1.2 手动创建实验

在「新建实验」中选择 StarryOS。工作台会优先推荐已安装模拟器的本机架构预设。「交互体验」从基础系统启动，「应用测试」保留应用的自动检查。使用命令行时，先查看模板和现有实验，再使用未占用的名称创建。

```sh
studio="${XDG_DATA_HOME:-$HOME/.local/share}/tgos-studio/current/tg-studio"
"$studio" experiment templates --os starry
"$studio" experiment list
"$studio" experiment create starry-shell --os starry --preset qemu-x86_64
"$studio" experiment show starry-shell
```

新建的 StarryOS 基础 QEMU 实验使用 `starry defconfig <预设> --output` 将原生构建配置导出到实验目录。运行参数来自系统模板，保留磁盘隔离，关闭串口断言和测试超时。实验的构建和启动不会改写工作区默认选择。已有实验按各自配置运行。

点击「运行」或执行 `"$studio" hardware execute -- experiment run starry-shell` 启动会话。需要自动验证时，单独创建应用测试。

```sh
"$studio" experiment create rust-hello-test --os starry --app qemu/rust-hello --arch x86_64
"$studio" hardware execute -- experiment run rust-hello-test
```

这个测试会执行 `/usr/bin/rust-hello`，匹配 `TEST PASSED` 后结束。开发流程参见 [Studio 技能](../../.agents/skills/studio/SKILL.md)。实体板使用单次实验的 `--server` 和 `--board-type`，远程地址不含凭据。

### 1.3 体验 Ubuntu Desktop

在 x86_64 Linux 主机上准备 KVM、QEMU、qemu-img 和 [Ubuntu 系统盘](../../apps/starry/ubuntu-desktop/README.md)。首次运行 `cargo xtask studio prepare --with-ostool`，Studio 会按工作区指定的版本安装 ostool。已有旧版运行包时执行 `cargo xtask studio upgrade --with-ostool`。确认没有正在使用的设备后再重启本地服务和 Studio，用 `cargo xtask hardware doctor --json` 检查返回的 `manual_desktop_v1` 能力。

在「实验」选择 StarryOS 下的「Ubuntu Desktop」，创建后点「运行」。也可以用命令行启动。

```sh
studio="${XDG_DATA_HOME:-$HOME/.local/share}/tgos-studio/current/tg-studio"
"$studio" experiment create desktop --os starry --preset ubuntu-desktop
"$studio" hardware execute -- experiment run desktop
```

进入控制台，看到登录页后点「接管输入」。启动命令成功代表提交完成，桌面仍需等待系统启动。系统盘来自 `UBUNTU_DESKTOP_DIR` 下的 `vm/rootfs.raw`，默认与准备脚本一致。每次启动使用单独的 qcow2 写入层，**停止后本次写入会丢弃**。请勿在运行期间替换或修改底盘。桌面内核单独构建到 `target/studio-desktop`，避免普通 Shell 构建覆盖桌面驱动配置。

#### 选择画面传输

默认通过 SSH 传输增量画面和输入。宿主 GPU 可用时，在首次启动工作台和设备服务前配置渲染节点。需要启用 WebRTC 时，再将 `OSTOOL_RTC_IP` 设为用户指定的宿主内网 IPv4 地址。建议另建服务目录，避免复用已启动的旧服务或影响其他工作区。

```sh
export OSTOOL_SERVICE_DIR="$(mktemp -d)"
export OSTOOL_RENDER_NODE=/dev/dri/renderD128
# 可选，请换成已授权的本机内网地址
export OSTOOL_RTC_IP=192.168.1.10
"$studio" studio start --json >/dev/null
```

- 「自动」尝试 WebRTC。需要 FFmpeg 支持 H.264 VAAPI 编码，浏览器能直接访问指定地址的临时 UDP 端口。SSH 处理网页、协商和输入。连接失败或画面停滞时自动回到无损 VNC。
- 「无损」只使用 SSH 中的 noVNC 增量画面，适合读代码和打字。旧设备服务仍可用 PNG 快照。
- 渲染节点供 QEMU 的 EGL 显示和 FFmpeg 使用。客体保留 virtio-gpu 2D。不要将宿主编码成功当作客体 3D 加速的证据。无渲染节点时省略两项 GPU 和视频配置。

## 2. 命令入口

在 TGOSKits 根目录运行。所有命令都以当前 checkout 的 `--help` 和实际输出为准。

```sh
# Studio 实例
cargo xtask studio
cargo xtask studio status
cargo xtask studio list
cargo xtask studio restart
cargo xtask studio stop

# 实验配置
cargo xtask experiment templates --os arceos
cargo xtask experiment create NAME --os arceos --preset qemu-aarch64
cargo xtask experiment clone NAME NEW_NAME
cargo xtask experiment list
cargo xtask experiment show NAME
cargo xtask experiment run NAME

# 工作台事实、计划和运行
cargo xtask hardware doctor --json
cargo xtask hardware inspect --preset PRESET --json
cargo xtask hardware plan list --json
cargo xtask hardware context 'TGOS_REFERENCE' --json
cargo xtask hardware export --format zip --output studio.zip
```

## 3. 工作区与运行数据

每个 checkout 或 worktree 有独立的 Studio 实例和工作区 UUID。工作区身份和 SQLite 数据位于 `.tgos/studio/`，实例登记和配对状态位于用户状态目录的 `tgos-studio/`。实验配置位于 `.tgos/experiments/NAME/`，运行记录位于 `.tgos/runs/<id>/`。实验目录只保存该实验的独立配置，不应覆盖项目原始 TOML 或其他实验目录。

从「实验」运行交互式 QEMU，点击「接管输入」进行操作，点击「交还控制」允许 Agent 继续。其他页面可以同时旁观。刷新页面会重新接入同一个客户机，并回放最近 256 KiB 串口输出。自动检查独占输入。具备视频信号的会话支持切换显示器、Shell、分屏、全屏和独立窗口。视频与串口接入条件见[设备能力](../../.agents/skills/studio/references/devices.md)。

图形会话默认铺满主视图。展开副视图后，可以在操作客体的同时查看串口回显。

![StarryOS Qt 计算器与串口分屏](web-console.png)

运行记录中的 `run.json` 保存实际命令、来源、时间、目标和退出状态。页面引用使用 `tgos://workspace/<workspace-uuid>/run/<run-id>` 或计划节点引用，必须先通过 `cargo xtask hardware context` 在当前工作区核对。

## 4. 计划与证据契约

计划 schema 位于 `spec/plan.schema.json`。计划版本、节点状态和事件由本地 SQLite 事务保存。并行关系使用节点 `needs` 表示，阶段只用于分组，执行顺序由依赖决定。节点状态通过 `cargo xtask hardware node update` 更新，受管运行通过 `node attach --run` 关联，普通前台输出通过 `node attach --file` 归档。

导出由 `cargo xtask hardware export` 生成 Markdown、JSON 或 ZIP。ZIP 包含历史计划、报告、事件和已关联的证据文件。导出数据可能包含设备日志和本地路径，分享前需要检查敏感信息。

## 5. 实现边界

宿主程序管理实例和受管运行，浏览器通过服务接口读取状态和请求操作。

- `src/instance.rs` 管理工作区实例、端口、配对和生命周期。
- `src/server.rs` 提供配对后的计划查询和事件流。
- `src/experiment.rs` 将实验模板、配置和按运行 server 选择连接到 xtask 与 ostool。
- `src/store.rs` 保存计划、节点状态、事件和工作区引用。
- `src/report.rs` 导出计划历史、事件、运行关联和证据。
- `src/agent.rs` 通过私有 Unix 套接字提交受管任务，浏览器只接收类型化请求。
- `src/console.rs` 和 `src/video.rs` 管理输入权、旁观回放和按运行绑定的画面。

## 6. 开发与升级

在 `web` 下执行 `npm ci`、`npm test`、`npm run build`。运行 `cargo xtask studio upgrade` 构建并检查独立候选包，确认没有交互中的设备后再重启。浏览器测试通过 `TG_STUDIO_BIN="$studio" npm run test:e2e` 使用独立临时工作区，需要 Playwright Chromium 和 ffmpeg，可用 `CHROMIUM` 指定浏览器。测试不会连接真实板卡。

已安装的宿主程序和静态资源保存在用户数据目录的 `tgos-studio/versions/`。显式升级和 `"$studio" studio rollback` 只切换后续启动所用的版本。运行中的实例和原工作区数据继续保留。即使工作区构建失败，仍可直接调用已安装程序查询状态、打开网页和检查记录。设计细节见[运行时与所有权](design.md)。
