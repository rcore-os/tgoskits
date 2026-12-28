---
sidebar_position: 3
sidebar_label: "ostool 使用"
---
# ostool 使用

`ostool` 是面向操作系统开发的构建和运行工具。它在本机准备内核产物，再通过 `ostool-server` 申请远程开发板、传输启动文件、控制启动流程并转发串口。使用公网租赁平台时，客户端还要先完成用户登录，平台再按有效租约决定是否允许创建板卡会话。

本文先说明 `ostool` 的工作边界和配置文件，再以 Banana Pi BPI-SM10 运行 StarryOS 为完整示例。TGOSKits 对开发板命令的封装见[板卡管理](../build/board.md)。

## 1. 工作方式

`ostool` 同时支持 QEMU、本地 U-Boot 串口和远程开发板。本文主要使用 `ostool board` 命令组，它把本地的构建产物与远程板卡会话连接起来。

### 1.1 客户端与服务端

`ostool` 命令行客户端运行在开发者电脑上，`ostool-server` 运行在连接实体开发板的服务器上。客户端负责读取项目配置、准备内核和发起请求；服务端负责分配板卡、向板卡提供临时文件、控制电源或启动程序，以及在客户端与串口之间转发数据。

一次 `ostool board run` 的主要流程如下。构建和板卡运行是两个独立阶段，因此需要两份配置。

```mermaid
flowchart LR
    A["读取构建配置"] --> B["构建或定位内核产物"]
    B --> C["读取板卡运行配置"]
    C --> D["向 ostool-server 申请会话"]
    D --> E["传输内核并启动板卡"]
    E --> F["转发串口并检查运行结果"]
    F --> G["退出并释放会话"]
```

`board connect` 只执行会话申请和串口连接，不准备或启动新内核。`board run` 则执行图中的完整流程，适合反复构建和验证操作系统。

### 1.2 配置文件

`ostool` 把长期服务配置、单次内核构建方式和板卡启动方式分开保存。这三类配置的作用范围不同。

| 配置 | 典型路径 | 作用 |
| --- | --- | --- |
| 全局板卡服务配置 | `~/.ostool/config.toml` | 保存默认 `server`、`port` 和 `auth_mode` |
| 构建配置 | `.build.toml` 或 `--config <PATH>` | 定义怎样构建内核，或者到哪里取已构建的 ELF |
| 板卡运行配置 | `.board.toml` 或 `--board-config <PATH>` | 定义 `board_type`、加载地址、启动命令、超时和成败判定规则 |

`board run` 默认读取 Cargo 工作区根目录的 `.build.toml` 和 `.board.toml`，命令行显式传入的 `--config` 和 `--board-config` 优先于这两份默认文件。`--board-type`、`--server` 和 `--port` 又可以覆盖板卡运行配置或全局配置中的同名值。实际项目应优先保存配置文件，只把临时变更放在命令行中。

### 1.3 命令分组

`ostool` 的命令按构建、本地运行、远程板卡和认证分组。命令共用同一套构建产物准备逻辑，但运行器不同。

| 命令 | 用途 |
| --- | --- |
| `ostool build` | 只按构建配置生成或准备内核产物 |
| `ostool run qemu` | 构建后使用 QEMU 配置在本机运行 |
| `ostool run uboot` | 构建后通过本地串口与 U-Boot 运行 |
| `ostool board ls` | 查询服务端可申请的板卡类型 |
| `ostool board connect` | 申请板卡并打开串口，不部署新内核 |
| `ostool board run` | 准备内核、申请板卡、启动并检查结果 |
| `ostool board config` | 编辑客户端的默认板卡服务地址 |
| `ostool login`、`ostool auth status`、`ostool logout` | 管理需要认证的板卡服务凭据 |

`ostool menuconfig` 用于交互式编辑默认配置。脚本和可复现的项目流程应显式传入已经审查的 TOML 文件，避免依赖某台开发机上的交互式选项。

### 1.4 板卡命令参数

`ostool board run` 同时接受构建选项和板卡选项。下表按 `ostool 0.33.3` 的命令行帮助整理。使用其他版本时，可用 `ostool board run --help` 和 `ostool board connect --help` 核对参数。

| 参数 | 适用命令 | 含义 |
| --- | --- | --- |
| `-m, --manifest <PATH>` | `ostool` 全局 | 指定用于确定工作区的 Cargo manifest；在 TGOSKits 根目录执行时通常不需要 |
| `-c, --config <PATH>` | `board run` | 指定构建配置；省略时读取工作区根目录的 `.build.toml` |
| `--package <NAME>` | `board run` | 覆盖软件包名，仅适用于 `system.Cargo` 构建配置；`Custom`（预构建）配置下传入会让命令报错退出 |
| `--bin <NAME>` | `board run` | 选择 binary target，仅适用于 `system.Cargo` 构建配置，不能与 `--test` 同时使用；`Custom`（预构建）配置下传入会让命令报错退出 |
| `--test <NAME>` | `board run` | 选择 test target，仅适用于 `system.Cargo` 构建配置，不能与 `--bin` 同时使用；`Custom`（预构建）配置下传入会让命令报错退出 |
| `--board-config <PATH>` | `board run` | 指定板卡运行配置；省略时读取 Cargo 工作区根目录的 `.board.toml` |
| `-b, --board-type <TYPE>` | `board run`、`board connect` | 选择服务端登记的板卡类型；在 `board run` 中会覆盖 TOML 内的 `board_type`，在 `board connect` 中为必需参数 |
| `--board <ID>` | `board run` | 限定本次启动使用的具体板卡 ID |
| `--wait-timeout <时长>` | `board run` | 等待分配板卡的时间，默认为 `60s`，与启动超时 `timeout` 分开计算 |
| `--board-id <ID>` | `board connect` | 在所选板卡类型中指定一块开发板；省略时由服务端分配 |
| `--server <URL>` | `board ls`、`board connect`、`board run` | 临时覆盖服务地址；可包含协议和端口 |
| `--port <PORT>` | `board ls`、`board connect`、`board run` | 临时覆盖服务端口；也会覆盖 `--server` URL 中已写的端口 |

`board run` 中服务端点的优先级为命令行、板卡运行配置、`~/.ostool/config.toml`。只在需要临时切换服务或板型时使用覆盖参数，固定流程应使用 TOML 保存配置。

## 2. 安装并配置客户端

安装客户端后，在全局配置中填写租赁平台的 HTTPS 地址并启用认证，再按第 3、4 节登录并确认租约。

### 2.1 选择客户端

可以从 crates.io 安装独立客户端，也可以使用本地源码构建。以下命令安装 TGOSKits 当前 `Cargo.lock` 锁定的版本。

```bash
cargo install ostool@0.33.3 --locked
command -v ostool
ostool --version
```

如果已有 `ostool` 源码，也可以在单独的终端里临时使用本地构建。以下命令假设源码位于 `~/ostool`。关闭该终端后，其他终端仍使用原来的客户端。

```bash
(cd "$HOME/ostool" && cargo build --locked -p ostool --bin ostool)
export PATH="$HOME/ostool/target/debug:$PATH"
command -v ostool
ostool --version
```

`command -v ostool` 应指向本次构建的可执行文件。这个选择只影响直接运行的 `ostool` 命令。`cargo xtask starry board` 使用编译进任务工具的 Rust 库，详见第 5.4 节。

### 2.2 配置公网服务

在 `~/.ostool/config.toml` 中添加或更新 `[board]` 表。将示例中的 `server` 替换为租赁平台提供的完整 HTTPS 地址，保留其中的端口号。

```toml
[board]
server = "https://ostool.example.com"
auth_mode = "required"
```

如果已通过 `ostool board config` 设置服务地址，只需在配置文件中确认 `auth_mode` 为 `"required"`。

## 3. 登录与凭据

`ostool login` 默认使用浏览器设备授权。客户端会显示授权地址和一组短期用户码，并等待浏览器确认；授权成功后才会保存登录凭据。用户不应把用户码、设备码或令牌复制到文档、截图和聊天中。

### 3.1 完成浏览器授权

配置完成后，在终端启动登录。管理员后台账号不能代替普通用户账号完成这一步。

```bash
ostool login
```

终端会打印授权网址和 `Code`。按下面的顺序操作，保留当前命令等待授权结果：

1. 打开终端给出的授权网址。
2. 使用平台普通用户的邮箱和密码登录。
3. 核对页面与终端显示的用户码，然后确认授权。
4. 返回终端，等待 `Logged in successfully.`。

设备码由客户端在后台换取凭据，用户码只用于浏览器确认。两者都有有效期；页面提示无效、过期或已经使用时，重新执行 `ostool login`，使用新一组授权信息。

<!-- 截图占位：浏览器授权页面或等待授权的终端。建议路径：/img/build/development-board-rental/ostool-browser-authorization.png。加入截图前，使用 *** 遮盖用户码、设备码、用户名、邮箱和任何 token，不要保留可识别的开发板或租约信息。 -->

授权成功后，OAuth access token 到期时 `TokenManager` 会使用刷新凭据自动续签。凭据优先保存在系统 credential store；系统不支持时，`ostool` 会给出警告并退回用户级凭据文件。配置文件中不要写 token，也不要在截图中展示凭据文件内容。

### 3.2 检查状态并退出

状态命令用于确认服务地址、认证模式和凭据类型。首次登录前通常会看到 `auth_mode: Required` 和 `credential: none`；浏览器授权成功后，`credential` 应为 `OAuth`，还可能显示过期时间和权限范围，但不会打印 token 本身。

```bash
ostool auth status
```

使用结束后可以退出 CLI 登录。退出会清除客户端保存的登录凭据，但不会结束管理员创建的租赁记录。

```bash
ostool logout
```

再次执行 `ostool auth status` 时，已保存的浏览器登录凭据应显示为 `credential: none`。如果后续还要连接公网开发板，需要重新执行 `ostool login`。

## 4. 租赁与开发板会话

登录只证明客户端取得了当前用户的身份凭据，不代表账号已经获得开发板。网页首页的“立即申请”目前不能创建租赁，管理员必须先在后台为该普通用户建立一条当前有效的租赁。这是当前租赁平台的部署行为，不是 `ostool` 对所有服务端的通用要求。

### 4.1 确认有效租约

平台创建会话时会检查当前用户、请求的 `board_type`、标签、租赁状态和有效期。注册账号、登录网页或看到首页的空闲开发板，都不能替代管理员创建的有效租赁。

取得租赁后，可以列出当前服务返回的开发板类型。第 4.2 节以 `BananaPi-K3` 为例。连接其他板型时，将它替换为列表中的 `board_type`，不要填网页上的开发板 ID。

```bash
ostool board ls
```

如果列表中没有需要的类型，或创建会话时报“无对应开发板的租赁权限”，请管理员核对租赁用户、开发板型号、标签、状态和起止时间。有效租赁是准入权限，不等同于已经占用一块实体开发板。

### 4.2 连接串口

`board connect` 按 `--board-type` 请求一块匹配的开发板。分配成功后，终端会显示开发板型号、开发板 ID、会话 ID 和到期时间；开发板提供串口时，命令随后进入 `ostool` 串口终端。

```bash
ostool board connect --board-type BananaPi-K3
```

退出方式取决于当前活动界面。界面是 `ostool` 串口终端且启用了退出序列时，使用 `Ctrl+A`，松开后再按 `x`；这种界面既可能来自直接运行的 `ostool board connect`，也可能出现在 `cargo xtask board connect`，以及由 `ostool` 承载的 U-Boot 或 HTTP Boot 终端中。该按键序列不适用于 QEMU 或任意其他命令行提示符，遇到其他界面时应按对应文档或当前提示退出。不要强制结束管理开发板会话的进程，否则客户端可能来不及请求释放会话。

会话创建后，`ostool` 会自动发送保活请求。正常退出串口终端时，客户端会停止保活并尝试释放会话。释放会话不会删除或结束管理员维护的租赁。

## 5. StarryOS 板卡启动

TGOSKits 的 `dev` 分支已支持 Banana Pi BPI-SM10（SpacemiT K3）。两种启动方式共用第 5.2 节的 BusyBox 镜像和板卡运行配置。按是否需要单独检查内核产物选择一种即可。

| 启动方式 | 操作顺序 | 构建配置 |
| --- | --- | --- |
| 独立客户端 | 按第 5.1 至 5.3 节构建、准备镜像并部署 | `ostool board run` 读取预构建 ELF 的路径 |
| 任务工具 | 在第 5.1 节克隆并进入仓库，按第 5.2 节准备镜像和板卡运行文件，再执行第 5.4 节 | `cargo xtask starry board` 直接读取仓库中的 K3 构建配置 |

先用 `ostool board ls` 查询平台提供的板型。`BananaPi-K3` 行的 `AVAILABLE` 表示当前可分配数量，`TOTAL` 表示登记总数。列表中若还有 `BananaPi`，不要直接替换板型。本例要求分配到的会话显示 `boot_mode: uboot`。

### 5.1 构建 StarryOS 内核

从 `dev` 分支克隆仓库，使用 `test-suit/starryos/board/bananapi-k3/` 下的构建配置。该配置指定 RISC-V 目标，启用串口驱动，并将最大 CPU 数设为 16。

```bash
git clone --branch dev https://github.com/rcore-os/tgoskits.git
cd tgoskits
```

使用独立客户端时，在仓库根目录执行构建。已在 `dev` 分支的用户可以从这一步开始。使用第 5.4 节的任务工具时，跳过这条命令。

```bash
cargo xtask starry build \
  --config test-suit/starryos/board/bananapi-k3/build-riscv64gc-unknown-none-elf.toml
```

构建成功时，任务工具会打印 `[axbuild] starry artifact elf=...`，该路径是下一步要使用的 StarryOS ELF。如果没有看到这行或命令返回非零状态，先处理构建错误，不要继续申请板卡会话。

### 5.2 准备运行配置

本示例使用 BusyBox 初始内存文件系统启动。请在仓库根目录下载镜像，并创建 `tmp` 目录保存配置文件。解压目录须与下文的 `initramfs` 路径一致。

```bash
cargo xtask image pull initramfs-riscv64-busybox.cpio.gz --extract-dir target/axbuild/images
mkdir -p tmp
```

仅使用独立客户端时，才需要将以下内容保存为 `tmp/starry-bananapi-prebuilt.toml`。`build_cmd = "true"` 直接返回成功，使 `ostool` 使用已构建的 ELF；`elf_path` 相对于仓库根目录，`to_bin = true` 显式准备原始 BIN 产物。

```toml
[system.Custom]
build_cmd = "true"
elf_path = "target/riscv64gc-unknown-none-elf/release/starryos"
to_bin = true
```

将以下配置保存为 `tmp/starry-bananapi-board.toml`。两种启动方式都使用这份文件，并沿用第 2.2 节的全局服务配置。客户端在 BusyBox shell 就绪后发送命令，通过完整的启动标记判断成功。镜像传输参数和板卡 DTB 由服务端的板卡配置提供，本地不需要另行下载 DTB。

```toml
board_type = "BananaPi-K3"
kernel_load_addr = "0x102200000"
fit_load_addr = "0x140000000"
bootm_addr = "0x140000000"
initramfs = "${workspace}/target/axbuild/images/initramfs-riscv64-busybox.cpio.gz/initramfs-riscv64-busybox.cpio.gz"
cmdline = "earlycon=xscale,mmio32,0xd4017000 rdinit=/init"
fail_regex = [
  "(?i)\\bpanic(?:ked)?\\b",
  "(?i)segmentation fault",
  "(?i)SIGSEGV",
  "exit with code: 139",
  "failed to determine root device",
]
timeout = 600

# Initialize Ethernet before net list.
# Reuse the board-provided MAC instead of assigning a test MAC.
uboot_cmd = [
  'test -n "$ethaddr" || setenv ethaddr $eth1addr',
  'setexpr.l sm10_dline *0xd4282bf0',
  'setexpr sm10_dline $sm10_dline "|" 0x10001',
  'mw.l 0xd4282bf0 $sm10_dline 1',
  'setenv netretry no && setenv autoload no && dhcp && setenv autoload yes',
]

[[shell_check_steps]]
shell_prefix = "~ # "
shell_cmd = "echo STARRY_BPI_SM10_BOOT_OK"
success_regex = ['(?m)^(?:\x1b\[[0-9;]*m)*STARRY_BPI_SM10_BOOT_OK[ \t]*\r?$']
```

`uboot_cmd` 在进入 U-Boot shell 后、客户端执行 `net list` 前运行，用于初始化这块板卡的以太网，不替代后续的镜像上传和 `bootm`。这组命令对应已验证的 BPI-SM10 固件，含义如下。

| 命令 | 作用 |
| --- | --- |
| `ethaddr` 检查与回退命令 | `ethaddr` 未设置时，复用板卡已有的 `eth1addr`；需要板卡提供有效 MAC |
| 三条 `setexpr` / `mw.l` 命令 | 读取 `0xd4282bf0`，按位或 `0x10001` 后写回，保留寄存器原有位；这是该板卡固件的网卡初始化变通措施 |
| `setenv netretry no` | 网络操作失败后不反复重启整个操作 |
| `setenv autoload no && dhcp` | 初始化网卡并通过 DHCP 获取网络参数，避免 DHCP 顺带下载默认启动文件 |
| `setenv autoload yes` | DHCP 成功后恢复自动加载设置 |

在已验证的固件上，直接设置静态 IP 后执行 `net list` 曾出现异常或挂起，因此示例保留 DHCP 初始化步骤。设置 `ipaddr` 只改变网络参数，不会完成网卡硬件初始化；即使服务端随后指定静态 IP，也不能据此省略这一步。上面的命令不执行 `saveenv`，每次会话启动时重新设置。

成功正则允许标记前出现 ANSI 颜色控制序列，例如日志中的 `ESC[mSTARRY_BPI_SM10_BOOT_OK`。`ShellCheckMatcher` 对串口文本进行正则匹配，不会先删除这些控制序列；只使用 `^STARRY_BPI_SM10_BOOT_OK` 会漏掉带颜色重置前缀的输出。正则末尾同时允许空格、制表符和串口的 CRLF 换行；仍要求独立一行的完整标记，避免把命令回显当作执行成功。

两份配置分别控制本地产物和远程启动，不能互换。

| 文件 | 命令行参数 | 职责 |
| --- | --- | --- |
| `starry-bananapi-prebuilt.toml` | `--config` | 使 `ostool` 使用上一步产生的 ELF，避免用另一套参数重新编译 StarryOS |
| `starry-bananapi-board.toml` | `--board-config` | 指定 `board_type`、内核加载地址、U-Boot 启动方式、超时以及成败判定规则 |

`starry-bananapi-prebuilt.toml` 使用 `Custom` 构建系统接入已有产物。这份文件的字段含义如下。

| 字段 | 是否必需 | 含义 |
| --- | --- | --- |
| `[system.Custom]` | 是 | 选择 `Custom` 构建系统的 TOML 表头 |
| `system.Custom.build_cmd` | 是 | `ostool` 准备产物前执行的 shell 命令；本例使用 `true` 跳过编译 |
| `system.Custom.elf_path` | 是 | 已构建的内核 ELF 路径；在本示例中应指向 `cargo xtask starry build` 打印的产物 |
| `system.Custom.to_bin` | 否 | 是否显式把 ELF 转换为原始 BIN；本例设为 `true` |

`elf_path` 必须与构建日志打印的 ELF 一致。切换分支、目标或构建模式后，需要重新检查这个字段；否则 `ostool` 可能启动旧产物，或在上传前报文件不存在。

`starry-bananapi-board.toml` 由 `BoardRunConfig` 加载。Banana Pi 示例只需要其中一部分字段，但了解全部字段有助于排查板卡差异。

| 字段 | 是否必需 | 含义 |
| --- | --- | --- |
| `board_type` | 是 | 向服务端申请的板卡类型，必须与 `ostool board ls` 返回的名称一致 |
| `session_files` | 否 | 随本次会话上传的附加文件；相对路径以板卡 TOML 所在目录为基准 |
| `dtb_file` | 否 | 客户端上传的设备树文件；服务端的板卡配置已提供 DTB 时可省略 |
| `kernel_load_addr` | 否 | U-Boot 把内核加载到内存的地址 |
| `fit_load_addr` | 否 | U-Boot 把 FIT 镜像加载到内存的地址 |
| `bootm_addr` | 否 | `bootm` 命令使用的 FIT 镜像地址，通常与 `fit_load_addr` 一致 |
| `initramfs` | 否 | 本例使用的 BusyBox 初始内存文件系统镜像 |
| `cmdline` | 否 | 内核启动参数，本例通过 `rdinit=/init` 启动 BusyBox 环境 |
| `fail_regex` | 否 | 在串口输出中立即判定失败的正则表达式列表，可用于识别 panic、段错误或启动错误 |
| `uboot_cmd` | 否 | 进入 U-Boot shell 后执行的准备命令列表；在网络枚举和镜像上传之前运行 |
| `shell_check_steps` | 否 | 按顺序等待 shell 提示符、发送命令并检查输出的步骤列表 |
| `timeout` | 否 | 等待启动和运行结果的最长时间，单位为秒 |
| `auth_mode` | 否 | 覆盖全局认证模式。本例省略此字段，沿用全局配置的 `required` |
| `server` | 否 | 覆盖 `~/.ostool/config.toml` 中的服务 URL |
| `port` | 否 | 覆盖服务 URL 中的端口，取值范围为 1 到 65535 |

`kernel_load_addr`、`fit_load_addr`、`bootm_addr` 和 `uboot_cmd` 必须与板卡的内存布局和服务端启动配置一致，不应从其他板型的 TOML 直接复制。当前配置使用 `shell_check_steps`，不再接受顶层的 `success_regex`、`shell_prefix` 和 `shell_init_cmd`。取得旧版板卡配置后，需要先把这些字段迁移到步骤列表。

每个 `shell_check_steps` 元素由 `ShellCheckStep` 解析，字段含义如下。

| 步骤字段 | 含义 |
| --- | --- |
| `shell_prefix` | 等待的 shell 提示符；后续步骤可省略并继承前一步的提示符 |
| `shell_cmd` | 观察到提示符后发送的命令；省略时只等待输出匹配 |
| `success_regex` | 任意一条正则表达式匹配时，该步骤完成 |
| `fail_regex` | 判定当前步骤失败的正则表达式列表；设置时必须同时指定 `success_regex` |
| `timeout` | 命令发送完成后的步骤超时，单位为秒；没有命令的步骤使用顶层超时 |

上面的完整板卡配置已使用步骤列表。迁移旧配置时，把顶层 `shell_prefix` 移入步骤，把 `shell_init_cmd` 改为 `shell_cmd`，并把成功标记正则移入步骤的 `success_regex`。板型、加载地址和全局 `fail_regex` 等字段继续放在步骤列表之前。

### 5.3 申请板卡并运行

确认已登录、`BananaPi-K3` 租约有效且两份配置都已保存到 `./tmp` 后，在仓库根目录执行以下命令。

```bash
ostool board run \
  --config tmp/starry-bananapi-prebuilt.toml \
  --board-config tmp/starry-bananapi-board.toml
```

`--config` 指定本地 ELF 的来源，`--board-config` 决定向哪个服务申请哪类板卡及如何启动。未在板卡文件中指定服务时，客户端读取 `~/.ostool/config.toml`。申请成功后，先核对会话中的 `board_type` 和 `boot_mode`，再看串口输出。

两种启动入口都应以退出码 0 结束，并在 BusyBox 提示符后看到独立一行的成功标记。以下节选省略了内核日志和命令回显。

```text
  board_type: BananaPi-K3
  boot_mode: uboot
~ #
STARRY_BPI_SM10_BOOT_OK
```

#### 5.3.1 定位启动失败阶段

如果没有看到成功标记，按日志中最后完成的阶段排查。

| 现象 | 优先检查 |
| --- | --- |
| 申请会话前找不到 ELF | 对照第 5.1 节的 `artifact elf=` 路径修正 `elf_path` |
| `authenticated board server URL must use https` | 按第 2.2 节核对服务地址，并检查板卡配置或 `--server` 是否覆盖了 HTTPS 地址 |
| 能列出板型，但提示没有租赁权限或资源忙 | 核对目标服务、租约对应的板型和 `AVAILABLE`。资源忙时等待板卡释放 |
| `serial websocket` 报设备连接失败或 HTTP 503 | 记录板型、时间和失败阶段，请管理员检查服务端的串口连接和板卡状态 |
| 会话显示 `boot_mode: httpboot` | 核对服务地址和板型。本例的 U-Boot 命令和 FIT 配置不适用于该会话 |
| 已出现 `Starting kernel ...`，没有 BusyBox 提示符 | 检查镜像解压路径、`rdinit=/init`、服务端 DTB 和串口输出 |
| 已出现提示符，但检查超时 | 核对 `shell_prefix = "~ # "` 末尾的空格，并区分命令回显与独立的成功标记 |

#### 5.3.2 网络初始化与镜像传输

DHCP 决定板卡如何获取 IP、掩码等网络参数，TFTP 负责传输 FIT 镜像。服务端可以为不同的 `board_id` 配置 DHCP 或静态 IP：DHCP 模式保留获取的板卡地址，静态模式则由客户端在上述初始化命令后设置服务端指定的地址。使用 DHCP 时，同样需要服务端提供可用的 TFTP 传输配置。

| 日志或状态 | 含义与检查方向 |
| --- | --- |
| `EQOS_DMA_MODE_SWR stuck` | 网卡 DMA 软件复位未完成，发生在网络初始化阶段；不能据此判断 DHCP 服务器是否正常。若命令重试后能完成 TFTP 下载，说明后续尝试已恢复 |
| `Board network ok` | 客户端完成了网络设备枚举，尚不能证明板卡可以下载镜像 |
| `No TFTP config, using loady to upload FIT image...` | 客户端未取得可用的 TFTP 配置，改用串口 YMODEM；这条日志本身不表示 DHCP 失败 |
| `Bytes transferred = ...`，随后 FIT 校验通过 | 镜像已传输到板卡，并通过对应校验；继续观察 StarryOS shell 检查结果 |

出现串口回退时，管理员应检查服务端返回的 TFTP `available`、`server_ip` 及启动配置中的网络参数。仅启用 TFTP 服务还不够：服务端选择的网络接口必须实际存在，并能连接板卡所在网段。例如板卡位于 `192.168.1.0/24` 时，应选择服务端连到该网段的接口及其地址。网卡名称以运行 `ostool-server` 的主机为准。若 TFTP 进程正常但 `server_ip` 为空，应先检查服务端网卡选择和地址解析。服务端检查入口见[管理端使用说明](admin-guide.md)。

### 5.4 通过任务工具启动

准备好第 5.2 节的 BusyBox 镜像和板卡运行配置后，可直接在仓库根目录执行以下命令。`--config` 指向第 5.1 节的 StarryOS 构建配置，任务工具会自行构建内核，无需准备预构建 ELF 或 `starry-bananapi-prebuilt.toml`。

```bash
cargo xtask starry board \
  --config test-suit/starryos/board/bananapi-k3/build-riscv64gc-unknown-none-elf.toml \
  --board-config tmp/starry-bananapi-board.toml
```

启动后按第 5.3 节检查串口输出和退出码。若两个入口的表现不同，先确认它们使用同一份板卡运行配置，再核对版本。`ostool --version` 只显示独立客户端版本，任务工具通过 `scripts/axbuild/Cargo.toml` 引入的 `ostool` 和 `ostool-service` 版本可在仓库的 `Cargo.lock` 中查看。

## 6. TGOSKits 命令边界

TGOSKits 同时提供顶层开发板管理命令和面向操作系统的开发板命令。三类入口最终都可能使用 `ostool` 的开发板服务能力，但参数、构建责任和终端行为并不相同。

### 6.1 入口职责

选择入口时先看当前任务是直接使用独立客户端、管理开发板，还是构建并运行某个操作系统。下表中的命令不可只按名称互换。

| 入口                           | 主要用途                                                                           | 是否负责构建和运行系统                        |
| ------------------------------ | ---------------------------------------------------------------------------------- | --------------------------------------------- |
| `ostool board ...`           | 独立客户端直接执行`config`、`ls`、`connect` 或 `run`；本文说明的是这条入口 | 只有`ostool board run` 按项目配置构建并运行 |
| `cargo xtask board ...`      | TGOSKits 顶层开发板管理，提供查询、配置和人工串口连接等仓库工作流                  | 不负责某个操作系统的完整构建和部署            |
| `cargo xtask <os> board ...` | 按 ArceOS、StarryOS 或 Axvisor 的任务工具流程构建、部署并运行系统                  | 负责对应操作系统的完整开发板运行流程          |

`cargo xtask board` 是仓库侧的薄封装，参数和附加能力可能不同于独立 `ostool` CLI。例如仓库命令可以带任务工具自己的会话文件参数，因此不要把本文的完整命令行直接复制到 `cargo xtask` 后面。

### 6.2 选择入口

只需要验证账号、租赁或独立客户端连接时，使用本文的 `ostool` 命令。进入 TGOSKits 工作区后，可以按任务目标选择仓库入口：

1. 查看板型、编辑服务器配置或进行人工串口调试时，使用 `cargo xtask board`。
2. 构建并在开发板上运行指定操作系统时，使用 `cargo xtask <os> board`，并按对应系统文档提供目标、分组或运行参数。
3. 排查两类仓库命令的参数和配置优先级时，查阅[板卡管理](../build/board.md)，不要根据独立 `ostool` 的选项猜测任务工具行为。

如果命令已经进入某个任务工具管理的流程，应根据当前活动终端判断退出方式。只有 `ostool` 串口终端启用了退出序列时才使用 `Ctrl+A` 后按 `x`；QEMU 和其他提示符应按对应文档或界面提示操作。
