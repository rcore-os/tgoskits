# ostool

[![Check](https://github.com/drivercraft/ostool/actions/workflows/check.yaml/badge.svg)](https://github.com/drivercraft/ostool/actions/workflows/check.yaml)
[![Crates.io](https://img.shields.io/crates/v/ostool.svg)](https://crates.io/crates/ostool)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.70+-orange.svg)](https://www.rust-lang.org)

---

## 🌐 Language | 语言

**[English](README.en.md)** | **简体中文** (当前 | Current)

---

## 📖 项目简介

axloader 网络控制（唯一 v7 协议、串口自动绑定、反向 OTA）、持久 MAC 绑定、Web 管理、内建 QEMU 虚拟板和本地真实 FAT 磁盘验证设计见 [docs/axloader-network-control.md](docs/axloader-network-control.md)，完整接口契约见 [docs/api.md](docs/api.md)。

管理后台位于 `/admin/`，使用 React + shadcn/ui。新建开发板时可先选择电源模块并手动上电，再从实时发现列表选择或手工填写 MAC；保存后完成绑定。全部管理页面采用 SSE 推送更新，断线重连保留页面与编辑草稿。详见 [管理界面与事件协议](docs/admin-ui.md)。
不兼容的板卡 TOML 会在启动时移入板卡目录下的 `quarantine/`，保留原文件和原因，其余有效板卡继续加载。

**ostool** 是一个专为操作系统开发而设计的 Rust 工具集，旨在为 OS 开发者提供便捷的构建、配置和启动环境。它特别适合嵌入式系统开发，支持通过 Qemu 虚拟机和 U-Boot 引导程序进行系统测试和调试。

### ✨ 核心特性

- 🔧 **一体化工具链** - 集构建、配置、运行于一体的完整解决方案
- 🖥️ **现代化 TUI** - 基于终端的用户界面，提供直观的配置编辑体验
- ⚙️ **智能配置管理** - JSON Schema 驱动的配置验证和编辑
- 🚀 **多种启动方式** - 支持 Qemu 虚拟机和 U-Boot 硬件启动
- 🌐 **跨平台支持** - Linux、Windows 等多平台兼容
- 📦 **模块化架构** - 可扩展的组件设计，便于定制和集成

## 🏗️ 项目架构

CLI 负责编译和终端交互，服务负责运行程序、控制设备和回收资源。本机服务和实验室服务使用同一套运行时代码，各自维护会话与任务。两块板共用电源通道时需要排队，使用独立资源的板卡可以并行。详见[中文运行时指南与架构图](docs/runtime.md)。

### 核心组件

| 组件 | 功能描述 | 主要用途 |
|------|----------|----------|
| **ostool** | 主要工具包 | CLI 工具，构建和运行系统 |
| **ostool-core** | 硬件运行时组件 | 资源调度、任务记录、设备发现、电源控制与产物存储 |
| **ostool-service** | 共享服务与客户端 | 会话、任务、文件、串口和部署策略 |
| **ostool-server** | 实验室服务 | 装配硬件组件、HTTP 接口和管理后台 |
| **jkconfig** | 配置编辑器 | TUI 配置编辑界面 |
| **fitimage** | FIT 镜像构建 | U-Boot 兼容的启动镜像生成 |
| **uboot-shell** | U-Boot 通信 | 串口通信和命令执行 |

### 技术栈

- **Rust** - 核心开发语言，提供内存安全和性能
- **Ratatui** - 现代化 TUI 框架
- **JSON Schema** - 配置验证和类型安全
- **Tokio** - 异步运行时
- **Serialport** - 串口通信
- **Clap** - 命令行参数解析

## 🚀 快速开始

### 安装

```bash
# 从 crates.io 安装
cargo install ostool

# 或从源码构建
git clone https://github.com/drivercraft/ostool.git
cd ostool
cargo install --locked --path ostool
```

### 本机与实验室共用服务

首次使用本机硬件或运行 QEMU 时，CLI 会自动启动当前用户的本机服务。只编译项目无需启动服务。默认安装不构建 Web UI，也不要求 Node、pnpm 或 systemd。已有 HTTP(S) 地址仍指向原实验室，连接失败会报错。需要切换到本机时，在下方全局配置中使用 `local://service/`，删除端口覆盖并关闭远端 OAuth。本机连接始终需要用户私有凭证。临时指定 `--server local://service/` 时，客户端会忽略低优先级配置里的远端端口和 OAuth 设置，不必修改原配置。请勿同时传入 `--port`。

```sh
ostool service status
ostool run qemu
ostool job --server local://service/ list
ostool job --server local://service/ log JOB_ID
ostool service stop
```

`ostool device scan` 列出本机设备。核对身份后用 `ostool board setup board.toml` 登记。用 `ostool board run --board ID --wait-timeout 60s` 等待指定板卡。可选的 `ostool studio` 使用预编译的管理界面。详见[架构、部署与迁移](docs/runtime.md)。

### 基本使用

#### 1. 查看帮助

```bash
# 查看主帮助
ostool --help

# 查看构建帮助
ostool build --help

# 查看运行帮助
ostool run --help

# 查看配置帮助
ostool menuconfig --help
```

#### 2. 配置管理

```bash
# 使用 TUI 编辑构建配置
ostool menuconfig

# 配置 QEMU 运行参数
ostool menuconfig qemu

# 配置 U-Boot 运行参数
ostool menuconfig uboot
```

#### 3. 构建系统

```bash
# 构建项目（使用默认配置文件 .build.toml）
ostool build

# 指定配置文件构建
ostool build --config custom-build.toml

# 临时覆盖 Cargo package / binary target
ostool build --config custom-build.toml --package paging-test --bin basic

# 临时构建 Cargo test target
ostool build --config custom-build.toml --package paging-test --test kernel_axtest

# 在指定工作目录中构建
ostool --workdir /path/to/project build
```

#### 4. 运行系统

```bash
# 使用 Qemu 运行
ostool run qemu

# 使用 Qemu 运行并启用调试
ostool run qemu --debug

# 使用 Qemu 运行并转储 DTB 文件
ostool run qemu --dtb-dump

# 指定 Qemu 配置文件运行
ostool run qemu --qemu-config my-qemu.toml

# 临时覆盖 Cargo package / binary/test target 后运行
ostool run qemu --package paging-test --bin basic

# 使用 U-Boot 运行
ostool run uboot

# 指定 U-Boot 配置文件运行
ostool run uboot --uboot-config my-uboot.toml

# 配置远端开发板服务器
ostool board config

# 查看远端开发板类型
ostool board ls

# 连接指定开发板
ostool board connect -b OrangePi-5-Plus --board-id OrangePi-5-Plus-2

# 在远端开发板上运行
ostool board run

# 在远端开发板上运行指定 Cargo binary/test target
ostool board run --package paging-test --bin basic
```

> 交互退出：在串口终端（如 `ostool run uboot`）中，按下 `Ctrl+A` 后再按 `x`，工具会检测到该序列并优雅退出，不会将按键发送到目标设备。

Unix 交互终端按原始字节转发客户机输入输出，不主动开启鼠标捕获。鼠标模式由客户机应用控制；光标位置回复和括号粘贴序列完整透传。普通 shell 可使用宿主终端的鼠标选择与粘贴。串口退出前缀启用时，连续输入两次 `Ctrl+A` 可发送一个字面 `Ctrl+A`。

串口会话通过有界通道隔离串口与 WebSocket 的收发。单条二进制或解码后的 `tx` 命令上限为 256 KiB；队列满时会话明确失败，不静默丢字节。详见 [服务器串口传输说明](ostool-server/README.md#serial-transport)。

客户端 `connect_serial_stream()` 为收发分别持有缓冲端点：远端关闭或报错后，接收方读完已收到的数据便结束；停止本地发送也能独立触发 WebSocket 关闭，不必等待接收方先退出。

> 更多键盘快捷键映射可参考源码 `ostool/src/sterm/mod.rs`。

## ⚙️ 配置文件

ostool 使用多个独立的 TOML 配置文件，每个文件负责不同的功能模块：

### 构建配置 (.build.toml)

构建配置文件定义了如何编译你的操作系统内核。

#### Cargo 构建系统示例

```toml
[system]
# 使用 Cargo 构建系统
system = "Cargo"

[system.Cargo]
# 目标三元组
target = "aarch64-unknown-none"

# 包名称
package = "my-os-kernel"

# 二进制 target 名称。包内只有一个 binary 时可省略；
# 包内有多个 binary 时建议设置，或在命令行传 `--bin <name>`。
bin = "my-os-kernel"

# test target 名称。用于构建可执行 `[[test]]` 目标，例如 `harness = false`
# 的内核测试；与 `bin` 互斥，也可在命令行传 `--test <name>`。
# test = "my-os-kernel-axtest"

# 启用的特性
features = ["page-alloc-4g"]

# 日志级别
log = "Info"

# 环境变量
env = { "RUSTFLAGS" = "-C link-arg=-Tlinker.ld" }

# Cargo 构建 profile，可选值为 "Debug" 或 "Release"。
# 省略时保持兼容行为：QEMU --debug 使用 Debug，其它构建/运行使用 Release。
profile = "Release"

# 如需禁用从 someboot build-info.toml 自动注入 Cargo 参数，可显式设置为 true。
# disable_someboot_build_config = true

# 额外的 cargo 参数
args = []

# 构建前执行的命令
pre_build_cmds = ["make prepare"]

# 构建后执行的命令
post_build_cmds = ["make post-process"]

# 可选兼容字段。U-Boot、board 和 UEFI QEMU 运行会自动准备所需 BIN。
to_bin = false
```

命令行 `--package`/`--bin`/`--test` 会先覆盖 `.build.toml` 中的 Cargo 包/目标选择，再用于
`${package}` 变量展开和 someboot `build-info.toml` 自动参数注入。

#### ELF 分析产物

在 `.build.toml` 根级启用需要的分析产物。三个开关均默认为 `false`；未启用时不会调用分析工具，也不会登记分析文件。

```toml
[artifacts.analysis]
disassembly = true
elf_info = true
symbols = true
```

分析在既有的构建后钩子完成后执行，并始终读取同一个保留的原始 ELF：Cargo 构建使用 Cargo 解析出的已选可执行文件（因此会遵循 `package`、`bin`、`test` 和 `profile`），自定义构建使用 `elf_path`。Cargo 的运行时产物可能已完成复制或转换，但分析仍使用该原始源文件，因此三类分析产物描述的是原始输入，而不是运行时副本。

文件与该原始 ELF 放在同一目录，且在完整源文件名后追加稳定后缀：`<ELF>.disassembly`、`<ELF>.elf-info` 和 `<ELF>.symbols`。它们不受 `--bin-dir` 影响。每次构建都会重新生成当前请求的文件并刷新本次产物登记；后来关闭某一开关不会删除磁盘上已有的对应文件。

`elf-info` 给出从 ELF 对象解析出的架构、入口地址、各 `PT_LOAD` 段（包含物理和虚拟地址），以及存在时的 `__executable_start`，并附加 `llvm-readobj` 的详细输出。若 ELF 没有需要的符号，会在输出中明确说明而不是使构建失败。

这些功能使用现有 Rust 工具链中的 LLVM 工具；若缺少它们，运行 `rustup component add llvm-tools` 安装。无需安装 `cargo-binutils` 包装器。工具缺失、工具返回非零，或输入不是可解析的 ELF 时，构建会在启动 runner 前失败。

库调用方可通过 `build::cargo_run_with_config` 为 Cargo 构建传入完整 `BuildConfig`。`build::prepare_with_config` 为两种构建系统准备运行时与分析产物，随后由调用方加载 runner 配置并运行。既有 `cargo_build` 与 `cargo_run` 使用默认分析配置。直接构造 `BuildConfig` 时添加 `artifacts: Default::default()`：

```rust
let config = BuildConfig {
    system,
    artifacts: Default::default(),
};
```

#### 自定义构建系统示例

```toml
[system]
# 使用自定义构建系统
system = "Custom"

[system.Custom]
# 构建命令
build_cmd = "make ARCH=aarch64 A=examples/helloworld"

# 生成的 ELF 文件路径
elf_path = "examples/helloworld/helloworld_aarch64-qemu-virt.elf"

# 可选兼容字段。U-Boot、board 和 UEFI QEMU 运行会自动准备所需 BIN。
to_bin = false
```

### QEMU 配置 (.qemu.toml)

QEMU 配置文件定义了虚拟机的启动参数。

```toml
# QEMU 启动参数
args = ["-machine", "virt", "-cpu", "cortex-a57", "-nographic"]

# 启用 UEFI 引导
uefi = false

# 可选：宿主镜像和传给宿主内核的命令行
initramfs = "images/host.cpio.gz"
cmdline = "console=ttyAMA0 rdinit=/init -- rescue"

# 可选兼容字段。UEFI QEMU 会自动准备所需 BIN。
to_bin = false

# 失败运行的正则表达式（用于自动检测）
fail_regex = ["panic", "error", "failed"]
```

### U-Boot 配置 (.uboot.toml)

U-Boot 配置文件定义了硬件启动参数。

```toml
# 串口设备
serial = "/dev/ttyUSB0"

# 波特率
baud_rate = "115200"

# 设备树文件（可选）
dtb_file = "tools/device_tree.dtb"

# 可选：FIT ramdisk 和 U-Boot bootargs
initramfs = "images/host.cpio.gz"
cmdline = "console=ttyS0 rdinit=/init"

# 内核加载地址（可选）
kernel_load_addr = "0x80080000"

# 板子重置命令（可选）
board_reset_cmd = "reset"

# 板子断电命令（可选）
board_power_off_cmd = "poweroff"

# 失败启动的正则表达式
fail_regex = ["Boot failed", "Error loading kernel"]

# 网络启动配置（可选）
[net]
interface = "eth0"
board_ip = "192.168.1.100"
```

`BootPayloadConfig` 的 `cmdline` 与 `initramfs` 相互独立且都可省略；它们是 QEMU、board 与 U-Boot 的顶层运行配置，不属于构建配置。`initramfs` 是宿主归档，与 Linux guest 的 initrd 分开配置。QEMU 直启时，ostool 将这两项分别作为 `-append` 和 `-initrd` 传给 QEMU。具体支持情况取决于 QEMU 机型和内核镜像，直启不受 HTTP Boot 的命令行长度和字符集限制。启用 UEFI 时，ostool 将它们写入 ESP 的 `EFI/BOOT/cmdline.txt` 和 `EFI/BOOT/initramfs.cpio`。U-Boot 的 `generate_fit_image()` 将归档作为 FIT ramdisk，并在启动前设置 `bootargs`；生成 FIT 前会清除输入 DTB 中遗留的 `linux,initrd-start/end` 及与其完全对应的内存预留；若 FIT 包含 ramdisk，U-Boot 会写入本次启动的实际范围。串口命令路径暂不接受含单引号的 `cmdline`。board HTTP Boot 将归档和内核上传到同一 session，服务端记录归档大小与 SHA-256。设备控制协议只支持 v7：设备先由 `/api/v1/status` 上报 `protocol_version: 7`，所有 boot、serial、OTA mutation 以及 CLI 向 server 的 files/kernel 上传都携带 `X-Axloader-Protocol-Version: 7`；缺失或错误版本在任何写入、串口接管或 body 解析前返回固定 `unsupported_protocol`。服务端只负责传输、长度/摘要、会话、代次和绑定；ELF 的 machine、格式、装载范围及本地 EFI 入口由 axloader 根据目标机自身规则检查。cmdline 通过 EFI LoadOptions、initramfs 通过 TGOS `BootPayload` 交接。归档上限为 256 MiB，cmdline 上限为 4095 字节且仅允许可打印 ASCII 和空格。实体板卡的固件和内核须实现对应交接协议。

HTTP Boot 不持久保存 `boot_arch`，也不会自动迁移旧配置；`httpboot` 是唯一现行 wire/config kind。CLI 直接上传实际文件字节，不发送架构、镜像格式或入口 Header，也不会因 `Architecture::Unknown`、未列举的 `e_machine` 或 ELF32 在主机侧提前拒绝。axloader 上报的 `arch` 是开放的非空显示字符串并原样展示；设备身份与关联仍由 MAC、`boot_epoch`、串口 serial ID 和 binding 核对。真实镜像不兼容时由设备以开放 `{code,message}` 错误明确拒绝，主机保留并展示首个终态错误。

OTA 镜像对服务端是不透明的字节：`OtaStore` 接受非空且不超过 32 MiB 的内容，保存标签、长度与 SHA-256，下发前校验存储完整性；PE/COFF 格式、`Machine` 和平台可加载性由 axloader 判定。服务端和 Web UI 不按 CPU 架构限制 OTA，离线可排队，缺失实际 `ota` 状态时保留可见的等待原因。当前反向 OTA 仍使用 `PUT /api/v1/ota/image`、`POST /api/v1/ota/confirm` 和 `boot_epoch`；旧 discovery/poll/OTA 下载路由不保留。

设备返回 `202` 仅表示请求已接受或启动载荷已准备、即将交接，不代表内核已经成功运行；成功仍需串口输出或 OTA 新槽实际运行确认。boot job 的 `422` 是事务终态：首个 `code/message` 保留在 failed job 并可查询，后续 PUT/start 不会重新解析或重发大缓冲；`400`/`413` 也作为明确拒绝稳定展示。普通 OTA 已接受镜像后的重启失联继续走既有 trial/confirm 流程，不能误判为 boot failed。`POST start` 响应不确定时只查询同一 `boot_epoch + boot_id`，仅在状态仍为 `ready` 时同 ID 重试一次；failed 按终态处理，其他结果报告“交接结果未确认”，不自动 DELETE、重建事务、更换 ID 或跨代重启。完整契约见[启动事务](docs/axloader-network-control.md#21-启动事务)和[装载器升级](docs/axloader-network-control.md#22-装载器升级)。

### 有序 Shell 初始化步骤

QEMU、U-Boot 和 board 配置都使用 `shell_check_steps` 描述有序的 shell 命令与结果检查。例如先从 Axvisor shell 切换到 VM console，再在 guest shell 中执行测试命令：

```toml
fail_regex = ["(?i)failed|panic"]

shell_check_steps = [
  { shell_prefix = "axvisor:/$", shell_cmd = "vm console 1" },
  { shell_prefix = "root@starry:/root #", shell_cmd = "pwd && echo 'starry guest test pass'", success_regex = ["(?m)^starry guest test pass\\s*$"], fail_regex = ["(?i)failed|panic"], timeout = 30 },
]
```

数组下标就是执行顺序。需要发送命令的步骤必须能取得非空 `shell_prefix`；后续命令步骤省略它时会自动继承前一步的 prefix，显式写空字符串会报错。`shell_cmd` 可以省略，此时该步骤不等待 prompt、不发送命令，只按 `success_regex`/`fail_regex` 检查输出，适合 profile autorun 或内核自行运行测试的场景。

步骤同时配置 `success_regex` 和 `fail_regex` 时，ostool 会先检查失败表达式，再检查成功表达式；任意一个成功表达式匹配后就进入下一步，任意一个失败表达式匹配则测试失败。只配置 `fail_regex` 会因为没有成功完成条件而被拒绝。`timeout` 是命令步骤发送完成后的等待秒数，且必须大于 0；不发送命令的被动步骤应使用顶层总 `timeout`。

如果一步没有配置 `success_regex` 和 `fail_regex`，命令完成 write/flush 后直接进入下一步。最后一步完成后，整个 shell-check 序列即视为测试成功。顶层 `fail_regex` 和 `timeout` 分别是全局失败条件和总超时；步骤内 `fail_regex` 只在当前步骤等待结果时生效。

顶层 `success_regex` 已移除；成功条件必须放到相应的 `shell_check_steps` 步骤中。步骤的 prefix、命令和正则支持普通变量展开。board 的 `${boardServerIp}`、`${boardServerHttpBaseUrl}` 和 `${sessionFile:<relative-path>}` 仅在每一步的 `shell_cmd` 中展开。

只检查自行产生的输出时，可以使用无命令步骤：

```toml
[[shell_check_steps]]
success_regex = ["(?m)^TEST_PASSED\\s*$"]
```

这是一次配置硬切换：旧的顶层 shell prefix/command、旧步骤数组及旧步骤命令字段已经移除，旧配置需要整体迁移到 `shell_check_steps`，不会被兼容读取。

U-Boot 进入 shell 时默认通过 `<INTERRUPT>` 自动识别 prompt。某些厂商 U-Boot 会给
中断提示加时间戳，例如 `=> [   2.209] <INTERRUPT>` 或
`[ 115.141] <INTERRUPT>`；ostool 会内建识别这些格式，无需额外配置。

对于运行在 Axvisor 后面的 Starry guest，把旧的顶层成功表达式放到执行 guest 命令的步骤中；这样该步骤自己的 success/fail 负责判断命令结果，顶层 fail 继续兜底整个运行过程。

### 环境变量支持

配置文件支持环境变量替换，使用 `${env:VAR_NAME:-default}` 格式：

```toml
# .uboot.toml 示例
serial = "${env:SERIAL_DEVICE:-/dev/ttyUSB0}"
baud_rate = "${env:BAUD_RATE:-115200}"
```

### Board 全局配置 (`~/.ostool/config.toml`)

`ostool board` 系列命令默认读取用户级全局配置。首次执行相关命令时，如果该文件不存在，会自动创建默认配置：

```toml
[board]
server = "local://service/"
auth_mode = "disabled"
```

可以通过下面的命令打开 TUI 编辑器修改：

```bash
ostool board config
```

远端 `server` 应使用包含 `http://` 或 `https://` 的完整 URL；可选的 `port` 会覆盖 URL 中的端口。为兼容旧的局域网配置，裸 IPv4 或 IPv6 地址会自动补为 `http://`。基线版本写出的 `server_ip` / `port` 也会在读取时迁移为 `server` / `port`，下一次保存配置时只写新格式；无 scheme 的主机名不支持。项目级 `.board.toml` 中的 `server` / `port` 仍可用于 `ostool board run`，其优先级低于命令行参数，高于全局配置。

`ostool board connect -b <BOARD_TYPE>` 会按类型分配任意空闲开发板；需要连接某一块具体开发板时，可以额外传入 `--board-id <BOARD_ID>`。

`.board.toml` 可以用 `session_files` 声明相对于配置文件目录的共享文件。调用方通过
`BoardRunRequest::with_session_files` 提供该目录，ostool 会在 board session
建立后按原相对路径上传，并在每个 `shell_check_steps` 的 `shell_cmd` 中展开
`${boardServerIp}`、`${boardServerHttpBaseUrl}` 和
`${sessionFile:<relative-path>}`。绝对路径、`..`、符号链接逃逸、重复路径及缺失
文件都会在运行前被拒绝；接口不提供 alias 或上传改名。

### 公网开发板认证

局域网直接连接 `ostool-server` 时保留上述匿名 HTTP 配置。公网认证网关使用完整 HTTPS 地址：

```toml
[board]
server = "https://203.0.113.10:8443"
auth_mode = "required"
```

登录使用浏览器设备授权流程，或从标准输入导入在 Web 管理台创建的个人访问令牌（PAT）：

```bash
ostool login --server https://203.0.113.10:8443
printf '%s' "$OSTOOL_PAT" | ostool login --with-token --server https://203.0.113.10:8443
ostool auth status --server https://203.0.113.10:8443
ostool logout --server https://203.0.113.10:8443
```

OAuth 登录会自动刷新短期 access token；PAT 直接用于 Bearer 认证，不会刷新。凭据优先保存到系统 credential store；不可用时会警告并退回用户级凭据文件。自动化场景可设置 `OSTOOL_BOARD_ACCESS_TOKEN`，该 token 不保存也不刷新。

公网认证必须使用 HTTPS。客户端仅使用系统信任库验证证书；部署组织私有 CA 时，需由运维将其根证书安装到客户端系统。不要使用 HTTP、跳过证书验证或把 token 放进配置文件。

## 🛠️ 子项目详解

### JKConfig - 智能配置编辑器

**JKConfig** 是一个基于 JSON Schema 的 TUI 配置编辑器，提供以下功能：

#### 主要特性

- 🎯 **智能界面生成** - 自动从 JSON Schema 生成编辑界面
- 🔒 **类型安全** - 支持复杂数据类型和验证规则
- 📝 **多格式支持** - TOML、JSON 格式读写
- 💾 **自动备份** - 保存时自动创建备份文件
- ⌨️ **快捷键支持** - Vim 风格的键盘操作

#### 使用方法

```bash
# 安装
cargo install jkconfig

# 编辑配置
jkconfig -c config.toml -s config-schema.json

# 自动检测 schema
jkconfig -c config.toml
```

#### 键盘快捷键

```text
导航：
↑/↓ 或 j/k     - 上下移动
Enter          - 编辑项目
Esc            - 返回上级

操作：
S              - 保存并退出
Q              - 不保存退出
C              - 清除当前值
M              - 切换菜单状态
Tab            - 切换选项
~              - 调试控制台
```

### FitImage - FIT 镜像构建工具

**FitImage** 是用于创建 U-Boot 兼容的 FIT (Flattened Image Tree) 镜像的专业工具：

#### 主要特性

- 🏗️ **标准 FIT 格式** - 完全符合 U-Boot FIT 规范
- 📦 **多组件支持** - 内核、设备树、ramdisk 等
- 🗜️ **压缩功能** - gzip 压缩减少镜像大小
- 🔐 **校验支持** - CRC32、SHA1 等多种校验算法
- 🎯 **架构兼容** - ARM、ARM64 等多种架构

#### 使用示例

```rust
use fitimage::{FitImageBuilder, FitImageConfig, ComponentConfig};

// 创建 FIT 镜像配置
let config = FitImageConfig::new("My FIT Image")
    .with_kernel(
        ComponentConfig::new("kernel", kernel_data)
            .with_type("kernel")
            .with_arch("arm64")
            .with_load_address(0x80080000)
    )
    .with_fdt(
        ComponentConfig::new("fdt", fdt_data)
            .with_type("flat_dt")
            .with_arch("arm64")
    );

// 构建镜像
let mut builder = FitImageBuilder::new();
let fit_data = builder.build(config)?;

// 保存文件
std::fs::write("image.fit", fit_data)?;
```

## 🎯 使用场景

### 1. 本地开发工作流

```bash
# 1. 初始化项目
git clone <your-os-project>
cd <your-os-project>

# 2. 使用 menuconfig 配置构建参数
ostool menuconfig

# 3. 配置 QEMU 运行参数
ostool menuconfig qemu

# 4. 构建项目
ostool build

# 5. 使用 Qemu 运行
ostool run qemu

# 6. 启用调试模式运行
ostool run qemu --debug
```

### 2. 远程构建和硬件测试

```bash
# 1. 使用 menuconfig 配置自定义构建
ostool menuconfig

# 2. 配置 U-Boot 运行参数
ostool menuconfig uboot

# 3. 执行构建
ostool build

# 4. 通过 U-Boot 启动到硬件
ostool run uboot

# 5. 指定自定义 U-Boot 配置
ostool run uboot --uboot-config custom-uboot.toml
```

### 3. 嵌入式系统开发

- 🎯 **多架构支持** - ARM64、RISC-V64 等多种架构
- 🔧 **设备树管理** - 自动处理 DTB 文件和设备树配置
- 📡 **网络启动** - 支持 TFTP 网络启动和远程加载
- 🖥️ **串口调试** - 实时串口监控和调试信息输出
- 🔐 **FIT 镜像** - 创建 U-Boot 兼容的 FIT 启动镜像
- ⚡ **自动化构建** - 支持构建前后脚本和自定义命令

### 4. 高级调试场景

```bash
# 启用详细日志
RUST_LOG=debug ostool run qemu

# 转储 DTB 文件用于调试
ostool run qemu --dtb-dump

# 在指定工作目录中操作
ostool --workdir /path/to/kernel build
ostool --workdir /path/to/kernel run qemu
```

## 🔧 高级配置

### U-Boot 网络启动设置

```bash
# TFTP 需要 root 权限绑定 69 端口
sudo setcap cap_net_bind_service=+eip $(which ostool)
```

配置了网络接口但未指定 `net.tftp_dir` 时，服务仅在传输期间通过该接口提供当前 FIT。使用已有 Linux TFTP 根目录（例如 `net.tftp_dir = "/srv/tftp"`）时，ostool 会在
`/srv/tftp/ostool` 下暂存 FIT 镜像，并在任务结束后使用普通用户权限删除暂存目录。
请为该目录配置专用用户组：

```bash
# 首次配置
sudo groupadd ostool
sudo usermod -aG ostool "$USER"
sudo install -d -o root -g ostool -m 2775 /srv/tftp/ostool
```

配置完成后，重新登录；也可以在当前终端启动一个已应用新用户组的 shell：

```bash
newgrp ostool
```

如果 `ostool` 组已经存在，可以跳过 `groupadd`。执行 `newgrp ostool` 或重新登录后，
新用户组权限才会生效；不需要重启 `tftpd-hpa`。ostool 不会在任务结束时使用
`sudo rmdir`；目录缺少组写权限时，清理操作会返回错误。

### 调试配置

```toml
[qemu]
args = "-s -S"  # 启用 GDB 调试

[uboot]
# 启用详细日志
log_level = "debug"
```

## 🐛 故障排除

### 常见问题

**Q: U-Boot 启动失败？**
A: 检查以下几点：
- 串口设备路径是否正确（`/dev/ttyUSB0` 或其他）
- 串口权限是否足够（可能需要 `sudo usermod -a -G dialout $USER`）
- 波特率设置是否与硬件匹配
- 设备树文件路径是否正确

**Q: Qemu 无法启动？**
A: 检查以下几点：
- 构建生成的内核文件是否存在
- QEMU 配置中的架构参数是否正确
- 是否安装了对应架构的 QEMU（如 `qemu-system-aarch64`）

**Q: 构建失败？**
A: 检查以下几点：
- 构建配置文件格式是否正确
- 自定义构建命令是否能在终端中执行
- 目标架构的交叉编译工具链是否安装

**Q: 配置文件格式错误？**
A: 检查以下几点：
- TOML 语法是否正确（使用在线 TOML 验证器）
- 配置文件是否使用了正确的字段名
- 数组和字符串格式是否符合规范

**Q: menuconfig 无法启动？**
A: 检查以下几点：
- 终端是否支持 TUI 界面
- 是否安装了必要的依赖（如 ncurses）
- 配置文件权限是否正确

### 调试技巧

```bash
# 启用详细日志
RUST_LOG=debug ostool run qemu

# 查看完整的命令行帮助
ostool --help
ostool build --help
ostool run --help
ostool run qemu --help
ostool run uboot --help
ostool menuconfig --help

# 检查配置文件是否被正确加载
RUST_LOG=debug ostool build 2>&1 | grep -i config

# 在指定工作目录中调试
ostool --workdir /path/to/project build
```

### 权限问题解决

```bash
# 将用户添加到 dialout 组以访问串口设备
sudo usermod -a -G dialout $USER
# 重新登录或重启使权限生效

# 或者临时使用 sudo 运行
sudo ostool run uboot
```

## 🤝 贡献指南

我们欢迎社区贡献！请遵循以下步骤：

1. **Fork** 本仓库
2. **创建** 特性分支 (`git checkout -b feature/amazing-feature`)
3. **提交** 更改 (`git commit -m 'Add some amazing feature'`)
4. **推送** 到分支 (`git push origin feature/amazing-feature`)
5. **创建** Pull Request

### 开发环境设置

```bash
git clone https://github.com/drivercraft/ostool.git
cd ostool
cargo build
cargo test
```

## 📄 许可证

本项目采用双重许可证：

- [MIT License](LICENSE)
- [Apache License 2.0](LICENSE)

## 🔗 相关链接

- [GitHub 仓库](https://github.com/ZR233/ostool)
- [Crates.io 包](https://crates.io/crates/ostool)
- [问题反馈](https://github.com/ZR233/ostool/issues)
- [文档 Wiki](https://github.com/ZR233/ostool/wiki)

## 🙏 致谢

感谢所有为 ostool 项目做出贡献的开发者和用户！
