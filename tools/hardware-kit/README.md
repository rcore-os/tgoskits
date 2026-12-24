# TGOS Studio 硬件工具

Studio、远程工作区、测试发现、实验配置、板卡 server 和 Agent 运行流程统一使用 `studio` 技能。本文只保留开发者需要查阅的命令、目录和实现契约，避免与技能维护两套操作步骤。

## 命令入口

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

## 打开工作台

首次安装或需要设备服务时，在 Linux 工作区执行以下命令。仅运行普通 QEMU 可省略 `--with-ostool`。连接命令会启动或复用当前工作区实例。

```sh
cargo xtask studio prepare --with-ostool
studio="${XDG_DATA_HOME:-$HOME/.local/share}/tgos-studio/current/tg-studio"
"$studio" studio connect --shell bash
"$studio" studio connect --shell zsh --ssh dev-box
"$studio" studio connect --shell powershell --ssh dev-box
```

根据浏览器主机和 SSH 目标选择一条 connect 命令。把生成的一整行交给用户即可。浏览器主机无需仓库，远程模式需要可用的 OpenSSH 配置和主机信任。执行时才申请短期单次配对链接，打开总览后可以自由导航。远程窗口关闭时结束本次转发。

## 创建与运行

```sh
"$studio" experiment create starry-hello --os starry --app qemu/rust-hello --arch x86_64
"$studio" experiment show starry-hello
"$studio" hardware execute -- experiment run starry-hello
```

前两步可以单独完成配置。最后一步返回运行引用，实际结果在控制台和运行记录查看。开发流程使用 [Studio 技能](../../.agents/skills/studio/SKILL.md) 提供的计划、节点和硬件操作。实体板使用单次实验的 `--server` 和 `--board-type`，远程地址不含凭据。

## 工作区与运行数据

每个 checkout 或 worktree 有独立的 Studio 实例和工作区 UUID。工作区身份和 SQLite 数据位于 `.tgos/studio/`，实例登记和配对状态位于用户状态目录的 `tgos-studio/`。实验配置位于 `.tgos/experiments/NAME/`，运行记录位于 `.tgos/runs/<id>/`。实验目录只保存该实验的独立配置，不应覆盖项目原始 TOML 或其他实验目录。

从「实验」运行交互式 QEMU，点击「接管输入」进行操作，点击「交还控制」允许 Agent 继续。其他页面可以同时旁观。刷新页面会重新接入同一个客户机，并回放最近 256 KiB 串口输出。自动检查独占输入。具备视频信号的会话支持切换显示器、Shell、分屏、全屏和独立窗口。视频与串口接入条件见[设备能力](../../.agents/skills/studio/references/devices.md)。

![StarryOS 中的 Agent 输入和用户接管回显](web-shell.png)

运行记录中的 `run.json` 保存实际命令、来源、时间、目标和退出状态。页面引用使用 `tgos://workspace/<workspace-uuid>/run/<run-id>` 或计划节点引用，必须先通过 `cargo xtask hardware context` 在当前工作区核对。

## 计划与证据契约

计划 schema 位于 `spec/plan.schema.json`。计划版本、节点状态和事件由本地 SQLite 事务保存。并行关系使用节点 `needs` 表示，阶段只用于分组，执行顺序由依赖决定。节点状态通过 `cargo xtask hardware node update` 更新，受管运行通过 `node attach --run` 关联，普通前台输出通过 `node attach --file` 归档。

导出由 `cargo xtask hardware export` 生成 Markdown、JSON 或 ZIP。ZIP 包含历史计划、报告、事件和已关联的证据文件。导出数据可能包含设备日志和本地路径，分享前需要检查敏感信息。

## 实现边界

- `src/instance.rs` 管理工作区实例、端口、配对和生命周期。
- `src/server.rs` 提供配对后的计划查询和事件流。
- `src/experiment.rs` 将实验模板、配置和按运行 server 选择连接到 xtask 与 ostool。
- `src/store.rs` 保存计划、节点状态、事件和工作区引用。
- `src/report.rs` 导出计划历史、事件、运行关联和证据。
- `src/agent.rs` 通过私有 Unix 套接字提交受管任务，浏览器只接收类型化请求。
- `src/console.rs` 和 `src/video.rs` 管理输入权、旁观回放和按运行绑定的画面。

## 开发与升级

在 `web` 下执行 `npm ci`、`npm test`、`npm run build`。运行 `cargo xtask studio upgrade` 构建并检查独立候选包，确认没有交互中的设备后再重启。浏览器测试通过 `TG_STUDIO_BIN="$studio" npm run test:e2e` 使用独立临时工作区，需要 Playwright Chromium 和 ffmpeg，可用 `CHROMIUM` 指定浏览器。测试不会连接真实板卡。

已安装的宿主程序和静态资源保存在用户数据目录的 `tgos-studio/versions/`。显式升级和 `"$studio" studio rollback` 只切换后续启动所用的版本。运行中的实例和原工作区数据继续保留。即使工作区构建失败，仍可直接调用已安装程序查询状态、打开网页和检查记录。设计细节见[运行时与所有权](design.md)。
