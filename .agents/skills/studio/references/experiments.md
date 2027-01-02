# 选择实验

先检查现有实验的系统、目标架构、运行方式和实际 TOML。用已安装的 `"$studio"` 管理实验，路径见[连接](connection.md)。相同名称不代表相同用途。只复用满足请求的配置和会话，发生重名时换一个清楚的名字，保留旧实验和用户修改。

## 交互体验

用户想体验 Starry 时，默认用系统基础预设进入原生 Shell。「运行 Starry Hello World」也可以是第一次体验系统的表达。结合上下文判断，只有用户确实要执行具体程序或测试时才选应用入口。不要输出问候语、自动输入示例命令、加测试断言或安排自动退出。

先看 `experiment list` 和 `experiment templates --os starry`。用户指定的目标优先。没有指定架构时，优先使用 `recommended` 标记的本机可用 QEMU 预设，核实工具链、启动固件和镜像准备条件。没有可用目标时说明缺失的依赖，不擅自切换到真板。

例如 x86_64 环境可以执行以下命令。已存在相符实验时跳过创建。

```sh
"$studio" experiment create starry-shell --os starry --preset qemu-x86_64
"$studio" experiment show starry-shell
```

新建的 Starry QEMU 实验通过 `starry defconfig <预设> --output` 生成独立的 `build.toml`，`qemu.toml` 来自系统模板。检查 `experiment.toml` 的预设和目标，并确认运行配置没有自动命令、成功断言或测试超时，保留 ostool 所需的空列表 `fail_regex = []`。不要把旧应用实验或带自动检查的配置直接当成体验环境。仅要求配置时交付「实验」里的名称和运行入口，到此结束。

要求运行时通过[受管执行](execution.md)启动，已有对应活跃会话则直接查看。

```sh
"$studio" hardware execute -- experiment run starry-shell
```

等待串口出现原生 Shell 提示符（如 `root@starry:~#`），并确认该运行仍活跃、控制台可接入。只观察输出，不主动占用输入。若之前因调试持有输入权，先交还。告诉用户在「控制台」选择本次运行并点击「接管输入」，保留工作台和客体。超时、启动失败或缺少提示符时报告实际阶段和日志，不把运行登记当作就绪。

## Ubuntu Desktop

交付时告诉用户如何在工作台选中本次运行并接管桌面输入。使用[默认安装的演示盘](../../../../apps/starry/ubuntu-desktop/README.md)时，主动说明：「选择 Desktop Test（账号 `desktop`），登录和锁屏解锁密码都是 `123456`。」这是仅供隔离演示的公开默认值。旧盘沿用安装时的密码，来源不明时只说明新装默认值，不保证适用于当前盘。已知设置了 `UBUNTU_DESKTOP_PASSWORD` 时提示使用安装时自设的密码，不读取或展示私密值。不要为匹配默认值而重装或改密。

先检查 x86_64 KVM、系统盘和 `hardware doctor --json` 中的 `manual_desktop_v1` 能力。核实工作区已有实验。需要新建时运行 `"$studio" experiment create desktop --os starry --preset ubuntu-desktop`。仅要求配置时到此为止。要求运行时执行 `"$studio" hardware execute -- experiment run desktop`，用同一个运行 ID 查询 `hardware report` 和截图。首帧表示可以接管，实际交付以图形登录页或已登录桌面为准。不要自动登录、输入测试指令或附加串口断言。

按[桌面使用说明](../../../../tools/hardware-kit/README.md#13-体验-ubuntu-desktop)检查设备服务版本和磁盘位置。默认保留 SSH 无损传输。仅在获准使用宿主渲染设备时指定 `OSTOOL_RENDER_NODE`，仅在用户允许直连时将 `OSTOOL_RTC_IP` 设为指定的单个宿主内网地址。用独立的 `OSTOOL_SERVICE_DIR` 启动新服务，确保 Studio 与该作业使用同一个服务。不要重启无关实例。

## 具体应用与测试

用户明确指定应用、测试或验证目标时，优先使用系统已有入口。通过 `cargo xtask app qemu --os starry --arch <arch> --list` 和案例文件核对应用、启动方式和成功条件。测试目录可用对应系统的列表命令发现，例如 `cargo xtask test qemu --os arceos --arch riscv64 --list`。

例如明确要求运行 Starry 的 Rust Hello World 自动测试时，保留应用自带的串口检查和退出条件。

```sh
"$studio" experiment create rust-hello-test --os starry --app qemu/rust-hello --arch x86_64
"$studio" hardware execute -- experiment run rust-hello-test
```

核对客体执行 `/usr/bin/rust-hello`、输出 `TEST PASSED` 且进程正常退出。要求只配置时不执行第二行。自动测试结束后可以重跑，不能宣称还有可接管的 Shell。

## 其他系统与配置隔离

用相应系统的 `config ls`、`config show` 和 `--help` 核实可用预设及运行能力。例如使用 `"$studio" experiment create NAME --os arceos --preset qemu-aarch64` 创建 ArceOS 实验。根据应用本身的退出或交互行为判断结果，不假设所有系统都会进入 Shell。

只编辑 `.tgos/experiments/NAME/` 中属于该实验的文件，需要副本时使用 `experiment clone NAME NEW_NAME`。不得为单次实验改写项目原始 TOML、全局 ostool 配置或其他实验目录。通过 `.tgos/runs/<id>/run.json` 和运行快照核对实际执行情况。
