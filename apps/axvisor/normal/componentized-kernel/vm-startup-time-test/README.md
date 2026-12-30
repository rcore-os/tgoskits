# 虚拟机启动时间与重新启动时间测试

以 RK3588 Orange Pi 5 Plus（`orangepi-5-plus`）为例，在 AxVisor 上使用同一份 ArceOS 镜像和 VM1 配置测量启动与原地复位。两项均要求 **每次耗时 ≤ 5.00 秒**，分别判定。手动验收可以单测任一项，也可以在同一会话中先测启动、再测一次或多次重启。

## 1. 测试原理

### 1.1 计时起点

测试机在提交目标命令前读取单调时钟 `time.monotonic_ns()`。这样能排除人工打字和查看结果的时间，并覆盖 AxVisor 处理命令的全过程。

| 指标 | 初始状态和命令 | 计时范围 |
| --- | --- | --- |
| 启动时间 | `vm pool` 显示 VM1 为 `not-created`，提交 `vm start --console 1` | AxVisor 调用 `ensure_vm()` 创建 VM1、分配资源、装载镜像并启动 ArceOS。已经创建的实例会被复用，无法测到完整的创建过程。 |
| 重新启动时间 | `vm list` 显示 VM1 为 `running`，提交 `vm reset 1` | AxVisor 在原有 VM1 实例上停止运行、重新装载镜像并重建设备。脚本确认复位成功后自动执行 `vm console 1`，计时包含重新接入控制台的时间。 |

重新启动只验收原地复位。开发板和 AxVisor 持续运行，不删除或重新创建 VM1。若宿主报告复位成功但没有收到本轮启动标识和提示符，本轮失败。

### 1.2 计时终点

`running` 或 `reset and started successfully` 只说明 AxVisor 已经启动了虚拟机。客户机打印 `Primary CPU 0 init OK.` 时，主 CPU 已完成初始化，应用还可能没有开始接收命令，异步日志也可能延迟显示。

本测例的 ArceOS Shell 刷新 `arceos:/$` 提示符后立即等待输入。脚本确认接入 VM1 控制台并收到本轮 ArceOS 启动信息 `ArceOS startup shell` 后，以首次收到完整提示符的时刻为终点，避免把旧提示符或后续命令回显计为启动完成。随后用 `uname` 验证系统响应，其执行时间不计入结果。

### 1.3 测量范围与判定

测量包含串口传输、板卡服务网络和测试机调度开销。镜像编译、启动包传输、开发板上电、U-Boot 和 AxVisor 自身启动均发生在创建 VM1 之前，不计入结果。

脚本按原始纳秒值与 5 秒上限比较，显示时换算为秒并保留两位小数。临界值附近即使显示为 `5.00 s`，原始耗时超出 5 秒仍判为 `FAIL`。

## 2. 测试准备

在测试机的仓库根目录运行启动命令。脚本每次运行都从本目录的源码构建 ArceOS 客户机，将镜像和虚拟机配置打入本次启动的内存文件系统。板端无需预置客户机镜像、根盘、脚本或独立设备树。

### 2.1 测试机和板卡

测试机需要仓库指定的 Rust 工具链、可运行的 `cargo board` 和 `cargo xtask`、交叉编译工具 `aarch64-linux-musl-cc` 和 `aarch64-linux-musl-ar`，以及安装了 `pexpect` 的 Python 3.11 或更高版本。

将命令中的 `<board-type>`、`<board-server>`、`<board-port>` 分别替换为板卡服务中注册的板型、服务器地址和端口。`orangepi-5-plus` 表示本例使用的硬件平台，实际板型名称以 `cargo board ls` 的输出为准。

### 2.2 主要文件

本目录的测试脚本通过构建配置加载独立的 ArceOS 客户机。

| 文件 | 作用与实现 |
| --- | --- |
| [measure.py](measure.py) | 调用 `cargo xtask` 构建客户机并启动 AxVisor。手动模式由 `ConsoleMonitor` 透传按键和串口输出，根据命令回显匹配回车时间。自动模式由 `automatic()` 发送命令并采样。两种模式共用 `timing_report()` 打印结果。 |
| [guest/src/main.rs](guest/src/main.rs) | 实现 ArceOS Shell，打印提示符、读取输入，响应 `uname` 并返回版本和架构。 |
| [guest-build.toml](guest-build.toml) | 按单核配置构建客户机，启用 `Info` 日志并生成 `arceos-startup-shell.bin`。 |
| [arceos.toml](arceos.toml) | 为 VM1 分配 1 个 vCPU 和 128 MiB 内存，指定本次构建的镜像路径、加载地址和入口地址。 |
| [build-aarch64-unknown-none-softfloat.toml](build-aarch64-unknown-none-softfloat.toml) | 配置 AxVisor 的构建目标和 `Error` 日志，通过 `vm_configs` 引入 VM1 配置。 |
| [uboot-shell.toml](uboot-shell.toml) | 设置本次启动的串口参数，省略 `axvisor.vm_start` 和 `axvisor.vm_prepare`，让 VM1 在收到启动命令时才创建。 |

客户机镜像生成在测试机的 `target/aarch64-unknown-linux-musl/release/arceos-startup-shell.bin`，无需复制到板卡 eMMC。

## 3. 手动验收

在仓库根目录运行以下命令。默认进入手动模式，无需指定测试项。终端显示 `axvisor:/$` 后，按下表选择操作顺序。

```sh
case_dir=apps/axvisor/normal/componentized-kernel/vm-startup-time-test
python3 "$case_dir/measure.py" \
  --board-type '<board-type>' \
  --server '<board-server>' \
  --port '<board-port>'
```

| 验收项目 | 操作顺序 |
| --- | --- |
| 仅启动 | 按 3.1 测启动并执行 `uname`，按 3.3 结束 |
| 仅重启 | 从新会话直接执行 `vm start --console 1`，跳过 `vm pool`，首次启动只作准备。看到 `arceos:/$` 后按 3.2 测重启，按 3.3 结束 |
| 启动和重启 | 依次执行 3.1、3.2、3.3。需要多次重启时重复 3.2 |

脚本透传按键和串口输出，保留退格、历史命令和快捷键。AxVisor 中的 `help`、`vm start --console`、`vm start --console 2` 等由宿主正常处理。ArceOS 中的空行、无关命令和重复 `uname` 均由客户机处理。输错后直接继续操作，无需重启脚本。若其他操作实际改变了 VM1 的状态，需重新确认测试前提。

### 3.1 测量启动时间

第一步在 AxVisor 中查看内置客户机列表。

```text
axvisor:/$ vm pool
```

确认 `Builtin VM catalog` 中有 `builtin  1  arceos-startup  not-created`。跳过该检查或 VM1 已经创建时，脚本不会给出启动计时结果。

第二步提交启动命令，等待 ArceOS Shell 就绪。以下为结果示例，计时框由测试机上的 `measure.py` 打印。

```text
axvisor:/$ vm start --console 1
...
========================================
       VM Startup Time Benchmark
========================================
 Guest OS       : ArceOS
 VM ID          : 1
 Initial State  : not-created
 Final State    : Shell Ready
 Startup Time   : 1.18 s
 Requirement    : <= 5.00 s
 Timing Result  : PASS
========================================
arceos:/$
```

第三步在客户机中输入 `uname`，确认返回本次构建的 ArceOS 版本、架构和提示符。版本来自 [guest/Cargo.toml](guest/Cargo.toml) 的 `package.version`，以下仅为示例。

```text
arceos:/$ uname
ArceOS 0.1.0 aarch64
arceos:/$
```

### 3.2 测量重新启动时间

第一步在 `arceos:/$` 下按 **Ctrl+X**，松开后按小写 **h**，无需回车。看到以下提示说明已返回 AxVisor，VM1 继续运行，当前会话仍占用板卡。

```text
[Axvisor] detached VM[1] console
axvisor:/$
```

第二步查看虚拟机状态，确认 VM1 的名称为 `arceos-startup`，状态为 `running`。

```text
axvisor:/$ vm list
```

第三步提交原地复位命令。脚本收到复位成功消息后自动发送 `vm console 1`。计时期间无需输入其他命令。

```text
axvisor:/$ vm reset 1
✓ VM[1] reset and started successfully
axvisor:/$ vm console 1
```

确认控制台重新接入后依次出现新的 `ArceOS startup shell`、`VM Restart Time Benchmark` 和 `arceos:/$`。

第四步在重新启动的 ArceOS 中输入 `uname`，确认版本、架构和提示符正常返回。每次重启单独打印一次结果。

### 3.3 手动结束会话

手动模式只判定计时结果。`uname` 由操作者输入和确认，脚本保持串口连接。展示结束后，在任一 Shell 按 **Ctrl+A**，松开后按小写 **x**，退出串口并释放板卡。看到 `Exit by: Ctrl+A+x` 后等待终端返回测试机，无需执行 `exit`、`vm stop` 或 `vm delete`。

## 4. 自动复测

使用 `--runs` 指定正整数轮数，`--case` 选择测试项。以下命令连续执行 3 轮联合测试。

```sh
case_dir=apps/axvisor/normal/componentized-kernel/vm-startup-time-test
python3 "$case_dir/measure.py" --runs 3 --case both \
  --board-type '<board-type>' \
  --server '<board-server>' \
  --port '<board-port>'
```

| 参数 | 采样方式 |
| --- | --- |
| `--runs 3 --case startup` 或 `--runs 3` | 每轮启动新的 AxVisor，确认 VM1 尚未创建，测量一次启动 |
| `--runs 3 --case restart` | 同一会话中先启动一次 VM1 作为准备，再连续测量三次原地复位 |
| `--runs 3 --case both` | 每轮启动新的 AxVisor，分别测量一次启动和一次重启 |

连续申请新会话时预留 12 秒供板卡服务释放上一次租约，不计入启动时间。自动模式在每次进入客户机后执行 `uname`，核对本次构建的版本和 `aarch64` 架构。需要重启时，脚本自动返回 AxVisor 并用 `vm list` 确认 VM1 正在运行。每个会话结束时自动释放板卡。

脚本分项输出各轮耗时、最小值、最大值、平均值、中位数和通过轮数。所有样本均满足时间要求且 `uname` 检查成功时返回 0。若启动失败、串口超时或验证失败，检查终端输出，未完成的轮次不能计为通过。
